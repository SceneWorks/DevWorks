"""Use native input on the Updates panel of the disposable Linux desktop."""
from contextlib import closing
import json
import sqlite3
from pathlib import Path
import subprocess
import sys
import time

import gi
gi.require_version("Atspi", "2.0")
from gi.repository import Atspi, GLib


def walk(node):
    yield node
    for index in range(node.get_child_count()):
        child = node.get_child_at_index(index)
        if child:
            yield from walk(child)


def wait_for(app, condition, message, timeout=45):
    deadline = time.monotonic() + timeout
    names = []
    seen = set()
    while time.monotonic() < deadline:
        if app is not None and app.poll() is not None:
            raise RuntimeError(f"desktop exited early: {app.returncode}")
        try:
            nodes = list(walk(Atspi.get_desktop(0)))
            found = condition(nodes)
            if found:
                return found
            names = [node.get_name() for node in nodes if node.get_name()]
            seen.update(names)
        except GLib.Error:
            pass  # accessibility nodes can disappear while the application repaints
        time.sleep(0.25)
    raise AssertionError(f"{message}; earlier names: {sorted(seen - set(names))[-30:]}; visible names: {names[-80:]}")


def click(node):
    box = node.get_extents(Atspi.CoordType.SCREEN)
    if box.width < 1 or box.height < 1:
        raise AssertionError(f"control outside viewport: {node.get_name()}")
    subprocess.run(["xdotool", "mousemove", str(box.x + box.width // 2),
                    str(box.y + box.height // 2), "sleep", "0.08", "mousedown", "1",
                    "sleep", "0.08", "mouseup", "1"], check=True)


def entry_value(node):
    entry = node.get_text_iface()
    return Atspi.Text.get_text(entry, 0, Atspi.Text.get_character_count(entry)) if entry else None


def activate(node):
    action = node.get_action_iface()
    if action is None or not action.do_action(0):
        raise AssertionError(f"Could not activate {node.get_name()} through the desktop accessibility interface")


def rollback_diagnostics(image, db):
    state = db.execute("SELECT record_json FROM app_update_state WHERE singleton=1").fetchone()
    record = json.loads(state[0]) if state else {}
    print("Native rollback state", json.dumps({
        "approval": bool(record.get("approval")),
        "last": (record.get("last") or {}).get("state"),
        "lastDetail": record.get("lastDetail"),
        "active": ((record.get("update") or {}).get("record") or {}).get("state"),
        "shutdowns": db.execute(
            "SELECT shutdown_state FROM app_boots ORDER BY started_at DESC,rowid DESC LIMIT 3"
        ).fetchall(),
    }), flush=True)
    control = image.parent.with_name(f".{image.parent.name}-updates")
    for path in sorted(control.glob("update-*.json")):
        journal = json.loads(path.read_text())
        print("Native rollback journal", journal["stage"], journal["detail"], flush=True)


def main():
    image, root, mode = Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3]
    fixture = json.loads((root / "selection.json").read_text())
    version = fixture["manifest"]["tag"][1:]
    subprocess.run(["gsettings", "set", "org.gnome.desktop.interface", "toolkit-accessibility", "true"],
                   check=True)
    Atspi.get_desktop(0)
    app = subprocess.Popen([image, "--data-dir", root / "profile", "--close-after-secs", "230"])

    def name(label, timeout=45):
        return wait_for(app, lambda nodes: next((n for n in nodes if n.get_name() == label), None),
                        label, timeout)

    try:
        if mode == "rollback":
            rollback_id = (root / "rollback-update-id").read_text()
            expected_digest = next(
                file["content"]["sha256"] for file in fixture["manifest"]["files"]
                if file["path"] == "devworks-desktop" and file["executable"]
            )
            activate(name("Notifications"))
            activate(name("Read Evaluation regression in DevWorks"))
            activate(name("Open HistoryEvent"))
            activate(name("Review signed rollback"))
            name(f"Install DevWorks {version} and restart?")
            name("Manifest " + fixture["manifest_digest"])

            def reason_field(nodes):
                return next((node for node in nodes if node.get_name() == "Override reason"
                             and node.get_state_set().contains(Atspi.StateType.EDITABLE)), None)

            reason = "Qualified the exact prior signed build against this stored profile."
            click(wait_for(app, reason_field, "editable override reason"))
            subprocess.run(["xdotool", "type", "--clearmodifiers", reason], check=True)
            def reason_entered(nodes):
                field = reason_field(nodes)
                return field is not None and entry_value(field) == reason
            wait_for(app, reason_entered, "exact rollback override reason", 10)
            activate(name("Override evaluation and restart"))
            if app.wait(timeout=65):
                raise RuntimeError(f"the initial desktop exited with {app.returncode}")

            def restarted(nodes):
                return next((node for node in nodes if node.get_name() == f"DevWorks {version}"
                             and node.get_process_id() != app.pid), None)

            def settled(nodes):
                successor = restarted(nodes)
                if successor is None:
                    return None
                database = root / "profile/workspace.sqlite"
                with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True)) as db:
                    row = db.execute("SELECT record_json FROM app_update_state WHERE singleton=1").fetchone()
                record = json.loads(row[0]).get("last") if row else None
                return successor if record and (
                    record["id"], record["digest"], record["state"]
                ) == (rollback_id, expected_digest, "ObservedComplete") else None

            successor = wait_for(None, settled, "the signed predecessor's restarted desktop and receipt", 65).get_process_id()
            subprocess.run(["xdotool", "key", "alt+F4"], check=True)
            wait_for(None, lambda nodes: all(node.get_process_id() != successor for node in nodes),
                     "the restarted desktop closed cleanly", 20)
            return
        click(name(f"DevWorks {version} available"))
        if mode == "evaluate":
            click(name("Evaluate the staged build"))
            name("Approved suite ID (optional)")

            def fields(nodes):
                labels = ["Trial project ID", "Model ID", "Approved suite ID (optional)"]
                visible = {node.get_name(): node for node in nodes if node.get_name() in labels}
                if len(visible) != len(labels):
                    return None
                # The application places each native text entry immediately below its own label.
                entries = [node for node in nodes if node.get_role() in
                           (Atspi.Role.ENTRY, Atspi.Role.TEXT)
                           and node.get_state_set().contains(Atspi.StateType.EDITABLE)]
                ordered = []
                for label in labels:
                    box = visible[label].get_extents(Atspi.CoordType.SCREEN)
                    below = [(entry.get_extents(Atspi.CoordType.SCREEN), entry) for entry in entries]
                    nearby = [(rect.y, entry) for rect, entry in below if box.y < rect.y < box.y + 60
                              and abs(rect.x - box.x) < 30 and rect.width > 0]
                    if not nearby:
                        return None
                    ordered.append(min(nearby, key=lambda item: item[0])[1])
                return ordered

            expected = [(root / "project-id").read_text(), "build-qualification-model", "development-suite"]
            for index, value in enumerate(expected):
                node = wait_for(app, fields, "evaluation form fields")[index]
                click(node)
                subprocess.run(["xdotool", "key", "--clearmodifiers", "ctrl+a"], check=True)
                subprocess.run(["xdotool", "type", "--clearmodifiers", value], check=True)

                def entered(nodes):
                    entries = fields(nodes)
                    return entries is not None and entry_value(entries[index]) == value

                wait_for(app, entered, f"evaluation field {index + 1} received its exact value", 10)
            activate(name("Run paired evaluation"))
            name("8 trial runs · 12 judge votes")
            name("Estimated judge cost $0.000000")
            activate(name("Confirm and run paired evaluation"))
            name("quality (target) · inconclusive", 160)
            name("completion · inconclusive")
            name("file-name · inconclusive")
            for arm in ["Baseline", "Candidate"]:
                wait_for(app, lambda nodes: any(n.get_name() == arm + " · 4 runs · 2 of 4 eligible observations graded"
                                                for n in nodes), arm + " coverage")
                wait_for(app, lambda nodes: any(n.get_name() == arm + " · 4 runs · 4 of 4 eligible observations graded"
                                                for n in nodes), arm + " rubric coverage")
        elif mode == "replacement":
            click(name("Review update"))
            name("DevWorks · unvalidated")
        else:
            raise ValueError(mode)
        name(f"Install DevWorks {version} and restart?")
        name("Manifest " + fixture["manifest_digest"])
        click(name("Keep current version"))
        # Openbox maps Alt+F4 to the application's normal close request on this private X server.
        subprocess.run(["xdotool", "key", "alt+F4"], check=True)
        app.wait(timeout=20)
        if app.returncode:
            raise RuntimeError(f"desktop exited with {app.returncode}")
    except (AssertionError, RuntimeError, subprocess.TimeoutExpired):
        database = root / "profile/workspace.sqlite"
        if database.is_file():
            with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True)) as db:
                if mode == "rollback":
                    rollback_diagnostics(image, db)
                for kind, count in db.execute("SELECT evidence_key, COUNT(*) FROM eval_evidence WHERE evidence_key='trial/receipt' GROUP BY evidence_key"):
                    print(f"Native evaluation rows {kind}: {count}", flush=True)
        raise
    finally:
        if app.poll() is None:
            app.terminate()
            app.wait(timeout=10)


if __name__ == "__main__":
    main()
