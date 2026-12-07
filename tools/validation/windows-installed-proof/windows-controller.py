#!/usr/bin/env python3
"""Drive a disposable Windows installed qualification profile through ordinary UI Automation."""
import _thread
import argparse
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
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
MIGRATIONS = "crates/devworks-adapters/src/storage/sqlite/migrations"
LOOPBACK = re.compile(r"http://127\.0\.0\.1:[1-9]\d{0,4}/v1\Z")


def require(ok, message):
    if not ok:
        raise ValueError(message)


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


def fixture(args):
    def interrupt_on_marker():
        while not args.stop.exists():
            time.sleep(0.1)
        _thread.interrupt_main()
    threading.Thread(target=interrupt_on_marker, daemon=True).start()
    script = args.checkout / "tools/validation/stream_provider.py"
    sys.argv = [str(script), str(args.inputs), "--manifest-sha256", args.manifest_sha256, "--trace",
                str(args.trace), "--protected-routing-trace", "--port", str(args.port)]
    runpy.run_path(str(script), run_name="__main__")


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
    if mode == "campaign":
        require(all(gates(args.checkout).values()), "this package lacks the required owner controls")
        require(config["runtimeCommit"] == receipt["runtime"]["commit"], "campaign configuration runtime differs from the package")
        require(config["kind"] == "DW-592WindowsPhase" and config["schemaVersion"] == 1, "unexpected campaign procedure schema")
        require(config.get("syntheticCaseOnly") is True, "confirm that data and project are synthetic")
        require(Path(config["approvedContainmentEvidence"]).is_file(), "record the existing process-scoped containment first")
    steps = config["steps"]
    require(isinstance(steps, list) and 0 < len(steps) <= 1000, "expected a bounded, explicit desktop procedure")
    allowed_discovery = {"prepare", "launch", "close", "ui"}
    evidence = args.evidence.resolve()
    actions_dir = evidence / "uia"
    actions_dir.mkdir()
    input_dir = evidence / "private-ui-input"
    input_dir.mkdir()
    profile = args.profile.resolve()
    tools = args.checkout / "tools/validation/installed_local_proof.py"
    plan = Path(config["preparedPlan"]).resolve() if config.get("preparedPlan") else evidence / "prepared" / "plan.json"
    if config.get("preparedPlan"):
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
    marks = {}
    process_ids = []
    observers = {}
    picker_invocations = {}
    # Windows command paths are passed via environment rather than PowerShell expression interpolation.
    env = {**os.environ, "DW472_EXACT_EXE": str(args.desktop), "DW472_EXACT_LINK": str(args.shortcut)}
    host_expr = ("$p=Get-Process -Name devworks-desktop -ErrorAction SilentlyContinue | "
                 "Where-Object {$_.Path -ieq $env:DW472_EXACT_EXE -and "
                 "$_.SessionId -eq (Get-Process -Id $PID).SessionId -and $_.MainWindowTitle -eq 'DevWorks'}; "
                 "if(@($p).Count -eq 1){$p.Id}elseif(@($p).Count -gt 1){throw 'Ambiguous installed app window'}")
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

    def selector_text(instruction):
        value = instruction.get("value")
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

    def action(instruction, number):
        nonlocal desktop_pid, responder, endpoint
        op = instruction["op"]
        if mode == "discovery":
            require(op in allowed_discovery and (op != "ui" or instruction["action"] in {"wait", "inventory"}
                                              or instruction.get("selector", {}).get("name") in
                                              {"Settings", "Models settings", "Chat"}),
                    "discovery permits only read-only accessible observations")
        if op == "prepare":
            uuid = os.environ["DEVWORKS_PROOF_CUDA_GPU"]
            require(uuid == os.environ["CUDA_VISIBLE_DEVICES"],
                    "the exact CUDA lease does not own this process")
            require(not config.get("preparedPlan"), "a second isolated profile must reuse the sealed plan bytes")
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
                    ";if($p.Path -ine $env:DW472_EXACT_EXE){throw 'Unexpected desktop owner'};"
                    "if(!$p.CloseMainWindow() -or !$p.WaitForExit(60000) -or $p.ExitCode -ne 0)"
                    "{throw 'The normal close did not settle cleanly'}")
                subprocess.run([*powershell, "-Command", close], env=env, check=True)
                desktop_pid = None
            if op in {"launch", "restart"}:
                require(desktop_pid is None and not app_window(), "the exact installed desktop is already open")
                subprocess.run([*powershell, "-Command", "Start-Process -FilePath $env:DW472_EXACT_LINK"],
                               env=env, check=True)
                desktop_pid = poll(app_window, 90, "ordinary CUDA Start shortcut did not become interactive")
                process_ids.append({"pid": desktop_pid, "startedMs": epoch_ms()})
        elif op == "ui":
            require(desktop_pid is not None, "no previously verified DevWorks window")
            request = {key: val for key, val in instruction.items() if key not in {"op", "tag"}}
            require(request["action"] in {"invoke", "set", "check", "wait", "inventory"}, "unsupported UI action")
            if request["action"] == "set":
                request["value"] = selector_text(request)
                for key in ("preparedFile", "snapshotFolder"):
                    request.pop(key, None)
            if request["action"] == "invoke":
                name = request["selector"]["name"]
                require(name not in {"Download", "Repair by download"}, "controller admits only prepositioned snapshot imports")
                if name == "Approve exact proposal":
                    require(mode == "campaign" and config.get("approveSyntheticLoopback") is True
                            and endpoint and LOOPBACK.fullmatch(endpoint)
                            and instruction.get("ownerApproval") is True, "owner approval is scoped to the exact test loopback")
                    trace = evidence / "mixed-responder.jsonl"
                    require(not any(event.get("event") == "chat_request_received" for event in trace_rows(trace)),
                            "the candidate sent a completion POST before approval")
                    # A separate exact proposal/endpoint witness is required in the current visible window.
                    witness = instruction.get("destinationSelector")
                    require(witness and endpoint in witness.get("name", ""), "supply the exact visible destination witness")
                    action({"op": "ui", "action": "wait", "selector": witness}, f"{number}-destination")
            instruction_path = input_dir / f"{number}.json"
            write(instruction_path, request)
            command = [*powershell, "-STA", "-File", str(HERE / "windows-uia.ps1"), "-ProcessId", str(desktop_pid),
                       "-Desktop", str(args.desktop), "-Instruction", str(instruction_path)]
            if instruction.get("pickerInvoke"):
                key = instruction["pickerInvoke"]
                require(key not in picker_invocations and request["action"] == "invoke"
                        and request["selector"]["name"] in {"Import folder", "Repair by import", "Attach images or files"},
                        "background invoke is restricted to the known native pickers")
                proc = subprocess.Popen(command, stdout=subprocess.PIPE, encoding="utf-8-sig")
                picker_invocations[key] = (proc, instruction_path, actions_dir / f"{number}.json")
            else:
                try:
                    result = run(command)
                    write(actions_dir / f"{number}.json", json.loads(result))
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
            observers[name] = (proc, stop)
        elif op == "endObserve":
            proc, stop = observers[instruction["name"]]
            stop.touch(exist_ok=False)
            require(proc.wait(timeout=20) == 0, "UI observer did not capture its bounded trace")
        elif op == "verify":
            [case] = [item for item in read(plan)["cases"] if item["id"] == instruction["case"] and "snapshot" in item]
            local_tool("verify-snapshot", *bound_plan(), "--case", case["id"], "--snapshot",
                       profile / "model-snapshots" / case["snapshot"]["identity"], "--output", output(instruction["file"]))
        elif op == "inventory":
            require(desktop_pid is None and not app_window(), "inventory requires the stopped profile")
            write(output(instruction["file"]), inventory(profile, marks))
        elif op == "capture":
            require(desktop_pid is None and not app_window(), "capture requires the stopped profile")
            attempts = instruction["attempts"]
            roles = {}
            if isinstance(attempts, dict):
                observed = inventory(profile, marks)
                for role, bounds in attempts.items():
                    start, end = (marks[key] for key in bounds)
                    found = [a["attempt_id"] for a in observed["attempts"] if start <= a["created_at"] < end]
                    require(len(found) == 1, f"phase {role} did not observe exactly one attempt")
                    roles[role] = found[0]
                attempts = list(dict.fromkeys(roles.values()))
            else:
                roles = {attempt: attempt for attempt in attempts}
            inputs = [item for attempt in attempts for item in ("--attempt", attempt)]
            if instruction.get("approval") == "unique-approved-loopback":
                [approval] = [a["id"] for a in inventory(profile, marks)["approvals"] if a["state"] == "Approved"]
                inputs.extend(["--approval-id", approval])
            elif instruction.get("approval"):
                inputs.extend(["--approval-id", instruction["approval"]])
            local_tool("capture", *bound_plan(), "--profile", profile, "--desktop", args.desktop,
                       *inputs, "--output", output(instruction["file"]))
            write(output(instruction["file"] + ".roles"), roles)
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
            require(witness["kind"] in {"DW-472Observation", "DW-472Offline"}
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
                sys.executable, "-B", str(Path(__file__).resolve()), "fixture", "--checkout", str(args.checkout),
                "--inputs", settings["inputs"], "--manifest-sha256", settings["manifestSha256"], "--port", str(port),
                "--stop", str(output("fixture.stop")), "--trace", str(output("mixed-responder.jsonl")),
            ], cwd=args.checkout)
            destination_hash = hashlib.sha256(endpoint.encode("ascii")).hexdigest()
            poll(lambda: any(row.get("event") == "start" and row.get("endpointSha256") == destination_hash
                             for row in trace_rows(output("mixed-responder.jsonl"))),
                 20, "protected loopback fixture did not start at the exact reviewed endpoint")
        elif op == "stopFixture":
            require(responder is not None and responder.poll() is None, "fixture is not live")
            output("fixture.stop").touch(exist_ok=False)
            require(responder.wait(timeout=30) == 0, "loopback fixture did not close gracefully")
            require(trace_rows(output("mixed-responder.jsonl"))[-1]["event"] == "stop",
                    "loopback trace lacks its graceful stop record")
        else:
            raise ValueError(f"unsupported qualification step: {op}")

    completed = False
    empty_profile = None
    index = 0
    try:
        for index, instruction in enumerate(steps, 1):
            action(instruction, index)
        require(desktop_pid is None and not picker_invocations, "join native pickers and close the installed desktop normally")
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
        for proc, stop in observers.values():
            if proc.poll() is None:
                stop.touch(exist_ok=True)
                proc.wait(timeout=20)
        if responder is not None and responder.poll() is None:
            (evidence / "fixture.stop").touch(exist_ok=True)
            responder.wait(timeout=30)
        write(evidence / "desktop-controller.json", {"source": source, "mode": mode, "processes": process_ids,
                                                     "markersMs": marks, "desktopSha256": receipt["desktop"]["sha256"],
                                                     "completed": completed, "lastStep": index, "emptyProfile": empty_profile,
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
