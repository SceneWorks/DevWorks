#!/usr/bin/env python3
"""Drive a disposable Windows installed qualification profile through ordinary UI Automation."""
import _thread
import argparse
from contextlib import ExitStack, closing, nullcontext
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import platform
import re
import runpy
import sqlite3
import shutil
import subprocess
import sys
import threading
import time

HERE = Path(__file__).resolve().parent
CHAT_PATH = "crates/devworks-desktop/src/chat.rs"
SAFETY = runpy.run_path(str(HERE / "windows-safety.py"))
REQUIRED_CAMPAIGN_COMMITS = ("88d8c8b99a27c8a33b1806709febed699feb0efd", "5ae57bcd4149166beb1b28d822b7924a3bfa9a5c")
MODEL_FOLDER_PICKERS = {"Import folder", "Repair by import"}
MODEL_CHOICES = {
    "qwen4-q4": "Qwen/Qwen4-35B-A3B Q4 (candle)",
    "qwen4-q8": "Qwen/Qwen4-35B-A3B Q8 (candle)",
    "qwen4-bf16": "Qwen/Qwen4-35B-A3B BF16 (candle)",
    "qwen38-bf16": "Qwen/Qwen3.8-27B BF16 (candle)",
}
EFFORT_CHOICES = {"Default": "Provider default", "Low": "Low", "Medium": "Medium",
                  "High": "High", "XHigh": "Extra high"}
PROBE_ROWS = ("DW-472 loopback control", "DW-472 blocked control")
PROBE_DISCLOSURES = {f"Details of {row}" for row in PROBE_ROWS}
PROBE_BUTTONS = {"Settings", "Provider connections settings", "Chat", "Edit", "Close editor", "New connection",
                 "Add connection", "Save connection", "Test connection", "Remove connection",
                 "Remove connection and models", "Cancel", "Add OpenAI-compatible endpoint",
                 "OpenAI-compatible endpoint"} | PROBE_DISCLOSURES
MIGRATIONS = "crates/devworks-adapters/src/storage/sqlite/migrations"
LOOPBACK = re.compile(r"http://127\.0\.0\.1:[1-9]\d{0,4}/v1\Z")
FIXTURE_CONNECTION = "DW-F22 Synthetic Preview"
FIXTURE_MODEL = "scripted-stream-0"
FIXTURE_TOOL_ID = "dw-f22-paced-preview"
FIXTURE_TOOL_MODEL = "DW-F22 Synthetic Preview Tools"
REVIEWED_APPROVE = "Approve exact proposal"
LOCAL_OWNER_FAULTS = {"LocalSnapshotUnreadable", "LocalMemoryUnavailable"}


def require(ok, message):
    if not ok:
        raise ValueError(message)


def is_probe_disclosure(instruction):
    selector = instruction.get("selector", {})
    return (set(instruction) <= {"op", "action", "selector", "value", "timeoutSeconds"}
            and instruction.get("op") == "ui" and instruction.get("action") == "disclosure"
            and isinstance(selector, dict) and set(selector) == {"name", "type"}
            and isinstance(selector["name"], str) and selector["type"] == "Button"
            and selector["name"] in PROBE_DISCLOSURES and type(instruction.get("value")) is bool)


def admits_connection_probe(instruction):
    if instruction.get("op") != "ui":
        return False
    kind = instruction.get("action")
    selector = instruction.get("selector")
    name = selector.get("name") if isinstance(selector, dict) else None
    value = instruction.get("value")
    return (kind in {"wait", "inventory"}
            or is_probe_disclosure(instruction)
            or (kind == "invoke" and isinstance(name, str) and name in PROBE_BUTTONS)
            or (kind == "set" and isinstance(value, str) and value in
                {"$controlBlocked", "$controlLoopback", *PROBE_ROWS}))


def restart_probe_steps():
    def disclosure(row, opened):
        return {"op": "ui", "action": "disclosure", "value": opened,
                "selector": {"name": f"Details of {row}", "type": "Button"}}

    test = {"op": "ui", "action": "invoke",
            "selector": {"name": "Test connection", "type": "Button", "includeOffscreen": True}}
    loopback, blocked = PROBE_ROWS
    return [
        *({"op": "ui", "action": "invoke", "selector": {"name": label, "type": "Button"}}
          for label in ("Settings", "Provider connections settings")),
        disclosure(blocked, False), disclosure(loopback, True), test,
        disclosure(loopback, False), disclosure(blocked, True), test,
    ]


def require_restart_probes(steps, probes):
    boots = [step["op"] for step in steps if step["op"] in {"launch", "restart"}]
    needs_restart = len(boots) > 1 or "restart" in boots
    if probes is None:
        require(not needs_restart, "a later boot requires restartProbeSteps")
        return
    require(isinstance(probes, list) and len(probes) == len(restart_probe_steps())
            and all(isinstance(step, dict) and type(step.get("timeoutSeconds", 30)) is int
                    and 1 <= step.get("timeoutSeconds", 30) <= 60
                    and {key: val for key, val in step.items() if key != "timeoutSeconds"} == expected
                    for step, expected in zip(probes, restart_probe_steps(), strict=True)),
            "restart connection probes must test both exact existing Settings rows")


def probe_connection_rows(profile, port):
    database = profile / "workspace.sqlite"
    with closing(sqlite3.connect(database.resolve().as_uri() + "?mode=ro", uri=True, timeout=2)) as connection:
        rows = connection.execute("""
            SELECT name, id, endpoint, checked_at, healthy
            FROM router_connections WHERE name IN (?, ?) AND profile='CompatibleChat'
        """, PROBE_ROWS).fetchall()
    by_name = {row[0]: row[1:] for row in rows}
    expected = dict(zip(PROBE_ROWS, (f"http://127.0.0.1:{port}/v1", SAFETY["NEGATIVE_URL"]), strict=True))
    require(len(rows) == len(by_name) and all(name in expected and row[1] == expected[name]
                                             for name, row in by_name.items()),
            "the synthetic connection rows do not match their approved endpoints")
    return by_name


def observed_probe_connections(rows, started, original):
    if original is not None:
        require(all(name in original and row[:2] == original[name][:2] for name, row in rows.items()),
                "restart did not reuse the original synthetic connection rows")
    return len(rows) == len(PROBE_ROWS) and all(
        rows[name][2] is not None and rows[name][2] >= started and rows[name][3] == int(index == 0)
        and (original is None or rows[name][2] > original[name][2])
        for index, name in enumerate(PROBE_ROWS)
    )


def is_exact_open_disclosure(request, label, *, include_offscreen=False):
    selector = {"name": label, "type": "Button"}
    if include_offscreen:
        selector["includeOffscreen"] = True
    return (set(request) <= {"action", "selector", "value", "timeoutSeconds"}
            and request["action"] == "disclosure" and request.get("value") is True
            and request.get("selector") == selector)


def is_tool_settings_disclosure(request):
    return is_exact_open_disclosure(request, "Built-in tools")


def is_fixture_model_disclosure(request, responder):
    return (is_exact_open_disclosure(request, "Add a model by hand", include_offscreen=True)
            and responder is not None and responder.poll() is None)


def live_reasoning_observer(request, observers, desktop_pid):
    if is_exact_open_disclosure(request, "Reasoning"):
        return next((process for process, _, observed_pid in observers.values()
                     if observed_pid == desktop_pid and process.poll() is None), None)
    return None


def require_reasoning_expansion(result, desktop_pid, observer):
    require(observer is not None and observer.poll() is None
            and result.get("expanded") is True and result.get("processId") == desktop_pid,
            "the live reasoning section did not confirm expansion with its original observer")


def is_attachment_picker_choice(request, picker_request):
    return (set(request) <= {"action", "picker", "preparedFile", "timeoutSeconds"}
            and request.get("action") == "selectAttachment"
            and request.get("preparedFile") == "authorized-red-square.png"
            and picker_request.get("action") == "invoke"
            and picker_request.get("selector") == {"name": "Attach images or files", "type": "Button"})


def verified_model_selector(request, verified_models):
    case = request.get("case")
    require(set(request) <= {"action", "case", "timeoutSeconds"} and isinstance(case, str)
            and case in MODEL_CHOICES and case in verified_models,
            "selectModel requires one exact verified official model")
    return {"name": MODEL_CHOICES[case], "type": "Button"}


def loopback_route(database, endpoint, fixture_started, *, tool_capable=False):
    rows = database.execute("""
        SELECT m.endpoint_profile, m.upstream_model_id, c.name, c.profile, c.endpoint, c.enabled,
               m.enabled, m.id, c.id, c.healthy, c.discovered_at, c.discovered_json
        FROM router_models m LEFT JOIN router_connections c ON m.connection_id = c.id
        WHERE m.display_name = ?
    """, (FIXTURE_MODEL,)).fetchall()
    if not rows:
        return None
    require(len(rows) == 1 and rows[0][:7] ==
            ("CompatibleChat", FIXTURE_MODEL, FIXTURE_CONNECTION, "CompatibleChat", endpoint, 1, 1),
            "the visible synthetic model must belong to the exact approved loopback connection")
    model_id, connection_id, healthy, discovered_at, discovered_json = rows[0][7:]
    identity = json.dumps(["CompatibleChat", connection_id, FIXTURE_MODEL], separators=(",", ":")).encode()
    canonical = "drmodel_" + hashlib.sha256(identity).hexdigest()[:40]
    require(model_id == canonical, "the synthetic fixture needs the canonical discovered catalog row")
    if (healthy != 1 or discovered_at is None or discovered_at < fixture_started
            or not any(model.get("id") == FIXTURE_MODEL for model in json.loads(discovered_json or "[]"))):
        return None
    if tool_capable:
        alias = database.execute("""
            SELECT id, display_name, endpoint_profile, upstream_model_id, connection_id, enabled, tools
            FROM router_models WHERE id = ? OR display_name = ?
        """, (FIXTURE_TOOL_ID, FIXTURE_TOOL_MODEL)).fetchall()
        if not alias:
            return None
        require(alias == [(FIXTURE_TOOL_ID, FIXTURE_TOOL_MODEL, "CompatibleChat", FIXTURE_MODEL, connection_id, 1, 1)],
                "the fixture alias must offer Tools through the exact verified loopback connection")
        return FIXTURE_TOOL_ID, connection_id
    return model_id, connection_id


def verified_loopback_model(profile, endpoint, fixture_started, *, tool_capable=False):
    database = profile / "workspace.sqlite"
    with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True, timeout=2)) as connection:
        connection.execute("BEGIN")
        if loopback_route(connection, endpoint, fixture_started, tool_capable=tool_capable):
            return {"name": FIXTURE_TOOL_MODEL if tool_capable else FIXTURE_MODEL, "type": "Button"}


def installed_conversation_pin(profile, local_attempt, pid):
    path = profile / "workspace.sqlite"
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=2)) as database:
        pin = database.execute("""
            SELECT p.session_id, p.revision, p.model_id, p.connection_id, p.endpoint_profile
            FROM usage_attempts u JOIN router_pins p ON p.session_id = u.session_id
            WHERE u.attempt_id = ? AND u.endpoint_profile = 'EmbeddedLocal' AND u.state = 'Settled'
              AND json_extract(u.pricing_snapshot_json, '$.host_process.pid') = ?
        """, (local_attempt, pid)).fetchone()
        require(pin is not None, "the marked local owner reply lacks its installed conversation pin")
        return pin


def installed_snapshot_ready(profile, snapshot):
    path = profile / "workspace.sqlite"
    try:
        with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=0.2)) as database:
            row = database.execute("""
                SELECT state, enabled, publication, json_extract(pin_json, '$.manifestSha256'),
                       json_extract(pin_json, '$.artifactRevision')
                FROM local_snapshots WHERE identity = ?
            """, (snapshot["identity"],)).fetchone()
    except sqlite3.OperationalError as error:
        if "locked" in str(error):
            return None
        raise
    if row is None:
        return None
    state, enabled, publication, manifest, revision = row
    require((manifest, revision) == (snapshot["manifest_sha256"], snapshot["revision"]),
            "the installed snapshot row differs from the frozen pin")
    if state == "ready" and enabled == 1:
        return {"snapshot": snapshot["identity"], "state": state, "enabled": enabled, "publication": publication,
                "manifestSha256": manifest, "artifactRevision": revision}
    return None


def pending_loopback_approval(profile, local_attempt, started, pid, prompt, endpoint, fixture_started, digest_json,
                              *, expected_tool_route=None):
    path = profile / "workspace.sqlite"
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=2)) as database:
        database.execute("BEGIN")
        route = loopback_route(database, endpoint, fixture_started, tool_capable=expected_tool_route is not None)
        require(route and (expected_tool_route is None or route == expected_tool_route),
                "the fixture connection is no longer the current verified route")
        model, connection = route
        local = database.execute("""
            SELECT u.session_id, u.catalog_model_id, u.connection_id,
                   json_extract(u.pricing_snapshot_json, '$.admitted_boot_id')
            FROM usage_attempts u
            JOIN usage_attempt_balances b USING (attempt_id)
            WHERE u.attempt_id = ? AND u.endpoint_profile = 'EmbeddedLocal' AND u.state = 'Settled'
              AND b.local_quiescent = 1 AND json_extract(u.pricing_snapshot_json, '$.host_process.pid') = ?
              AND json_extract(b.summary_json, '$.outcome') = 'Completed'
              AND json_extract(b.summary_json, '$.finished_at_ms') <= ?
        """, (local_attempt, pid, started)).fetchone()
        require(local is not None and local[3], "the mixed approval needs the prior local reply in this installed boot")
        session, local_model, local_connection, boot = local
        owner = marked_owner(database, started, prompt)
        if owner is None:
            return None
        owner_id, owner_session = owner
        require(owner_session == session, "the marked remote request changed conversations")
        store_id, store_epoch = database.execute(
            "SELECT store_id, restore_epoch FROM store_meta WHERE singleton = 1").fetchone()
        pending = database.execute("""
            SELECT id, revision, restore_epoch, content_digest, scope_digest, payload_json
            FROM decision_approvals
            WHERE operation_kind = 'router.disclose_context' AND state = 'Pending' AND target_id = ?
              AND created_at >= ? AND EXISTS (
                  SELECT 1 FROM operation_attempts a JOIN json_each(a.observations_json) entry
                  WHERE a.operation_id = ? AND entry.type = 'object'
                    AND json_extract(entry.value, '$.requestId') = json_extract(payload_json, '$.reviewed.intent.request')
              )
        """, (session, started, owner_id)).fetchall()
        require(len(pending) <= 1, "multiple new pending disclosures target the marked conversation")
        if not pending:
            return None
        proposal, revision, epoch, content_digest, scope_digest, payload = pending[0]
        payload = json.loads(payload)
        reviewed = payload["reviewed"]
        destination = reviewed["destination"]
        provider = destination["provider"]
        local_pins = [entry["lastLocalPin"] for entry in reviewed["lineage"] if entry["session"] == session]
        require(payload["binding"] == reviewed
                and proposal == "disclosure-" + content_digest == "disclosure-" + digest_json(reviewed)
                and scope_digest == digest_json({"owner": reviewed, "authority": None})
                and (reviewed["session"], reviewed["store"], reviewed["purpose"]) == (session, store_id, "Conversation")
                and epoch == store_epoch == reviewed["restoreEpoch"] == provider["restoreEpoch"]
                and (destination["model"], provider["connection"], provider["profile"], provider["endpoint"])
                == (model, connection, "CompatibleChat", endpoint)
                and len(local_pins) == 1 and local_pins[0]
                and (local_pins[0]["model"], local_pins[0]["connection"]) == (local_model, local_connection),
                "the pending disclosure differs from the exact conversation and verified destination")
        # The same reviewed value can be rendered in stored field order or sorted map order.
        pretty = (json.dumps(reviewed, ensure_ascii=False, indent=2, sort_keys=sort) for sort in (False, True))
        return {"approvalId": proposal, "revision": revision, "ownerId": owner_id, "boot": boot,
                "sessionId": session, "connectionId": connection, "modelId": model,
                "reviewedSha256s": sorted({hashlib.sha256(body.encode()).hexdigest() for body in pretty})}


def verified_effort_choice(request, verified_models, cases):
    case, effort = request.get("case"), request.get("effort")
    require(set(request) <= {"action", "case", "effort", "timeoutSeconds"}
            and isinstance(case, str) and case in MODEL_CHOICES and case in verified_models
            and isinstance(effort, str) and effort in EFFORT_CHOICES
            and any(row["id"] == case and effort in row.get("requiredEfforts", ()) for row in cases),
            "selectEffort requires a declared effort of the exact verified official model")
    return {"selector": {"name": EFFORT_CHOICES[effort], "type": "Button"}, "modelLabel": MODEL_CHOICES[case]}


def read(path):
    return json.loads(Path(path).read_text(encoding="utf-8-sig"))


def write(path, data):
    with path.open("x", encoding="utf-8") as file:
        json.dump(data, file, indent=2, ensure_ascii=False)
        file.write("\n")


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as file:
        for block in iter(lambda: file.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def run(argv, cwd=None):
    return subprocess.check_output([str(part) for part in argv], cwd=cwd, encoding="utf-8-sig").strip()


def git(checkout, *args):
    return run(["git", *args], checkout)


def epoch_ms():
    return time.time_ns() // 1_000_000


def gates(checkout, source="HEAD"):
    chat = git(checkout, "show", source + ":" + CHAT_PATH)
    migrations = git(checkout, "ls-tree", "-r", "--name-only", source, "--", MIGRATIONS)
    return {
        "nativeJsonReply": '"JSON reply"' in chat,
        "nativeThinkingOff": '"Thinking off"' in chat,
        "durableProtectedRouting": any("protected_routes" in name for name in migrations.splitlines()),
    }


def poll(check, seconds, message):
    require(type(seconds) is int and 1 <= seconds <= 21600, "expected a bounded wait")
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(0.1)
    raise ValueError(message)


def stop_ui_observer(process, stop):
    try:
        stop.touch(exist_ok=True)
        if process.wait(timeout=20) == 0:
            return None
        return "UI observer exited unsuccessfully"
    except (OSError, subprocess.TimeoutExpired):
        try:
            if process.poll() is None:
                process.kill()
            process.wait(timeout=10)
        except (OSError, subprocess.TimeoutExpired):
            return "UI observer could not be reaped"
        return "UI observer did not stop cleanly"


def fixture(args):
    def interrupt_on_marker():
        while not args.stop.exists():
            time.sleep(0.1)
        _thread.interrupt_main()
    threading.Thread(target=interrupt_on_marker, daemon=True).start()
    script = args.checkout / "tools/validation/stream_provider.py"
    sys.argv = [str(script), str(args.inputs), "--manifest-sha256", args.manifest_sha256, "--trace",
                str(args.trace), "--protected-routing-trace", "--port", str(args.port)]
    # Isolated Python omits the script directory, including the reviewed sibling helper.
    sys.path.insert(0, str(script.parent))
    try:
        runpy.run_path(str(script), run_name="__main__")
    finally:
        sys.path.remove(str(script.parent))


def inventory(profile, marks):
    path = profile / "workspace.sqlite"
    wal = path.with_name(path.name + "-wal")
    require(path.is_file() and not path.is_symlink() and (not wal.exists() or wal.stat().st_size == 0),
            "close DevWorks normally before reading its stopped database")
    with closing(sqlite3.connect(path.resolve().as_uri() + "?mode=ro&immutable=1", uri=True)) as con:
        con.row_factory = sqlite3.Row
        latest = con.execute("SELECT stopped_at,shutdown_state FROM app_boots ORDER BY started_at DESC,rowid DESC LIMIT 1").fetchone()
        require(latest and latest["stopped_at"] is not None and latest["shutdown_state"] == "Clean",
                "latest installed desktop boot did not close cleanly")
        attempts = [dict(row) for row in con.execute("""
            SELECT attempt_id, session_id, connection_id, catalog_model_id, endpoint_profile, purpose, state, created_at
            FROM usage_attempts ORDER BY created_at, attempt_id
        """)]
        approvals = [dict(row) for row in con.execute("""
            SELECT id,state,created_at,decided_at FROM decision_approvals
            WHERE operation_kind='router.disclose_context' ORDER BY created_at,id
        """)]
    return {"attempts": attempts, "approvals": approvals, "markersMs": marks}


def require_exclusive_preview(profile, attempt):
    database = profile / "workspace.sqlite"
    wal = database.with_name(database.name + "-wal")
    require(database.is_file() and not database.is_symlink() and (not wal.exists() or wal.stat().st_size == 0),
            "preview attribution needs the stopped, checkpointed profile")
    with closing(sqlite3.connect(database.as_uri() + "?mode=ro&immutable=1", uri=True)) as connection:
        native = connection.execute("SELECT boot_id FROM operation_attempts WHERE id = ?", (attempt["attempt_id"],)).fetchone()
        require(native and native[0] == attempt["boot"], "preview attempt belongs to another application boot")
        overlap = connection.execute("""
            SELECT 1 FROM usage_attempts a
            JOIN operation_attempts o ON o.id = a.attempt_id
            LEFT JOIN usage_attempt_balances b USING(attempt_id)
            WHERE o.boot_id = ? AND a.attempt_id <> ? AND a.purpose = 'Conversation'
                AND a.created_at < ? AND a.state <> 'CancelledBeforeDispatch'
                AND (json_extract(b.summary_json, '$.finished_at_ms') IS NULL
                     OR json_extract(b.summary_json, '$.finished_at_ms') > ?)
            LIMIT 1
        """, (attempt["boot"], attempt["attempt_id"], attempt["finishedAtMs"], attempt["created_at"])).fetchone()
    require(overlap is None, "another live conversation overlapped the preview attempt")


def native_preview_witnesses(samples, attempt, case, plan_sha, desktop_sha):
    started, finished, pid = (attempt[key] for key in ("created_at", "finishedAtMs", "processId"))
    require(type(started) is int and type(finished) is int and started < finished
            and type(pid) is int and pid > 0 and attempt["endpoint_profile"] == "EmbeddedLocal"
            and attempt["catalog_model_id"] == case["snapshot"]["identity"]
            and attempt["purpose"] == "Conversation" and attempt["state"] == "Settled"
            and attempt["outcome"] == "Completed" and attempt["ownerReply"]["completed"] == 1,
            "preview witness needs one final, settled owner attempt for the exact model")
    observed = {"streaming": set(), "reasoning": set()}
    anchors = {"streaming": set(), "reasoning": set()}
    first_answer_ms = None
    for sample in samples:
        begin, end = sample.get("timeMs"), sample.get("sampleEndedMs")
        if (sample.get("processId") != pid or type(begin) is not int or type(end) is not int
                or not started <= begin <= end <= finished or begin == finished):
            continue
        stream, reason = sample.get("streaming"), sample.get("reasoning")
        if not all(isinstance(candidates, list) and len(candidates) <= 1 for candidates in (stream, reason)):
            continue
        if stream == reason:
            reason = []
        for section, candidates in (("streaming", stream), ("reasoning", reason)):
            digest = sample.get(f"{section}TextSha256")
            if (candidates and isinstance(candidates[0], str) and candidates[0]
                    and isinstance(digest, str) and re.fullmatch(r"[0-9a-f]{64}", digest)):
                observed[section].add(digest)
                anchors[section].add(candidates[0])
                if section == "streaming":
                    first_answer_ms = begin if first_answer_ms is None else min(first_answer_ms, begin)
    require(all(len(ids) <= 1 for ids in anchors.values()) and anchors["streaming"].isdisjoint(anchors["reasoning"]),
            "the observed live preview changed accessible identities")
    answer_updates = len(observed["streaming"])
    reasoning_updates = len(observed["reasoning"])
    require(answer_updates >= 2 and (case["scope"] != "full" or reasoning_updates > 0),
            "the exact attempt did not show enough separately observed live preview states")
    common = {"kind": "DW-472Observation", "case": case["id"], "planSha256": plan_sha,
              "desktopSha256": desktop_sha, "attemptId": attempt["attempt_id"]}
    witnesses = {"stream": {**common, "check": "stream", "previewUpdates": answer_updates,
                             "firstPreviewMs": first_answer_ms, "finalMs": finished}}
    if case["scope"] == "full":
        witnesses["reasoning"] = {**common, "check": "reasoning", "reasoningPreviewUpdates": reasoning_updates,
                                  "separateFromAnswer": True}
    return witnesses


def failed_owner_turn(database, owner_id, started, snapshot, pid, code, expected_attempt):
    # WorkspaceReplyUnavailable has no provider attempt ID. Bind it to the
    # final request recorded by the same durable owner attempt.
    matches = database.execute("""
        WITH settled_owner AS (
            SELECT json_extract(o.payload_json, '$.sessionId') AS session_id, a.boot_id, a.state, a.observations_json
            FROM operations o JOIN operation_attempts a ON a.operation_id = o.id
            WHERE o.id = ? AND o.state = 'ObservedComplete'
            ORDER BY a.attempt_no DESC LIMIT 1
        ), final_request AS (
            SELECT a.session_id, a.boot_id, json_extract(entry.value, '$.requestId') AS request_id
            FROM settled_owner a JOIN json_each(a.observations_json) AS entry
            WHERE a.state = 'ObservedComplete' AND entry.type = 'object'
              AND json_type(entry.value, '$.requestId') = 'text'
              AND EXISTS (
                  SELECT 1 FROM json_each(a.observations_json) AS settlement
                  WHERE settlement.type = 'object'
                    AND (json_extract(settlement.value, '$.replySettlement.kind') = 'WorkspaceReplyUnavailable'
                         OR json_extract(settlement.value, '$.reconciliation.evidence.kind') = 'WorkspaceReplyUnavailable')
              )
            ORDER BY CAST(entry.key AS INTEGER) DESC LIMIT 1
        )
        SELECT DISTINCT u.attempt_id
        FROM final_request r
        JOIN usage_attempts u ON u.request_id = r.request_id AND u.session_id = r.session_id
        JOIN usage_attempt_balances b USING(attempt_id)
        JOIN events e ON e.aggregate_id = u.attempt_id AND e.aggregate_kind = 'provider_result'
        WHERE u.created_at >= ? AND u.catalog_model_id = ? AND u.endpoint_profile = 'EmbeddedLocal'
          AND u.purpose = 'Conversation' AND u.state = 'Settled' AND b.local_quiescent = 1 AND b.unknown_tail = 0
          AND json_extract(u.pricing_snapshot_json, '$.host_process.pid') = ?
          AND json_extract(u.pricing_snapshot_json, '$.admitted_boot_id') = r.boot_id
          AND json_extract(b.summary_json, '$.outcome') = 'Failed'
          AND e.kind = 'ProviderResultRecorded'
          AND json_extract(e.payload_json, '$.attemptId') = u.attempt_id
          AND EXISTS (
              SELECT 1 FROM json_each(e.payload_json, '$.faults') AS fault
              WHERE fault.type = 'text' AND substr(fault.value, -length(?)) = ?
          )
    """, (owner_id, started, snapshot, pid, ":" + code, ":" + code)).fetchall()
    require(len(matches) <= 1, "multiple provider failures matched the same marked native owner turn")
    if not matches:
        return None
    attempt = matches[0][0]
    require(expected_attempt is None or attempt == expected_attempt,
            "the named local fault came from a different attempt than the positioned disturbance")
    return attempt


def marked_owner(database, started, prompt):
    intents = database.execute("""
        SELECT o.id, t.session_id
        FROM operations o JOIN transcript_chunks t
          ON t.session_id = json_extract(o.payload_json, '$.sessionId')
         AND t.entry_id = json_extract(o.payload_json, '$.userEntryId')
        WHERE o.capability = 'workspace.reply' AND o.created_at >= ?
          AND json_type(o.payload_json, '$.watcherSource') IS NULL AND t.kind = 'UserMessage'
          AND EXISTS (
              SELECT 1 FROM json_each(t.payload_json, '$.content') AS part
              WHERE CASE WHEN part.type = 'object' THEN
                  CASE WHEN json_extract(part.value, '$.kind') = 'Text'
                      THEN json_extract(part.value, '$.text') END
                  END = ?
          )
    """, (started, prompt)).fetchall()
    require(len(intents) <= 1, "multiple owner operations match the marked synthetic prompt")
    return intents[0] if intents else None


def settled_owner_reply(profile, started, snapshot, pid, prompt, fault_code=None, expected_attempt=None,
                        *, approval=None, mixed_proof=None):
    path = profile / "workspace.sqlite"
    try:
        with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=0.2)) as database:
            database.row_factory = sqlite3.Row
            database.execute("BEGIN")
            owner = marked_owner(database, started, prompt)
            if owner is None:
                return None
            owner_id, session = owner
            if approval is not None:
                require((owner_id, session) == (approval["ownerId"], approval["sessionId"]),
                        "the completed reply is not owned by the approved synthetic turn")
            if fault_code is not None:
                return failed_owner_turn(database, owner_id, started, snapshot, pid, fault_code, expected_attempt)
            observed = database.execute("""
                WITH owner_replies AS (
                    SELECT json_extract(o.payload_json, '$.sessionId') AS session_id,
                           CASE
                               WHEN json_extract(entry.value, '$.replySettlement.kind') = 'WorkspaceReplyCompleted'
                                   THEN json_extract(entry.value, '$.replySettlement.attemptId')
                               WHEN json_extract(entry.value, '$.reconciliation.evidence.kind') = 'WorkspaceReplyCompleted'
                                   THEN json_extract(entry.value, '$.reconciliation.evidence.attemptId')
                           END AS attempt_id
                    FROM operations o
                    JOIN operation_attempts a ON a.operation_id = o.id
                    JOIN json_each(a.observations_json) AS entry
                    WHERE o.id = ? AND o.state = 'ObservedComplete'
                      AND a.state = 'ObservedComplete' AND entry.type = 'object'
                )
                SELECT DISTINCT u.attempt_id
                FROM owner_replies r
                JOIN usage_attempts u ON u.session_id = r.session_id AND u.attempt_id = r.attempt_id
                JOIN usage_attempt_balances b ON b.attempt_id = u.attempt_id
                WHERE u.created_at >= ? AND u.catalog_model_id = ? AND u.endpoint_profile = ?
                  AND u.state = 'Settled'
                  AND json_extract(b.summary_json, '$.outcome') = 'Completed'
                  AND ((u.endpoint_profile = 'EmbeddedLocal' AND b.local_quiescent = 1
                        AND json_extract(u.pricing_snapshot_json, '$.host_process.pid') = ?)
                    OR (u.endpoint_profile = 'CompatibleChat' AND u.connection_id = ?
                        AND EXISTS (
                            SELECT 1 FROM decision_approvals a
                            JOIN protected_route_dispatches d ON d.approval_id = a.id
                            WHERE a.id = ? AND a.state = 'Approved' AND a.target_id = u.session_id
                              AND a.decided_at <= u.created_at
                        )))
            """, (owner_id, started, approval["modelId"] if approval else snapshot,
                  "CompatibleChat" if approval else "EmbeddedLocal", pid,
                  approval["connectionId"] if approval else None, approval["approvalId"] if approval else None)).fetchall()
            if not observed:
                unavailable = database.execute("""
                    SELECT 1 FROM operations o
                    JOIN operation_attempts a ON a.operation_id = o.id
                    JOIN json_each(a.observations_json) AS entry
                    WHERE o.id = ? AND o.state = 'ObservedComplete'
                      AND a.state = 'ObservedComplete' AND entry.type = 'object'
                      AND (json_extract(entry.value, '$.replySettlement.kind') = 'WorkspaceReplyUnavailable'
                           OR json_extract(entry.value, '$.reconciliation.evidence.kind') = 'WorkspaceReplyUnavailable')
                    LIMIT 1
                """, (owner_id,)).fetchone()
                require(unavailable is None, "the marked owner reply settled unavailable")
            require(len(observed) <= 1, "multiple owner replies matched the marked turn")
            if not observed:
                return None
            attempt = observed[0][0]
            if approval is not None:
                require(mixed_proof is not None, "the remote reply needs the canonical protected route verifier")
                final = mixed_proof["read_attempt"](database, attempt)
                windows = {attempt: final}
                mixed_proof["mixed_reply_attempts"](database, windows)
                store = database.execute("SELECT store_id, restore_epoch FROM store_meta WHERE singleton = 1").fetchone()
                disclosure = mixed_proof["read_disclosure"](database, approval["approvalId"], windows, store)
                require(disclosure["remoteAttemptIds"][-1] == attempt
                        and {row["boot"] for row in windows.values()} == {approval["boot"]},
                        "the exact protected owner reply must end in this installed boot")
            return attempt
    except sqlite3.OperationalError as fault:
        if "locked" in str(fault):
            return None
        raise


def serial_tool_attempt(profile, final_id, started):
    path = profile / "workspace.sqlite"
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as database:
        owners = database.execute("""
            SELECT DISTINCT owner.id FROM operations owner
            JOIN operation_attempts work ON work.operation_id = owner.id
            JOIN json_each(work.observations_json) evidence
            WHERE owner.capability = 'workspace.reply' AND owner.state = 'ObservedComplete'
                AND work.state = 'ObservedComplete' AND json_type(owner.payload_json, '$.watcherSource') IS NULL
                AND evidence.type = 'object'
                AND ((json_extract(evidence.value, '$.replySettlement.kind') = 'WorkspaceReplyCompleted'
                      AND json_extract(evidence.value, '$.replySettlement.attemptId') = ?)
                     OR (json_extract(evidence.value, '$.reconciliation.evidence.kind') = 'WorkspaceReplyCompleted'
                         AND json_extract(evidence.value, '$.reconciliation.evidence.attemptId') = ?))
        """, (final_id, final_id)).fetchall()
        require(len(owners) == 1, "the final reply lacks one exact durable owner operation")
        owner, = owners[0]
        matches = database.execute("""
            SELECT earlier.attempt_id
            FROM usage_attempts final JOIN operation_attempts final_op ON final_op.id = final.attempt_id
            JOIN usage_attempts earlier ON earlier.session_id = final.session_id
            JOIN operation_attempts earlier_op ON earlier_op.id = earlier.attempt_id
            JOIN usage_attempt_balances balance ON balance.attempt_id = earlier.attempt_id
            WHERE final.attempt_id = ? AND final.created_at >= ? AND final.endpoint_profile = 'EmbeddedLocal'
                AND earlier.created_at >= ? AND earlier.created_at < final.created_at
                AND earlier_op.boot_id = final_op.boot_id AND earlier.catalog_model_id = final.catalog_model_id
                AND earlier.connection_id = final.connection_id AND earlier.endpoint_profile = final.endpoint_profile
                AND json_extract(earlier.pricing_snapshot_json, '$.context_epoch')
                    IS json_extract(final.pricing_snapshot_json, '$.context_epoch')
                AND earlier.purpose = 'Conversation' AND earlier.state = 'Settled' AND balance.local_quiescent = 1
                AND json_extract(balance.summary_json, '$.outcome') = 'ToolCallsReady'
                AND json_extract(balance.summary_json, '$.finished_at_ms') <= final.created_at
                AND EXISTS (
                    SELECT 1 FROM operation_attempts workspace_attempt JOIN json_each(workspace_attempt.observations_json) seen
                    WHERE workspace_attempt.operation_id = ? AND workspace_attempt.boot_id = earlier_op.boot_id
                        AND seen.type = 'object' AND json_extract(seen.value, '$.requestId') = earlier.request_id
                )
        """, (final_id, started, started, owner)).fetchall()
    require(len(matches) == 1, "the final owner reply does not identify one serial native tool attempt")
    return matches[0][0]


def synthetic_work_root(database, project_name, title):
    roots = database.execute("""
        SELECT w.id FROM work_items w JOIN projects p ON p.id = w.project_id
        WHERE p.title = ? AND w.title = ? AND w.parent_feature_id IS NULL
    """, (project_name, title)).fetchall()
    require(len(roots) == 1, "Work qualification requires a unique synthetic root in the exact project")
    return roots[0][0]


def completed_work_attempt(profile, project, title, snapshot, pid, started, minimum, read_attempt):
    path = profile / "workspace.sqlite"
    try:
        with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=0.2)) as database:
            database.row_factory = sqlite3.Row
            database.execute("BEGIN")
            root = synthetic_work_root(database, project, title)
            executions = database.execute("""
                SELECT id, boot_id, phase, purpose, outcome FROM executions
                WHERE root_id = ? AND created_at >= ?
            """, (root, started)).fetchall()
            require(len(executions) <= 1, "multiple Work executions began after the capacity mark")
            if not executions or executions[0]["phase"] != "Stopped":
                return None
            execution = executions[0]
            require((execution["purpose"], execution["outcome"]) == ("Implementation", "Completed"),
                    "the exact capacity execution did not complete Implementation")
            candidates = database.execute("""
                SELECT attempt_id FROM usage_attempts
                WHERE execution_root_id = ? AND execution_id = ? AND created_at >= ?
                ORDER BY created_at, attempt_id
            """, (root, execution["id"], started)).fetchall()
            qualified = None
            for candidate in candidates:
                attempt = read_attempt(database, candidate["attempt_id"])
                require((attempt["catalog_model_id"], attempt["endpoint_profile"], attempt["boot"], attempt["processId"])
                        == (snapshot, "EmbeddedLocal", execution["boot_id"], pid),
                        "the capacity execution used an unexpected route, boot or process")
                rendered = attempt.get("renderedPromptTokens")
                reserve = attempt["effectiveOutputReservationTokens"]
                output_tokens = attempt["usage"]["output_tokens"]
                if (qualified is None and attempt["state"] == "Settled" and attempt["outcome"] == "Completed"
                        and attempt.get("coordinatorPurpose") == "Implementation" and attempt["purpose"] == "Conversation"
                        and attempt["classification"] == "LocalFree" and attempt["priced_micro_usd"] == 0
                        and attempt["local_quiescent"] == 1 and attempt["unknown_tail"] == 0
                        and attempt["usageObservation"] == "embedded-local-final"
                        and type(rendered) is int and rendered > 0 and type(reserve) is int and reserve > 0
                        and type(output_tokens) is int and output_tokens > 0 and rendered + reserve >= minimum):
                    qualified = attempt["attempt_id"]
            require(qualified is not None, "the completed Work execution lacks the required measured local capacity")
            return qualified
    except sqlite3.OperationalError as error:
        if "locked" in str(error):
            return None
        raise


def work_stop_state(profile, project_name, title, snapshot, pid, started, *, attempt=None, pressed=None):
    path = profile / "workspace.sqlite"
    try:
        with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=0.2)) as database:
            database.execute("BEGIN")
            root = synthetic_work_root(database, project_name, title)
            if attempt is None:
                running = database.execute("""
                    SELECT a.attempt_id, a.catalog_model_id, a.endpoint_profile, a.role, a.purpose, a.created_at,
                           json_extract(a.pricing_snapshot_json, '$.host_process.pid'), a.execution_id, e.phase
                    FROM usage_attempts a LEFT JOIN executions e ON e.id = a.execution_id AND e.root_id = a.execution_root_id
                    WHERE a.execution_root_id = ? AND a.state = 'Dispatched'
                """, (root,)).fetchall()
                require(len(running) <= 1, "multiple dispatched requests belong to the selected Work root")
                if not running:
                    return None
                attempt_id, model, endpoint, role, purpose, created, process, execution, phase = running[0]
                require((model, endpoint, purpose, process) == (snapshot, "EmbeddedLocal", "Conversation", pid)
                        and role in {"IssueCoordinator", "FeatureCoordinator"} and created >= started
                        and execution is not None and phase in {"Claimed", "Running"},
                        "the dispatched Work request differs from the expected native route")
                if phase == "Claimed":
                    return None
                return {"attemptId": attempt_id, "workRoot": root, "executionId": execution}
            require(attempt["workRoot"] == root, "the Work root changed after the positioned Stop")
            settled = database.execute("""
                SELECT a.state, b.local_quiescent, b.unknown_tail,
                       json_extract(b.summary_json, '$.outcome'), json_extract(b.summary_json, '$.finished_at_ms')
                FROM usage_attempts a JOIN usage_attempt_balances b USING(attempt_id)
                WHERE a.attempt_id = ? AND a.execution_root_id = ?
            """, (attempt["attemptId"], root)).fetchone()
            if settled is None or settled[0] != "Settled" or settled[1] != 1:
                return None
            _, _, unknown_tail, outcome, finished = settled
            require(outcome == "Cancelled" and unknown_tail == 0 and type(finished) is int and finished >= pressed,
                    "the exact Work request did not settle as a positioned cancellation")
            activation = database.execute("""
                SELECT phase,outcome,stop_cause,stop_requested_at,stop_acknowledged_at,stopped_at
                FROM executions WHERE id = ? AND root_id = ?
            """, (attempt["executionId"], root)).fetchone()
            if not activation or activation[0] != "Stopped":
                return None
            _, end_state, cause, requested, acknowledged, stopped = activation
            require(end_state == "Cancelled" and cause == "Stop" and all(type(t) is int for t in (requested, acknowledged, stopped))
                    and pressed <= requested <= acknowledged <= stopped,
                    "the selected Work execution did not acknowledge the ordinary Stop")
            stops = database.execute("""
                SELECT id FROM operations WHERE capability = 'runs.stop' AND root_id = ?
                    AND state = 'ObservedComplete' AND created_at BETWEEN ? AND ?
                    AND json_extract(payload_json, '$.executionId') = ? AND json_extract(payload_json, '$.cause') = 'Stop'
            """, (root, pressed, acknowledged, attempt["executionId"])).fetchall()
            if not stops:
                return None
            require(len(stops) == 1, "multiple Stop operations match the selected cancellation")
            return {**attempt, "stopOperationId": stops[0][0], "pressedMs": pressed, "finishedMs": finished,
                    "stopAcknowledgedMs": acknowledged, "outcome": outcome, "localQuiescent": True}
    except sqlite3.OperationalError as error:
        if "locked" in str(error):
            return None
        raise


def commit_positioned_work_stop(process, ready, commit, verify, pid, invocation):
    def positioned():
        require(process.poll() is None, "the verified Work Stop control did not reach its handoff")
        return ready.is_file()

    try:
        poll(positioned, 12, "the verified Work Stop control was not positioned")
        require(verify(), "the selected Work request changed before Stop")
        pressed = epoch_ms()
        write(invocation, {"processId": pid, "requestedMs": pressed})
        commit.touch(exist_ok=False)
        stdout, _ = process.communicate(timeout=12)
        require(process.returncode == 0 and json.loads(stdout) == {"action": "positionWorkStop", "processId": pid},
                "the positioned native Stop invocation did not confirm its outcome")
        return pressed
    finally:
        if process.poll() is None:
            process.terminate()
            process.wait(timeout=10)


def discovery_config(source):
    host = Path(os.environ["DEV_HOST_ROOT"])
    volume = host / "weights"
    inventory_steps = []
    for label in ("Settings", "Models settings", "Chat"):
        inventory_steps.extend([
            {"op": "ui", "action": "invoke", "selector": {"name": label, "type": "Button"}},
            {"op": "ui", "action": "inventory"},
        ])
    # Wait for the async snapshot catalogue load without touching any row's acquisition controls.
    inventory_steps.insert(3, {"op": "ui", "action": "wait", "timeoutSeconds": 30,
                               "selector": {"name": "Qwen4-35B-A3B Q4", "type": "Text",
                                            "includeOffscreen": True}})
    return {"source": source, "mode": "discovery", "sourceVolume": str(volume if volume.is_dir() else host),
            "steps": [{"op": "prepare"}, {"op": "launch"}, {"op": "ui", "action": "inventory"},
                      *inventory_steps, {"op": "close"}]}


def inside(args):
    require(platform.system() == "Windows", "the installed procedure requires interactive Windows x64")
    receipt = read(args.package_receipt)
    source = git(args.checkout, "rev-parse", "HEAD")
    require(args.mode == "discovery" or args.config is not None, "campaign requires the provisioned reviewed procedure")
    config = discovery_config(source) if args.mode == "discovery" else read(args.config)
    require(config["mode"] == args.mode, "Windows procedure mode differs from the reviewed dispatch")
    require(receipt["source"] == config["source"] == source and receipt["platform"] == "cuda",
            "procedure configuration and installer must name the exact checkout")
    require(not git(args.checkout, "status", "--porcelain", "--untracked-files=no"), "expected pristine tracked source")
    require(sha256(args.desktop) == receipt["desktop"]["sha256"], "installed desktop hash does not match package")
    require(re.fullmatch(r"DevWorks CUDA Qualification \d+-\d+ Data", args.profile.name),
            "refusing a production or unrecognized profile directory")
    require(args.shortcut.suffix.lower() == ".lnk" and args.shortcut.stem + " Data" == args.profile.name
            and args.desktop.parent.name == args.shortcut.stem, "shortcut, install and profile identities differ")
    mode = config["mode"]
    custody = None
    audit_witness = None
    restart_probes = None
    if mode == "campaign":
        require(all(gates(args.checkout).values()) and all(
            subprocess.run(["git", "merge-base", "--is-ancestor", revision, source], cwd=args.checkout).returncode == 0
            for revision in REQUIRED_CAMPAIGN_COMMITS), "this package lacks the integrated owner controls")
        require(config["runtimeCommit"] == receipt["runtime"]["commit"], "campaign configuration runtime differs from the package")
        require(config["kind"] == "DW-592WindowsPhase" and config["schemaVersion"] == 1, "unexpected campaign procedure schema")
        require(config.get("syntheticCaseOnly") is True and args.custody is not None,
                "the approved synthetic campaign requires staged Windows custody")
        custody = read(args.custody)
        require((custody["kind"], custody["schemaVersion"], custody["source"], custody["runtimeCommit"],
                 custody["desktopSha256"], custody["packageReceiptSha256"], custody["profileName"], custody["ownerApproved"]) ==
                ("DW-592WindowsCustody", 1, source, receipt["runtime"]["commit"], receipt["desktop"]["sha256"],
                 sha256(args.package_receipt), args.profile.name, True),
                "egress custody did not approve this exact package, installed desktop and disposable profile")
        probes = custody["mixedProbeSteps" if args.prepared_plan else "offlineProbeSteps"]
        require(isinstance(probes, list) and 0 < len(probes) <= 40, "expected a bounded set of approved connection probes")
        restart_probes = custody.get("restartProbeSteps")
        if "auditWitness" in custody:
            witness = runpy.run_path(str(HERE / "windows-witness.py"))["AuditWitness"]
            audit_witness = witness(custody["auditWitness"])
    steps = config["steps"]
    require(isinstance(steps, list) and 0 < len(steps) <= 1000, "expected a bounded, explicit desktop procedure")
    if mode == "campaign":
        require_restart_probes(steps, restart_probes)
    allowed_discovery = {"prepare", "launch", "close", "ui"}
    evidence = args.evidence.resolve()
    actions_dir = evidence / "uia"
    actions_dir.mkdir()
    input_dir = evidence / "private-ui-input"
    input_dir.mkdir()
    profile = args.profile.resolve()
    tools = args.checkout / "tools/validation/installed_local_proof.py"
    plan = args.prepared_plan.resolve(strict=True) if args.prepared_plan else evidence / "prepared" / "plan.json"
    if args.prepared_plan:
        external = read(plan)
        execution = read(evidence / "execution-host.json")
        require((external["source"], external["platform"], external["packageReceiptSha256"],
                 external["device"]["uuid"], external["installedExecutableSha256"]) ==
                (source, "cuda", sha256(args.package_receipt), execution["selectedCudaUuid"], receipt["desktop"]["sha256"]),
                "the second disposable profile must reuse the exact package, plan and native CUDA lease")
        pinned_proof = runpy.run_path(str(args.checkout / "tools/validation/installed_local_proof.py"))
        pinned_proof["require_execution_scope"](external)
    desktop_pid = None
    responder = None
    endpoint = None
    fixture_started = None
    reviewed_loopback = None
    loopback_alias_switches = {}
    marks = {}
    owner_prompts = {}
    owner_replies = {}
    owner_reply_starts = {}
    owner_reply_prompt_tags = {}
    owner_faults = {}
    stopped_work = {}
    completed_work = {}
    process_ids = []
    observers = {}
    observer_failures = {}
    picker_invocations = {}
    active_egress = None
    audit_mark = None
    egress_history = []
    restart_scope = ExitStack()
    restart_control = None
    probe_connections = None
    probe_port = None
    probe_active = False
    disturbance = None
    verified_shard = None
    verified_models = set()
    repaired_at = None
    # Windows command paths are passed via environment rather than PowerShell expression interpolation.
    env = {**os.environ, "DW472_EXACT_EXE": str(args.desktop), "DW472_EXACT_LINK": str(args.shortcut)}
    for key in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"):
        env.pop(key, None)
    host_expr = ("$session=(Get-Process -Id $PID).SessionId; "
                 "$p=@([Diagnostics.Process]::GetProcessesByName('devworks-desktop') | "
                 "Where-Object {$_.SessionId -eq $session -and $_.Path -ieq $env:DW472_EXACT_EXE -and "
                 "$_.MainWindowTitle -eq 'DevWorks'}); "
                 "if($p.Count -eq 1){$p[0].Id}elseif($p.Count -gt 1){throw 'Ambiguous installed app window'}")
    powershell = ["powershell.exe", "-NoProfile", "-NonInteractive"]

    def app_window():
        result = subprocess.check_output([*powershell, "-Command", host_expr], env=env, encoding="utf-8-sig").strip()
        return int(result) if result else None

    def local_tool(*arguments):
        return run([sys.executable, "-I", tools, *arguments], args.checkout)

    def bound_plan():
        return ("--plan", plan, "--plan-sha256", sha256(plan))

    def output(name):
        require(re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]*", name), "expected a simple evidence filename")
        return evidence / name

    def windows_egress(kind, pid=None, record=None, started=None, final=False):
        if audit_witness:
            arguments = {}
            if pid is not None:
                arguments.update(pid=pid, startedMs=started)
            if record is not None:
                arguments.update(record=record, final=final)
            result = audit_witness.request(kind, arguments)
        else:
            call = [*powershell, "-File", HERE / "windows-egress.ps1", "-Mode", kind, "-Desktop", args.desktop,
                    "-Profile", args.profile, "-DesktopSha", receipt["desktop"]["sha256"], "-RuleName", custody["firewallRule"]]
            if pid is not None:
                call.extend(["-AppPid", pid])
            if record is not None:
                call.extend(["-BeforeRecord", record, "-StartedMs", started, "-MarkerSha", audit_mark["markerSha"]])
            if final:
                time.sleep(2)
            result = json.loads(run(call))
        require(result["ruleName"] == custody["firewallRule"],
                "the observed Windows Firewall rule differed from the approved rule")
        SAFETY["verify_addresses"](result["addresses"])
        return result

    def run_connection_controls(record, started, number):
        nonlocal probe_active, probe_port, restart_control, probe_connections
        identity = windows_egress("process", desktop_pid, started=started)
        require(identity["processId"] == desktop_pid and identity["creationMs"] >= started,
                "the audit reader did not confirm the expected new desktop process")
        restarting = bool(egress_history)
        if restart_probes is None:
            responder_scope = SAFETY["control_responder"]()
        else:
            if restart_control is None:
                restart_control = restart_scope.enter_context(SAFETY["control_responder"]())
            responder_scope = nullcontext(restart_control)
        with responder_scope as (port, fresh_hits):
            probe_active = True
            probe_port = port
            try:
                if restarting:
                    require({name: row[:2] for name, row in probe_connection_rows(profile, port).items()} ==
                            {name: row[:2] for name, row in probe_connections.items()},
                            "restart did not reopen the original synthetic connection rows")
                for index, instruction in enumerate(restart_probes if restarting else probes, 1):
                    require(admits_connection_probe(instruction),
                            "connection probe cannot import, send or change arbitrary settings")
                    action(instruction, f"{number}-probe-{index}")

                def observed():
                    data = windows_egress("audit", desktop_pid, record, started)
                    return SAFETY["verify_audit"](data["events"], port, fresh_hits(started))

                positive_record = poll(observed, 30, "the installed PID did not produce both blocked non-loopback and permitted loopback controls")
                if restart_probes is not None:
                    def observed_rows():
                        rows = probe_connection_rows(profile, port)
                        return rows if observed_probe_connections(rows, started, probe_connections) else None

                    probe_connections = poll(observed_rows, 30, "both exact synthetic connection rows need a fresh checked result")
            finally:
                probe_active = False
                probe_port = None
        result = {"pid": desktop_pid, "record": record, "startedMs": started, "positivePort": port,
                  "positiveRecord": positive_record}
        if probe_connections is not None:
            result["connections"] = {name: {"id": row[0], "checkedAtMs": row[2]}
                                     for name, row in probe_connections.items()}
        return result

    def close_egress():
        data = windows_egress("audit", active_egress["pid"], active_egress["record"], active_egress["startedMs"], final=True)
        require(SAFETY["verify_audit"](data["events"], active_egress["positivePort"],
                                       positive_record=active_egress["positiveRecord"]),
                "the final Windows audit did not retain both installed-process controls")
        result = {**active_egress, "endedMs": epoch_ms(), "lastRecord": data["lastRecord"],
                  "nonLoopbackAllowed": 0, "blockedProbe": True, "loopbackProbe": True}
        egress_history.append(result)
        write(output(f"egress-boot-{len(egress_history)}.json"), {
            **result, "desktopSha256": receipt["desktop"]["sha256"], "profileSha256": hashlib.sha256(
                str(profile).encode("utf-8")
            ).hexdigest()
        })

    def selector_text(instruction):
        value = instruction.get("value")
        if value in ("$controlBlocked", "$controlLoopback"):
            require(probe_active and probe_port, "the egress probe controls are not active")
            return SAFETY["NEGATIVE_URL"] if value == "$controlBlocked" else f"http://127.0.0.1:{probe_port}/v1"
        if value == "$loopback":
            require(endpoint and LOOPBACK.fullmatch(endpoint), "start the protected loopback fixture first")
            return endpoint
        if instruction.get("preparedFile"):
            name = instruction["preparedFile"]
            require(name in {"authorized-red-square.png", "coordinator-input.txt"}, "unexpected prepared file")
            path = plan.parent / name
            digest = next(row["sha256"] for row in read(plan)["fixtures"] if row["file"] == name)
            require(sha256(path) == digest, "prepared synthetic input changed")
            return path.read_text(encoding="utf-8") if name.endswith(".txt") else str(path)
        if instruction.get("snapshotFolder"):
            case = instruction["snapshotFolder"]
            source_folder = Path(config["snapshotImportRoots"][case])
            require(source_folder.is_absolute() and source_folder.is_dir()
                    and not source_folder.resolve().is_relative_to(profile), "expected a prepositioned source outside the disposable profile")
            [row] = [item for item in read(plan)["cases"] if item["id"] == case and "snapshot" in item]
            require(row["diskCheck"]["ready"], "recorded package plan did not admit snapshot storage")
            required = row["snapshot"]["total_bytes"] + 1024**3
            require(shutil.disk_usage(profile.parent).free >= required, "live product volume no longer fits the selected import")
            subfolder = row["snapshot"]["subfolder"]
            require(not subfolder or source_folder.name.lower() == subfolder, "select the pinned tier subfolder")
            return str(source_folder)
        require(isinstance(value, str), "expected a synthetic text value")
        if re.match(r"(?i)https?://", value.strip()):
            require(value == endpoint, "the only writable URL is the exact running loopback fixture")
        return value

    def pinned_shard(case):
        proof = runpy.run_path(str(tools))
        catalogue = read(proof["CATALOG_PATH"])
        [row] = [row for row in catalogue["snapshots"] if row["identity"] == case["snapshot"]["identity"]]
        artifact = catalogue["artifacts"][row["artifact"]]
        member = custody["positionTableShard"]
        [pin] = [file for file in artifact["files"] if str(PurePosixPath(file[0]).relative_to(artifact["subfolder"])) == member]
        return SAFETY["selected_shard"](profile, row["identity"], member), pin[1], pin[2]

    def fingerprint(path):
        info = path.stat()
        return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns

    def observed_attempt(identity, after):
        # Read the live WAL through SQLite, without opening it for writes or persisting any prompt.
        database = profile / "workspace.sqlite"
        with closing(sqlite3.connect(database.resolve().as_uri() + "?mode=ro", uri=True, timeout=2)) as connection:
            attempts = connection.execute("""
                SELECT attempt_id, created_at FROM usage_attempts
                WHERE catalog_model_id=? AND endpoint_profile='EmbeddedLocal' AND state='Dispatched'
                  AND created_at>=?
            """, (identity, after)).fetchall()
        require(len(attempts) == 1, "the exact installed snapshot does not have one visibly running native attempt")
        return attempts[0]

    def close_observer(name):
        process, stop, _ = observers.pop(name)
        failure = stop_ui_observer(process, stop)
        if failure is not None:
            observer_failures[name] = failure
        return failure

    def action(instruction, number, reviewed_approval=None):
        nonlocal desktop_pid, responder, endpoint, fixture_started, active_egress, audit_mark, disturbance, verified_shard, repaired_at
        nonlocal reviewed_loopback
        op = instruction["op"]
        if mode == "campaign" and desktop_pid is not None and not probe_active:
            require(active_egress is not None, "the exact installed process did not pass egress admission")
        if mode == "discovery":
            require(op in allowed_discovery and (op != "ui" or instruction["action"] in {"wait", "inventory"}
                                              or instruction.get("selector", {}).get("name") in
                                              {"Settings", "Models settings", "Chat"}),
                    "discovery permits only read-only accessible observations")
        if op == "prepare":
            uuid = os.environ["DEVWORKS_PROOF_CUDA_GPU"]
            require(uuid == os.environ["CUDA_VISIBLE_DEVICES"],
                    "the exact CUDA lease does not own this process")
            require(not args.prepared_plan, "a second isolated profile must reuse the sealed plan bytes")
            volume = profile.parent
            local_tool("prepare", "--package-receipt", args.package_receipt, "--output", plan.parent,
                       "--profile-volume", volume, "--weights-volume", volume,
                       "--staging-volume", Path(config["sourceVolume"]), "--gpu-uuid", uuid,
                       "--execution-host", evidence / "execution-host.json")
        elif op == "mark":
            key = instruction["name"]
            require(key not in marks, "duplicate qualification phase marker")
            marks[key] = epoch_ms()
        elif op in {"launch", "restart", "close"}:
            if op in {"restart", "close"}:
                require(desktop_pid is not None, "cannot close an unowned desktop")
                close = "$p=Get-Process -Id " + str(desktop_pid) + (
                    ";if($p.Path -ine $env:DW472_EXACT_EXE -or $p.SessionId -ne (Get-Process -Id $PID).SessionId)"
                    "{throw 'Unexpected desktop owner'};"
                    "$null=$p.Handle;"
                    "if(!$p.CloseMainWindow() -or !$p.WaitForExit(60000) -or $p.ExitCode -ne 0)"
                    "{throw 'The normal close did not settle cleanly'}")
                subprocess.run([*powershell, "-Command", close], env=env, check=True)
                if mode == "campaign":
                    close_egress()
                    active_egress = None
                desktop_pid = None
            if op in {"launch", "restart"}:
                require(desktop_pid is None and not app_window(), "the exact installed desktop is already open")
                audit_mark = windows_egress("policy") if mode == "campaign" else None
                started = epoch_ms()
                subprocess.run([*powershell, "-Command", "Start-Process -FilePath $env:DW472_EXACT_LINK"],
                               env=env, check=True)
                desktop_pid = poll(app_window, 90, "ordinary CUDA Start shortcut did not become interactive")
                process_ids.append({"pid": desktop_pid, "startedMs": started})
                if mode == "campaign":
                    active_egress = run_connection_controls(audit_mark["record"], started, number)
        elif op == "egressWitness":
            require(mode == "campaign" and not desktop_pid and egress_history, "close all audited campaign boots first")
            write(output(instruction["file"]), {
                "kind": "DW-472Offline", "case": instruction["case"], "method": "Windows Firewall/WFP",
                "planSha256": sha256(plan), "desktopSha256": receipt["desktop"]["sha256"],
                "processIds": list(dict.fromkeys(boot["pid"] for boot in egress_history)),
                "startedMs": egress_history[0]["startedMs"], "endedMs": egress_history[-1]["endedMs"],
                "nonLoopbackAllowed": 0, "blockedProbe": True,
            })
        elif op == "ui":
            require(desktop_pid is not None, "no previously verified DevWorks window")
            request = {key: val for key, val in instruction.items() if key not in {"op", "tag"}}
            reasoning_observer = live_reasoning_observer(request, observers, desktop_pid)
            fixture_model_disclosure = is_fixture_model_disclosure(request, responder)
            original_pin = None
            require(request["action"] in {"invoke", "set", "check", "wait", "inventory", "checkFolderClosed",
                                          "checkAttachmentClosed", "selectFolder", "selectAttachment"}
                    or (request["action"] == "reviewedApprove" and reviewed_approval is not None)
                    or (mode == "campaign" and not probe_active and
                        (request["action"] in {"selectModel", "selectLoopbackModel", "selectEffort"}
                         or (request["action"] == "selectFixtureOption" and responder and responder.poll() is None)
                         or is_tool_settings_disclosure(request)
                         or fixture_model_disclosure
                         or reasoning_observer is not None))
                    or (probe_active and is_probe_disclosure(instruction)),
                    "unsupported UI action")
            if request["action"] == "selectModel":
                request["selector"] = verified_model_selector(request, verified_models)
                del request["case"]
            elif request["action"] == "selectLoopbackModel":
                require(set(request) <= {"action", "timeoutSeconds", "localReply", "calibrateActivation", "toolCapable"}
                        and endpoint and LOOPBACK.fullmatch(endpoint)
                        and fixture_started is not None and responder is not None and responder.poll() is None,
                        "selectLoopbackModel requires the live frozen synthetic loopback fixture")
                tool_capable = request.pop("toolCapable", False)
                require(type(tool_capable) is bool, "toolCapable must be a fixture selection flag")
                calibration = request.pop("calibrateActivation", False)
                require(type(calibration) is bool and not (calibration and "localReply" in request),
                        "selection calibration requires a fresh, unpinned chat")
                require(not tool_capable or calibration or "localReply" in request,
                        "the tool-capable fixture requires a verified conversation switch or calibration")
                request["selector"] = poll(
                    lambda: verified_loopback_model(profile, endpoint, fixture_started, tool_capable=tool_capable),
                    request.get("timeoutSeconds", 30), "the exact fixture model did not become selectable",
                )
                require(responder.poll() is None, "the approved loopback fixture exited before model selection")
                if calibration:
                    with closing(sqlite3.connect((profile / "workspace.sqlite").as_uri() + "?mode=ro",
                                                 uri=True, timeout=2)) as database:
                        require(database.execute("""
                            SELECT 1 FROM transcript_chunks WHERE kind = 'UserMessage'
                            UNION ALL SELECT 1 FROM usage_attempts LIMIT 1
                        """).fetchone() is None, "selection calibration cannot run in a used conversation profile")
                    request["calibrateFixtureActivation"] = True
                if "localReply" in request:
                    name = request.pop("localReply")
                    attempt = owner_replies[name]
                    original_pin = installed_conversation_pin(profile, attempt, desktop_pid)
                    require(original_pin[4] == "EmbeddedLocal", "the marked conversation must retain its local route before switching")
                    prompt = owner_prompts[owner_reply_prompt_tags[name]]
                    with closing(sqlite3.connect((profile / "workspace.sqlite").as_uri() + "?mode=ro",
                                                 uri=True, timeout=2)) as database:
                        owner = marked_owner(database, 0, prompt)
                    require(owner and owner[1] == original_pin[0], "the local owner marker does not uniquely identify this conversation")
                    request["confirmPinnedSwitch"] = True
                    request["conversationMarkerSha256"] = hashlib.sha256(prompt.encode()).hexdigest()
                request["action"] = "selectModel"
                request["syntheticLoopback"] = True
            elif request["action"] == "selectEffort":
                request.update(verified_effort_choice(request, verified_models, read(plan)["cases"]))
                del request["case"], request["effort"]
            if request["action"] == "selectFolder":
                key = request.get("picker")
                require(mode == "campaign" and set(request) <= {"action", "picker", "snapshotFolder", "timeoutSeconds"}
                        and isinstance(request.get("snapshotFolder"), str) and request["snapshotFolder"]
                        and isinstance(key, str) and set(picker_invocations) == {key},
                        "selectFolder requires one pending model picker and a provisioned snapshot")
                picker, picker_request, _ = picker_invocations[key]
                # UI Automation may return before the asynchronous native dialog has appeared.
                require(picker.poll() in (None, 0) and read(picker_request)["selector"]["name"] in
                        MODEL_FOLDER_PICKERS,
                        "selectFolder requires an active model import or repair picker")
                request["value"] = selector_text(request)
                del request["picker"], request["snapshotFolder"]
            if request["action"] == "selectAttachment":
                key = request.get("picker")
                require(mode == "campaign" and isinstance(key, str) and set(picker_invocations) == {key},
                        "selectAttachment requires one pending native attachment picker")
                picker, picker_request, _ = picker_invocations[key]
                require(picker.poll() in (None, 0) and is_attachment_picker_choice(request, read(picker_request)),
                        "selectAttachment requires the exact native picker and prepared synthetic image")
                request["value"] = selector_text(request)
                del request["picker"], request["preparedFile"]
            if request["action"] == "set":
                request["value"] = selector_text(request)
                for key in ("preparedFile", "snapshotFolder"):
                    request.pop(key, None)
                if request["selector"]["name"] == "Message the workspace coordinator" and "tag" in instruction:
                    tag = instruction["tag"]
                    require(isinstance(tag, str) and tag and tag not in owner_prompts,
                            "use a unique tag for the synthetic owner prompt")
                    owner_prompts[tag] = request["value"]
            if request["action"] == "invoke":
                name = request["selector"]["name"]
                require(name not in {"Download", "Repair by download"}, "controller admits only prepositioned snapshot imports")
                if name in MODEL_FOLDER_PICKERS:
                    require(mode == "campaign" and request.get("pickerInvoke") and not picker_invocations
                            and request["selector"].get("modelRow"),
                            "open one exact model import or repair picker at a time")
                    action({"op": "ui", "action": "checkFolderClosed"}, f"{number}-folder-closed")
                if name == "Attach images or files" and request.get("pickerInvoke"):
                    require(mode == "campaign" and not picker_invocations
                            and request["selector"] == {"name": name, "type": "Button"},
                            "open one exact native attachment picker at a time")
                    action({"op": "ui", "action": "checkAttachmentClosed"}, f"{number}-attachment-closed")
                require(name not in {REVIEWED_APPROVE, "Override evaluation and approve exact proposal"},
                        "use the exact reviewed synthetic loopback approval")
            instruction_path = input_dir / f"{number}.json"
            write(instruction_path, request)
            command = [*powershell, "-STA", "-File", str(HERE / "windows-uia.ps1"), "-ProcessId", str(desktop_pid),
                       "-Desktop", str(args.desktop), "-Instruction", str(instruction_path)]
            if instruction.get("pickerInvoke"):
                key = instruction["pickerInvoke"]
                require(key not in picker_invocations and request["action"] == "invoke"
                        and request["selector"]["name"] in MODEL_FOLDER_PICKERS | {"Attach images or files"},
                        "background invoke is restricted to the known native pickers")
                proc = subprocess.Popen(command, stdout=subprocess.PIPE, encoding="utf-8-sig")
                picker_invocations[key] = (proc, instruction_path, actions_dir / f"{number}.json")
            else:
                try:
                    result = json.loads(run(command))
                    if request["action"] == "selectModel":
                        require(result.get("selectedModel") == request["selector"]["name"]
                                and result.get("processId") == desktop_pid, "the exact window did not confirm its model selection")
                        if original_pin is not None or request.get("calibrateFixtureActivation"):
                            require(result.get("selectionInput") in {"toggle", "invoke", "select"},
                                    "the exact fixture choice did not confirm its accessible selection")
                        if original_pin is not None:
                            with closing(sqlite3.connect((profile / "workspace.sqlite").as_uri() + "?mode=ro",
                                                         uri=True, timeout=2)) as database:
                                database.execute("BEGIN")
                                target = loopback_route(database, endpoint, fixture_started, tool_capable=tool_capable)
                            require(target, "the selected loopback model no longer matches its verified connection")
                            def pin_saved():
                                changed = installed_conversation_pin(profile, attempt, desktop_pid)
                                return (changed[0] == original_pin[0] and changed[1] > original_pin[1]
                                        and changed[2:] == (*target, "CompatibleChat"))

                            poll(pin_saved, 15, "the verified model selection did not change the exact local conversation's durable pin")
                            if tool_capable:
                                loopback_alias_switches[(desktop_pid, process_ids[-1]["startedMs"], attempt)] = target
                    elif request["action"] == "selectEffort":
                        require(result.get("selectedModel") == request["modelLabel"]
                                and result.get("selectedEffort") == request["selector"]["name"]
                                and result.get("processId") == desktop_pid,
                                "the exact window did not confirm its model and effort selection")
                    elif reasoning_observer is not None:
                        require_reasoning_expansion(result, desktop_pid, reasoning_observer)
                    elif fixture_model_disclosure:
                        require(result.get("expanded") is True and result.get("processId") == desktop_pid
                                and responder.poll() is None,
                                "the manual model form did not open with its original fixture")
                    write(actions_dir / f"{number}.json", result)
                    return result
                except (subprocess.CalledProcessError, ValueError):
                    if original_pin is not None:
                        changed = installed_conversation_pin(profile, attempt, desktop_pid)
                        write(actions_dir / f"{number}-pin-state.json", {
                            "sessionUnchanged": changed[0] == original_pin[0],
                            "revisionBefore": original_pin[1], "revisionAfter": changed[1],
                            "previouslyLocal": original_pin[4] == "EmbeddedLocal",
                            "stillLocal": changed[4] == "EmbeddedLocal",
                            "compatibleChat": changed[4] == "CompatibleChat",
                        })
                    raise
                finally:
                    instruction_path.unlink()
        elif op == "joinPicker":
            proc, instruction_path, log = picker_invocations.pop(instruction["name"])
            try:
                result, _ = proc.communicate(timeout=45)
                require(proc.returncode == 0, "the native picker action did not settle")
                write(log, json.loads(result))
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=10)
                instruction_path.unlink()
        elif op == "startObserve":
            require(desktop_pid is not None and app_window() == desktop_pid, "no verified desktop to observe")
            name = instruction["name"]
            require(name not in observers, "duplicate UI observer")
            stop = output(f"{name}.observer-stop")
            request = input_dir / f"{number}.json"
            write(request, {"action": "watch", "durationSeconds": instruction.get("durationSeconds", 300),
                            "stopFile": str(stop)})
            path = output(f"{name}.uia.jsonl")
            with path.open("x", encoding="utf-8") as samples:
                proc = subprocess.Popen([*powershell, "-STA", "-File", str(HERE / "windows-uia.ps1"),
                                         "-ProcessId", str(desktop_pid), "-Desktop", str(args.desktop),
                                         "-Instruction", str(request)], stdout=samples)
            observers[name] = (proc, stop, desktop_pid)
        elif op == "endObserve":
            failure = close_observer(instruction["name"])
            require(failure is None, failure)
        elif op == "verify":
            [case] = [item for item in read(plan)["cases"] if item["id"] == instruction["case"] and "snapshot" in item]
            target = output(instruction["file"])
            snapshot = case["snapshot"]
            if "waitReadySeconds" in instruction:
                require(mode == "campaign" and desktop_pid and app_window() == desktop_pid,
                        "snapshot readiness requires the verified installed desktop")
                ready = poll(lambda: installed_snapshot_ready(profile, snapshot), instruction["waitReadySeconds"],
                             "the frozen installed snapshot did not reach its durable enabled Ready state")
                require(app_window() == desktop_pid, "the verified desktop exited while waiting for snapshot readiness")
                write(output(instruction["file"] + ".ready"),
                      {**ready, "processId": desktop_pid, "observedMs": epoch_ms(), "planSha256": sha256(plan)})
            local_tool("verify-snapshot", *bound_plan(), "--case", case["id"], "--snapshot",
                       profile / "model-snapshots" / snapshot["identity"], "--output", target)
            verified_models.add(case["id"])
            if case["id"] == "qwen4-q4" and mode == "campaign" and not args.prepared_plan and disturbance is None:
                shard, size, digest = pinned_shard(case)
                require(shard.stat().st_size == size, "verified managed position table changed")
                verified_shard = (fingerprint(shard), digest)
        elif op == "disturbPositionTable":
            require(mode == "campaign" and not args.prepared_plan and desktop_pid and verified_shard and disturbance is None,
                    "the position-table check needs a freshly verified running offline Qwen 4 Q4 installation")
            action({"op": "ui", "action": "wait", "selector": {"name": "Streaming response", "type": "Text"}},
                   f"{number}-stream")
            [case] = [item for item in read(plan)["cases"] if item["id"] == "qwen4-q4"]
            identity = case["snapshot"]["identity"]
            attempt, created = observed_attempt(identity, marks[instruction["startedMark"]])
            shard, _, digest = pinned_shard(case)
            require((fingerprint(shard), digest) == verified_shard, "managed position table changed since full verification")
            quarantine = profile / ".dw472-position-table"
            quarantine.mkdir()
            # A rename preserves the original bytes inside this disposable profile. A sharing
            # violation fails the witness instead of changing the shared source or truncating a live file.
            shard.rename(quarantine / shard.name)
            verified_models.discard("qwen4-q4")
            disturbance = {"attemptId": attempt, "generationStartedMs": created, "disturbedMs": epoch_ms(),
                           "disturbedFileSha256": digest, "snapshot": identity, "pid": desktop_pid}
            write(output("position-table-disturbance.json"), disturbance)
        elif op == "recordRepair":
            require(disturbance and desktop_pid and desktop_pid != disturbance["pid"] and repaired_at is None,
                    "repair must use the same disposable profile in a new clean boot")
            missing = output(instruction["missingProfile"])
            captured = read(missing)
            failed = captured["attempts"][disturbance["attemptId"]]
            require((captured["kind"], captured["planSha256"], captured["desktopSha256"]) ==
                    ("DW-472InstalledProfile", sha256(plan), receipt["desktop"]["sha256"])
                    and captured["snapshotStates"][disturbance["snapshot"]]["state"] == "missing"
                    and failed["outcome"] == "Failed"
                    and any(fault.endswith(":LocalSnapshotUnreadable") for fault in failed["faults"]),
                    "normal close must have captured the same snapshot's positioned fault and Missing state")
            # The owner UI must have completed Repair by import from the pinned external source.
            repaired_at = epoch_ms()
            verified = output(instruction["verifiedFile"])
            local_tool("verify-snapshot", *bound_plan(), "--case", "qwen4-q4", "--snapshot",
                       profile / "model-snapshots" / disturbance["snapshot"], "--output", verified)
            verified_models.add("qwen4-q4")
            common = {"kind": "DW-472Observation", "case": "device-release", "planSha256": sha256(plan),
                      "desktopSha256": receipt["desktop"]["sha256"]}
            write(output(instruction["unreadableWitness"]), {
                **common, "check": "snapshotUnreadable", "attemptId": disturbance["attemptId"],
                "generationStartedMs": disturbance["generationStartedMs"], "disturbedMs": disturbance["disturbedMs"],
                "disturbedFileSha256": disturbance["disturbedFileSha256"],
                "missingProfile": {"file": missing.name, "sha256": sha256(missing)},
            })
            disturbance["verifiedSnapshot"] = {"file": verified.name, "sha256": sha256(verified)}
        elif op == "repairWitness":
            require(disturbance and repaired_at and desktop_pid is None, "capture the repaired profile after a clean close")
            restored_profile = output(instruction["restoredProfile"])
            captured = read(restored_profile)
            roles = read(output(restored_profile.name + ".roles"))
            attempt = roles[instruction["attemptRole"]]
            restored = captured["attempts"][attempt]
            require(captured["snapshotStates"][disturbance["snapshot"]]["state"] == "ready"
                    and restored["catalog_model_id"] == disturbance["snapshot"]
                    and restored["outcome"] == "Completed" and restored["created_at"] >= repaired_at,
                    "the same exact snapshot did not settle successfully after native repair")
            write(output(instruction["file"]), {"kind": "DW-472Observation", "case": "device-release",
                 "check": "snapshotRepaired", "attemptId": attempt, "restoredMs": repaired_at,
                 "verifiedSnapshot": disturbance["verifiedSnapshot"], "planSha256": sha256(plan),
                 "desktopSha256": receipt["desktop"]["sha256"]})
        elif op == "inventory":
            require(desktop_pid is None and not app_window(), "inventory requires the stopped profile")
            write(output(instruction["file"]), inventory(profile, marks))
        elif op == "approveLoopback":
            require(set(instruction) <= {"op", "localReply", "startedMark", "promptTag", "seconds"}
                    and mode == "campaign" and not probe_active and config.get("approveSyntheticLoopback") is True
                    and desktop_pid and app_window() == desktop_pid and reviewed_loopback is None
                    and endpoint and LOOPBACK.fullmatch(endpoint)
                    and fixture_started is not None and responder and responder.poll() is None,
                    "approval requires the live frozen fixture and the authorized disposable desktop")
            name = instruction["localReply"]
            started = marks[instruction["startedMark"]]
            require(process_ids[-1]["startedMs"] <= owner_reply_starts[name] < started,
                    "record the local owner reply and mark the remote turn in the same installed boot")
            prompt = owner_prompts[instruction["promptTag"]]
            digest_json = runpy.run_path(str(tools))["digest_json"]
            alias_switch = (desktop_pid, process_ids[-1]["startedMs"], owner_replies[name])
            inspect = lambda: pending_loopback_approval(
                profile, owner_replies[name], started, desktop_pid, prompt, endpoint, fixture_started, digest_json,
                expected_tool_route=loopback_alias_switches.get(alias_switch))
            seconds = instruction.get("seconds", 45)
            require(type(seconds) is int and 1 <= seconds <= 180, "expect a bounded approval wait")
            reviewed = poll(inspect, seconds, "no unique pending disclosure for the marked synthetic turn")
            proposal = reviewed["approvalId"]

            def click(label, suffix):
                action({"op": "ui", "action": "invoke", "selector": {"name": label, "type": "Button"}},
                       f"{number}-{suffix}")

            click("Approvals", "approvals")
            click(f"Inspect proposal {proposal}", "inspect")
            action({"op": "ui", "action": "set",
                    "selector": {"name": "Decision rationale", "type": "Edit", "includeOffscreen": True},
                    "value": "Approve the exact synthetic DW-F22 context transfer to the disposable loopback fixture."},
                   f"{number}-rationale")
            require(responder.poll() is None and inspect() == reviewed, "the pending disclosure or fixture changed")
            trace_file = evidence / "mixed-responder.jsonl"
            trace_bytes = trace_file.read_bytes()
            require(trace_bytes.count(b"\n") == 1 and trace_bytes.endswith(b"\n"),
                    "the responder observed traffic before approval")
            trace = json.loads(trace_bytes)
            require(responder.poll() is None
                    and trace["event"] == "start" and trace["protectedRouting"] is True
                    and trace["endpointSha256"] == hashlib.sha256(endpoint.encode("ascii")).hexdigest()
                    and trace["manifestSha256"] == config["loopback"]["manifestSha256"],
                    "the responder differs from the exact protected fixture")
            trace_sha = hashlib.sha256(trace_bytes).hexdigest()
            ui_receipt = action({"op": "ui", "action": "reviewedApprove",
                                 "selector": {"name": REVIEWED_APPROVE, "type": "Button"},
                                 "heading": f"Proposal {proposal} @ {reviewed['revision']}",
                                 "reviewedSha256s": reviewed["reviewedSha256s"], "traceFile": str(trace_file),
                                 "traceSha256": trace_sha}, number, reviewed_approval=reviewed)
            require(ui_receipt.get("processId") == desktop_pid and ui_receipt.get("traceSha256") == trace_sha
                    and ui_receipt.get("reviewedSha256") in reviewed["reviewedSha256s"],
                    "the review did not confirm the exact installed detail and unchanged fixture trace")
            reviewed_loopback = {**reviewed, "pid": desktop_pid, "started": started,
                                 "promptTag": instruction["promptTag"], "localAttempt": owner_replies[name]}
        elif op in {"awaitOwnerReply", "awaitOwnerFault", "awaitLoopbackReply"}:
            require(mode == "campaign" and desktop_pid and app_window() == desktop_pid,
                    "wait for an owner reply in the verified installed desktop")
            name = instruction["name"]
            started = marks[instruction["startedMark"]]
            require(isinstance(name, str) and name and name not in owner_replies and name not in owner_faults
                    and started >= process_ids[-1]["startedMs"],
                    "record one owner reply after a mark in the current installed boot")
            prompt = owner_prompts[instruction["promptTag"]]
            require(prompt.strip(), "the tagged owner prompt must contain synthetic text")
            approval = None
            mixed_proof = None
            snapshot = None
            if op == "awaitLoopbackReply":
                approval = reviewed_loopback
                require(approval and (approval["pid"], approval["started"], approval["promptTag"])
                        == (desktop_pid, started, instruction["promptTag"])
                        and responder and responder.poll() is None,
                        "wait for the approved synthetic reply in the same installed boot")
                mixed_proof = runpy.run_path(str(tools))
            else:
                [case] = [entry for entry in read(plan)["cases"] if entry["id"] == instruction["case"] and "snapshot" in entry]
                snapshot = case["snapshot"]["identity"]
            fault_code = None
            expected_attempt = None
            if op == "awaitOwnerFault":
                fault_code = instruction.get("fault")
                require(isinstance(fault_code, str) and fault_code in LOCAL_OWNER_FAULTS,
                        "expected a supported native owner fault")
                if fault_code == "LocalSnapshotUnreadable":
                    require(disturbance and disturbance["pid"] == desktop_pid and disturbance["snapshot"] == snapshot
                            and disturbance["generationStartedMs"] >= started,
                            "the snapshot failure requires the current positioned disturbance")
                    expected_attempt = disturbance["attemptId"]
                else:
                    require(case["id"] in verified_models, "the memory refusal requires a verified model")
            attempt = poll(
                lambda: settled_owner_reply(profile, started, snapshot, desktop_pid, prompt, fault_code, expected_attempt,
                                            approval=approval, mixed_proof=mixed_proof),
                instruction.get("seconds", 1800), "the marked owner turn did not settle as expected",
            )
            require(app_window() == desktop_pid, "the verified desktop exited while waiting for its owner reply")
            if fault_code is None:
                owner_replies[name] = attempt
                owner_reply_starts[name] = started
                owner_reply_prompt_tags[name] = instruction["promptTag"]
                if approval is not None:
                    reviewed_loopback["remoteAttempt"] = attempt
            else:
                owner_faults[name] = attempt
        elif op == "awaitWorkCompletion":
            require(mode == "campaign" and desktop_pid and app_window() == desktop_pid,
                    "Work capacity requires the verified installed desktop")
            name, project, title = (instruction[key] for key in ("name", "project", "title"))
            require(all(isinstance(value, str) and 1 <= len(value) <= 128 for value in (name, project, title))
                    and name not in completed_work, "use a unique name and the exact synthetic Work detail")
            specification = read(plan)
            case_id = instruction["case"]
            require(case_id in verified_models, "Work capacity requires an already verified installed model")
            [case] = [row for row in specification["cases"] if row["id"] == case_id and row["scope"] == "full"]
            started = marks[instruction["startedMark"]]
            require(started >= process_ids[-1]["startedMs"], "mark Work Start in the current installed boot")
            seconds = instruction.get("seconds", 900)
            require(type(seconds) is int and 1 <= seconds <= 21600, "expected a bounded Work capacity interval")
            read_attempt = runpy.run_path(str(tools))["read_attempt"]
            arguments = (profile, project, title, case["snapshot"]["identity"], desktop_pid, started,
                         specification["minimumRenderedPlusReservedTokens"], read_attempt)
            completed_work[name] = poll(lambda: completed_work_attempt(*arguments), seconds,
                                        "the exact rooted native Work execution did not complete")
            require(app_window() == desktop_pid, "the verified desktop exited while waiting for Work capacity")
        elif op == "stopWork":
            require(mode == "campaign" and desktop_pid and app_window() == desktop_pid,
                    "Work Stop requires the verified installed desktop")
            name, project, title = (instruction[key] for key in ("name", "project", "title"))
            require(all(isinstance(value, str) and 1 <= len(value) <= 128 for value in (name, project, title))
                    and name not in stopped_work, "use a unique name and the exact synthetic Work detail")
            case_id = instruction["case"]
            require(case_id in verified_models, "Work Stop requires an already verified installed model")
            [case] = [row for row in read(plan)["cases"] if row["id"] == case_id]
            started = marks[instruction["startedMark"]]
            require(started >= process_ids[-1]["startedMs"], "mark Work Start in the current installed boot")
            dispatch_seconds = instruction.get("seconds", 180)
            release_seconds = instruction.get("releaseSeconds", 180)
            require(all(type(seconds) is int and 1 <= seconds <= 21600 for seconds in (dispatch_seconds, release_seconds)),
                    "expected bounded Work Stop positioning and release intervals")
            receipt_path = output(instruction["file"])
            invocation = output(f"{receipt_path.name}.invocation")
            require(not any(path.exists() or path.is_symlink() for path in (receipt_path, invocation)),
                    "Work Stop needs fresh receipt paths")
            arguments = (profile, project, title, case["snapshot"]["identity"], desktop_pid, started)
            selected = poll(lambda: work_stop_state(*arguments), dispatch_seconds,
                            "the exact rooted native Work request did not dispatch")
            ready = input_dir / f"{number}.work-stop-ready"
            commit = input_dir / f"{number}.work-stop-confirmed"
            request = input_dir / f"{number}.json"
            write(request, {"action": "positionWorkStop", "workTitle": title, "timeoutSeconds": 5,
                            "readyFile": str(ready), "commitFile": str(commit)})
            process = subprocess.Popen([*powershell, "-STA", "-File", str(HERE / "windows-uia.ps1"),
                                        "-ProcessId", str(desktop_pid), "-Desktop", str(args.desktop),
                                        "-Instruction", str(request)], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                       encoding="utf-8-sig")
            try:
                pressed = commit_positioned_work_stop(process, ready, commit,
                                                      lambda: work_stop_state(*arguments) == selected, desktop_pid, invocation)
            finally:
                for path in (request, ready, commit):
                    path.unlink(missing_ok=True)
            stopped_work[name] = poll(lambda: work_stop_state(*arguments, attempt=selected, pressed=pressed),
                                      release_seconds,
                                      "the exact stopped Work request did not cancel and become quiescent")
            write(receipt_path, stopped_work[name])
        elif op == "capture":
            require(desktop_pid is None and not app_window(), "capture requires the stopped profile")
            attempts = instruction["attempts"]
            roles = {}
            if isinstance(attempts, dict):
                observed = inventory(profile, marks)
                for role, bounds in attempts.items():
                    if isinstance(bounds, dict):
                        if set(bounds) == {"stoppedWork"}:
                            attempt = stopped_work[bounds["stoppedWork"]]["attemptId"]
                        elif set(bounds) == {"completedWork"}:
                            attempt = completed_work[bounds["completedWork"]]
                        elif set(bounds) == {"ownerFault"}:
                            attempt = owner_faults[bounds["ownerFault"]]
                        else:
                            require(set(bounds) == {"ownerReply"} or
                                    (set(bounds) == {"ownerReply", "serialTool"} and bounds["serialTool"] is True),
                                    "expected an observed owner turn, its serial tool, or positioned Work Stop")
                            owner = bounds["ownerReply"]
                            attempt = owner_replies[owner]
                            if bounds.get("serialTool"):
                                attempt = serial_tool_attempt(profile, attempt, owner_reply_starts[owner])
                        require(any(row["attempt_id"] == attempt for row in observed["attempts"]),
                                "the marked attempt is missing from the stopped profile")
                        roles[role] = attempt
                        continue
                    start, end = (marks[key] for key in bounds)
                    found = [a["attempt_id"] for a in observed["attempts"] if start <= a["created_at"] < end]
                    require(len(found) == 1, f"phase {role} did not observe exactly one attempt")
                    roles[role] = found[0]
                attempts = list(dict.fromkeys(roles.values()))
            else:
                roles = {attempt: attempt for attempt in attempts}
            inputs = [item for attempt in attempts for item in ("--attempt", attempt)]
            if instruction.get("approval") == "unique-approved-loopback":
                require(reviewed_loopback and reviewed_loopback.get("remoteAttempt")
                        and roles.get("local") == reviewed_loopback["localAttempt"]
                        and roles.get("remote") == reviewed_loopback.get("remoteAttempt"),
                        "capture the exact local and remote replies witnessed for this synthetic approval")
                inputs.extend(["--approval-id", reviewed_loopback["approvalId"]])
            elif instruction.get("approval"):
                inputs.extend(["--approval-id", instruction["approval"]])
            local_tool("capture", *bound_plan(), "--profile", profile, "--desktop", args.desktop,
                       *inputs, "--output", output(instruction["file"]))
            write(output(instruction["file"] + ".roles"), roles)
        elif op == "previewWitness":
            require(mode == "campaign" and desktop_pid is None and not app_window(),
                    "derive a preview witness after the verified desktop closes")
            name = instruction["observer"]
            require(name not in observers, "finish the exact UI observation before deriving its witness")
            trace = output(f"{name}.uia.jsonl")
            require(trace.is_file() and trace.resolve() == trace and trace.stat().st_size <= 12 * 1024**2,
                    "expected one bounded native UI observation journal")
            capture = output(instruction["profile"])
            captured = read(capture)
            plan_sha, desktop_sha = sha256(plan), receipt["desktop"]["sha256"]
            require((captured["kind"], captured["planSha256"], captured["desktopSha256"]) ==
                    ("DW-472InstalledProfile", plan_sha, desktop_sha), "preview capture belongs to a different run")
            roles = read(output(capture.name + ".roles"))
            [case] = [row for row in read(plan)["cases"] if row["id"] == instruction["case"] and "snapshot" in row]
            attempt = captured["attempts"][roles[instruction["attemptRole"]]]
            require(owner_replies.get(instruction["ownerReply"]) == attempt["attempt_id"],
                    "preview attempt must match the tagged native owner reply")
            require_exclusive_preview(profile, attempt)
            with trace.open(encoding="utf-8-sig") as stream:
                witnesses = native_preview_witnesses((json.loads(line) for line in stream), attempt, case, plan_sha, desktop_sha)
            destinations = {"stream": output(instruction["file"])}
            if "reasoning" in witnesses:
                destinations["reasoning"] = output(instruction["reasoningFile"])
            require(len(set(destinations.values())) == len(destinations) and not any(path.exists() for path in destinations.values()),
                    "preview witnesses need distinct fresh output paths")
            for role, witness in witnesses.items():
                write(destinations[role], witness)
        elif op == "collectWitness":
            name = instruction["file"]
            root = Path(os.environ["DEVWORKS_CUDA_PROOF_WITNESS_DIR"]).resolve(strict=True)
            require(root.is_relative_to(Path(os.environ["DEV_HOST_ROOT"]).resolve(strict=True)),
                    "native witness source must be provisioned on dev-host")
            destination = output(name)
            observed = root / source / name
            require(observed.is_file() and observed.resolve() == observed and observed.stat().st_size <= 4 * 1024**2,
                    "missing reviewed native witness")
            witness = read(observed)
            require(witness["kind"] == "DW-472Observation"
                    and witness["check"] not in {"snapshotUnreadable", "snapshotRepaired"}
                    and witness["planSha256"] == sha256(plan)
                    and witness["desktopSha256"] == receipt["desktop"]["sha256"],
                    "native witness did not bind this exact installed run")
            write(destination, witness)
        elif op == "startFixture":
            require(responder is None, "this procedure starts at most one protected loopback fixture")
            settings = config["loopback"]
            port = settings["port"]
            require(type(port) is int and 1024 <= port <= 65535, "choose one unprivileged loopback port")
            endpoint = f"http://127.0.0.1:{port}/v1"
            responder = subprocess.Popen([
                sys.executable, "-I", "-B", str(Path(__file__).resolve()), "fixture", "--checkout", str(args.checkout),
                "--inputs", settings["inputs"], "--manifest-sha256", settings["manifestSha256"], "--port", str(port),
                "--stop", str(output("fixture.stop")), "--trace", str(output("mixed-responder.jsonl")),
            ], cwd=args.checkout)
            destination_hash = hashlib.sha256(endpoint.encode("ascii")).hexdigest()
            start = poll(lambda: next((row for row in trace_rows(output("mixed-responder.jsonl"))
                                       if row.get("event") == "start" and row.get("endpointSha256") == destination_hash), None),
                         20, "protected loopback fixture did not start at the exact reviewed endpoint")
            fixture_started = start["unixNs"] // 1_000_000
        elif op == "stopFixture":
            require(responder is not None and responder.poll() is None, "fixture is not live")
            output("fixture.stop").touch(exist_ok=False)
            require(responder.wait(timeout=30) == 0, "loopback fixture did not close gracefully")
            require(trace_rows(output("mixed-responder.jsonl"))[-1]["event"] == "stop",
                    "loopback trace lacks its graceful stop record")
        else:
            raise ValueError(f"unsupported qualification step: {op}")

    def record_discovery_readiness():
        result = json.loads(run([*powershell, "-File", HERE / "windows-egress.ps1", "-Mode", "readiness",
                                 "-Desktop", args.desktop, "-Profile", profile, "-DesktopSha", receipt["desktop"]["sha256"]]))
        names = {"interactive", "baseFilteringEngine", "firewallService", "firewallProfiles",
                 "connectionAuditSuccessAndFailure", "securityLogReadable"}
        require(set(result) == names and all(type(item) is bool for item in result.values()),
                "Windows readiness returned unexpected data")
        write(output("wfp-readiness.json"), result)

    completed = False
    empty_profile = None
    index = 0
    try:
        with restart_scope:
            if mode == "discovery":
                record_discovery_readiness()
            for index, instruction in enumerate(steps, 1):
                action(instruction, index)
            require(desktop_pid is None and not picker_invocations, "join native pickers and close the installed desktop normally")
            for name in tuple(observers):
                failure = close_observer(name)
                require(failure is None, failure)
        if mode == "discovery":
            package = runpy.run_path(str(args.checkout / "tools/ci/installed-local-package.py"))
            package["validate_profile"](profile, read(plan)["migrations"])
            database = profile / "workspace.sqlite"
            with closing(sqlite3.connect(database.resolve().as_uri() + "?mode=ro&immutable=1", uri=True)) as con:
                counts = con.execute("SELECT (SELECT COUNT(*) FROM usage_attempts),"
                                     " (SELECT COUNT(*) FROM local_snapshots)").fetchone()
            require(counts == (0, 0), "discovery did not leave a fresh profile free of attempts and registrations")
            empty_profile = {"usageAttempts": counts[0], "localSnapshots": counts[1]}
        completed = True
    finally:
        for proc, request, _ in picker_invocations.values():
            if proc.poll() is None:
                proc.terminate()
                proc.wait(timeout=10)
            request.unlink()
        for name in tuple(observers):
            close_observer(name)
        if responder is not None and responder.poll() is None:
            (evidence / "fixture.stop").touch(exist_ok=True)
            responder.wait(timeout=30)
        write(evidence / "desktop-controller.json", {"source": source, "mode": mode, "processes": process_ids,
                                                     "markersMs": marks, "desktopSha256": receipt["desktop"]["sha256"],
                                                     "completed": completed, "lastStep": index, "emptyProfile": empty_profile,
                                                     "observerFailures": observer_failures,
                                                     "learnedCasesAllowed": mode == "campaign"})


def trace_rows(path):
    if not path.is_file():
        return []
    raw = path.read_text(encoding="utf-8")
    if not raw.endswith("\n"):
        raw = raw.rsplit("\n", 1)[0] if "\n" in raw else ""
    return [json.loads(line) for line in raw.splitlines()]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    execute = sub.add_parser("inside")
    execute.set_defaults(handler=inside)
    for name in ("desktop", "shortcut", "profile", "package-receipt", "evidence"):
        execute.add_argument("--" + name, type=Path, required=True)
    execute.add_argument("--config", type=Path)
    execute.add_argument("--custody", type=Path)
    execute.add_argument("--prepared-plan", type=Path)
    execute.add_argument("--mode", choices=("discovery", "campaign"), required=True)
    loopback = sub.add_parser("fixture")
    loopback.set_defaults(handler=fixture)
    for name in ("inputs", "stop", "trace"):
        loopback.add_argument("--" + name, type=Path, required=True)
    loopback.add_argument("--port", type=int, required=True)
    loopback.add_argument("--manifest-sha256", required=True)
    for action in (execute, loopback):
        action.add_argument("--checkout", type=Path, required=True)
    args = parser.parse_args()
    args.checkout = args.checkout.resolve(strict=True)
    try:
        args.handler(args)
    except (ValueError, OSError, KeyError, TypeError, sqlite3.Error, subprocess.SubprocessError) as exc:
        parser.exit(1, f"DW-472 Windows procedure: {exc}\n")


if __name__ == "__main__":
    main()
