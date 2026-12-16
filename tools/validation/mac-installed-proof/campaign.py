#!/usr/bin/env python3
"""Operate a synthetic DW-472 Mac campaign through one exact installed desktop."""
import argparse
from contextlib import closing
import fcntl
import hashlib
import importlib.util
import ipaddress
import json
import os
import re
from pathlib import Path
import shutil
import socket
import sqlite3
import stat
import subprocess
import sys
import tempfile
import threading
import time

HERE = Path(__file__).resolve().parent
AX = HERE / "ax"
AX_BUNDLE = None
AX_LAUNCH_LOCK = threading.Lock()
AX_LAUNCH_UNCERTAIN = False
NET_OBSERVER = HERE / "net_observer"
SANDBOX = "/usr/bin/sandbox-exec"
LEASE_ENV = "SCENEWORKS_METAL_EXECUTION_LOCK_FD"
LEASE = Path("/Users/Shared/SceneWorks/gpu-locks/apple-metal.lock")  # dev-host: allow-path shared inference Metal lease namespace
POLICIES = {"offline": HERE / "egress.sb", "mixed": HERE / "loopback.sb"}
PROFILES = {"offline": "offline-profile", "acquire": "offline-profile",
            "mixed": "mixed-profile", "acquire-mixed": "mixed-profile"}
SNAPSHOT_SETTINGS_ROWS = {"Qwen4-35B-A3B Q4": "qwen4-q4", "Qwen3.8-27B BF16": "qwen38-bf16",
                          "Qwen4-35B-A3B Q8": "qwen4-q8", "Qwen4-35B-A3B BF16": "qwen4-bf16"}
HOME_COMPOSER = "Message the workspace coordinator"
SYNTHETIC_SOCKET_PROBE = """import errno,socket,sys
try:
    with socket.create_connection((sys.argv[1], int(sys.argv[2])), 2): pass
except OSError as fault:
    sys.exit(11 if fault.errno in (errno.EPERM, errno.EACCES) else 22)
"""


def need(condition, message):
    if not condition:
        raise ValueError(message)


def run(*argv, **kwargs):
    return subprocess.run(argv, check=True, text=True, encoding="utf-8", **kwargs)


def output(*argv, **kwargs):
    return run(*argv, capture_output=True, **kwargs).stdout.strip()


def now():
    return time.time_ns() // 1_000_000


def read(path):
    return json.loads(path.read_text(encoding="utf-8"))


def write(path, item):
    with path.open("x", encoding="utf-8") as handle:
        json.dump(item, handle, indent=2, sort_keys=True)
        handle.write("\n")


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1024 * 1024), b""):
            h.update(block)
    return h.hexdigest()


def root_path():
    root = Path(os.environ["DEV_HOST_ROOT"]).resolve(strict=True)
    need((root / ".dev-host-root").is_file(), "DEV_HOST_ROOT marker is absent")
    return root


def active_host():
    return output("/usr/sbin/scutil", "--get", "LocalHostName")


def owned(path):
    root = root_path()
    hostname = active_host()
    resolved = path.resolve()
    need(path.absolute() == resolved and any(resolved.is_relative_to(parent) and resolved != parent for parent in
         (root / "hosts" / hostname / "t", root / "hosts" / hostname / "campaigns" / "devworks")),
         "campaign writes require a dedicated physical path under this host's DEV_HOST_ROOT scratch or campaign directory")
    return resolved


def verifier(repo):
    path = repo.resolve(strict=True) / "tools/validation/installed_local_proof.py"
    spec = importlib.util.spec_from_file_location("campaign_proof", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def check_lease():
    fd = int(os.environ.get(LEASE_ENV, "-1"))
    need(fd >= 3 and not any(path.is_symlink() for path in (LEASE, *LEASE.parents)),
         "run the session through the exact pinned inference Metal launcher")
    opened = os.fstat(fd)
    named = LEASE.stat()
    need(stat.S_ISREG(opened.st_mode) and opened.st_nlink == 1 and (opened.st_dev, opened.st_ino) == (named.st_dev, named.st_ino),
         "the inherited Metal descriptor does not identify the shared lease")
    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    return {"protocol": "sceneworks-host-metal-flock-v1", "device": opened.st_dev, "inode": opened.st_ino}


def local_listener_address():
    routing = output("/sbin/route", "-n", "get", "default")
    interface = next(line.split(":", 1)[1].strip() for line in routing.splitlines() if "interface:" in line)
    address = output("/usr/sbin/ipconfig", "getifaddr", interface)
    parsed = ipaddress.ip_address(address)
    need(parsed.version == 4 and not parsed.is_loopback and not parsed.is_multicast and not parsed.is_unspecified,
         "no non-loopback IPv4 interface for the synthetic local listener")
    return address


def policy_text(mode, port=None):
    text = POLICIES[mode].read_text(encoding="utf-8")
    if mode == "mixed":
        need(type(port) is int and 1 <= port <= 65535, "mixed mode requires its exact synthetic fixture port")
        text = text.replace("@PORT@", str(port))
    return text


def verify_policy(mode):
    address = local_listener_address()
    outcomes = {}
    with socket.socket() as lo, socket.socket() as nonlo:
        lo.bind(("127.0.0.1", 0))
        nonlo.bind((address, 0))
        lo.listen(3)
        nonlo.listen(3)
        policy = policy_text(mode, lo.getsockname()[1])
        for kind, listener in (("loopback", lo), ("nonLoopback", nonlo)):
            host, port = listener.getsockname()
            probe = [sys.executable, "-I", "-c", SYNTHETIC_SOCKET_PROBE, host, str(port)]
            baseline = subprocess.run(probe, capture_output=True, timeout=5)
            tested = subprocess.run([SANDBOX, "-p", policy, "/bin/sh", "-c", '\"$@\"', "scope", *probe],
                                    capture_output=True, timeout=5)
            expected = 0 if kind == "loopback" and mode == "mixed" else 11
            need(baseline.returncode == 0 and tested.returncode == expected,
                 f"{mode} {kind} synthetic socket control did not match the required kernel decision")
            outcomes[kind] = {"unrestrictedAllowed": True, "inheritingChildAllowed": expected == 0}
    return {"policyTemplateSha256": digest(POLICIES[mode]), "controls": outcomes, "checkedAtMs": now()}


def kernel_peers(pid, executable):
    processes = json.loads(output(NET_OBSERVER, str(pid), executable, timeout=2))["processes"]
    need(bool(processes) and processes[0]["pid"] == pid, "network observation lost the exact process")
    return processes


def network_positive_control():
    # Make a connection only to our own loopback test listener. Keep the socket live until
    # libproc has positively identified its peer, so zero counts later cannot come from a broken observer.
    child = "import socket,sys; s=socket.create_connection(('127.0.0.1',int(sys.argv[1])),3); sys.stdin.read(1)"
    python = Path(sys.executable).resolve(strict=True)
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.settimeout(5)
        listener.listen(1)
        with subprocess.Popen([python, "-I", "-c", child, str(listener.getsockname()[1])], stdin=subprocess.PIPE) as process:
            try:
                connection, _ = listener.accept()
                with connection:
                    root = kernel_peers(process.pid, python)[0]
                    need(root["loopbackPeerSockets"] == 1 and root["nonLoopbackPeerSockets"] == 0,
                         "kernel observer did not measure the injected loopback control")
            finally:
                process.stdin.close()
    return True


class OfflineObserver:
    def __init__(self, pid, desktop):
        self.pid = pid
        self.desktop = desktop
        self.stopping = threading.Event()
        self.root = None
        self.process_ids = set()
        self.samples = 0
        self.started = self.ended = None
        self.max_gap = self.non_loopback = self.failed = 0
        self.sample()
        self.worker = threading.Thread(target=self.poll)
        self.worker.start()

    def sample(self):
        people = kernel_peers(self.pid, self.desktop)
        current = now()
        identity = (people[0]["birthSeconds"], people[0]["birthUseconds"])
        if self.root is None:
            self.root = identity
            self.started = current
        need(identity == self.root, "installed process changed identity during the offline observation")
        if self.ended is not None:
            need(current >= self.ended, "host wall clock moved backward during the offline observation")
            self.max_gap = max(self.max_gap, current - self.ended)
        self.ended = current
        self.samples += 1
        self.process_ids.update(row["pid"] for row in people)
        self.non_loopback += sum(row["nonLoopbackPeerSockets"] for row in people)

    def poll(self):
        while not self.stopping.wait(0.4):
            try:
                self.sample()
            except (OSError, ValueError, subprocess.SubprocessError):
                self.failed += 1

    def finish(self):
        self.stopping.set()
        self.worker.join()
        self.sample()
        return {"rootPid": self.pid, "rootBirth": list(self.root), "processIds": sorted(self.process_ids),
                "startedMs": self.started, "endedMs": self.ended, "maxGapMs": self.max_gap, "samples": self.samples,
                "nonLoopbackPeerSamples": self.non_loopback, "failedSamples": self.failed}


def doctor(args):
    p = verifier(args.repo)
    root = root_path()
    facts = json.loads(ax_output("trust"))
    spec = p.case_plan("mlx")
    volume = owned(args.volume) if args.volume else root
    free = shutil.disk_usage(volume).free
    expected = [case for case in spec["cases"] if "snapshot" in case]
    sizes = {case["id"]: case["snapshot"]["total_bytes"] for case in expected}
    simultaneous = sizes["qwen4-q4"] + sizes["qwen38-bf16"]
    facts.update({"architecture": output("/usr/bin/uname", "-m"), "os": output("/usr/bin/sw_vers", "-productVersion"),
                  "hardwareModel": output("/usr/sbin/sysctl", "-n", "hw.model"),
                  "unifiedMemoryBytes": int(output("/usr/sbin/sysctl", "-n", "hw.memsize")),
                  "approvedRootFreeBytes": free, "snapshotBytes": sizes,
                  "cleanFullPairDirectAcquisitionMinimumBytes": simultaneous + p.PACKAGE_RESERVE,
                  "allFourOfflineInstallBytes": sum(sizes.values()),
                  "minimumWithAdditionalMixedQ4CopyBytes": sum(sizes.values()) + sizes["qwen4-q4"] + p.PACKAGE_RESERVE,
                  "directAcquisitionIndividualReady": {k: free >= v + p.PACKAGE_RESERVE for k, v in sizes.items()},
                  "sameVolumeImportIndividualReady": {k: free >= 2 * v + p.PACKAGE_RESERVE for k, v in sizes.items()}})
    if args.policy_probe:
        facts["sandboxProbes"] = {mode: verify_policy(mode) for mode in POLICIES}
        facts["kernelLoopbackPositiveControl"] = network_positive_control()
    print(json.dumps(facts, sort_keys=True, indent=2))


def stage(args):
    work = owned(args.work)
    p = verifier(args.repo)
    package = p.checked_package(args.package)
    need(package["platform"] == "mlx", "expected the exact Apple Silicon package")
    work.mkdir(mode=0o700)
    destination = work / "installed"
    destination.mkdir()
    archive = p.verify_file(args.package.parent, package["package"])
    run("/usr/bin/ditto", "-x", "-k", archive, destination)
    bundle = destination / "DevWorks.app"
    run("/usr/bin/codesign", "--verify", "--deep", "--strict", bundle)
    executable = bundle / "Contents/MacOS/devworks-desktop"
    need(executable.resolve(strict=True) == executable and digest(executable) == package["desktop"]["sha256"],
         "installed executable differs from verified package")
    for profile in ("offline-profile", "mixed-profile", "evidence", "private"):
        (work / profile).mkdir(mode=0o700)
    command = p.ROOT / "tools/validation/installed_local_proof.py"
    run(sys.executable, "-I", command, "prepare", "--package-receipt", args.package,
        "--output", work / "plan", "--profile-volume", work, "--weights-volume", work, "--staging-volume", work)
    write(work / "campaign.json", {"source": package["source"], "packageReceipt": str(args.package.resolve()),
                                   "planSha256": digest(work / "plan/plan.json"), "desktopSha256": digest(executable)})


def app_paths(work):
    prepared = read(work / "campaign.json")
    bundle = work / "installed/DevWorks.app"
    desktop = bundle / "Contents/MacOS/devworks-desktop"
    need(desktop.resolve(strict=True) == desktop and digest(desktop) == prepared["desktopSha256"]
         and digest(work / "plan/plan.json") == prepared["planSha256"], "staged package or plan changed")
    run("/usr/bin/codesign", "--verify", "--deep", "--strict", bundle)
    return prepared, desktop


class AXOutcomeUnknown(ValueError):
    pass


def ax_output(*arguments, timeout=12):
    global AX_LAUNCH_UNCERTAIN
    if AX_BUNDLE is None:
        return output(AX, *arguments, timeout=timeout)
    with tempfile.TemporaryDirectory(prefix="ax-launch-", dir=owned(HERE)) as temporary:
        directory = Path(temporary)
        reply = directory / "stdout"
        diagnostic = directory / "stderr"
        reply.touch()
        diagnostic.touch()
        with AX_LAUNCH_LOCK:
            if AX_LAUNCH_UNCERTAIN:
                raise AXOutcomeUnknown("a prior AX app action has an unknown outcome")
            try:
                run("/usr/bin/open", "-n", "-g", "-W", "-a", AX_BUNDLE, "--stdout", reply,
                    "--stderr", diagnostic, "--args", *arguments, capture_output=True, timeout=timeout)
            except subprocess.TimeoutExpired as error:
                AX_LAUNCH_UNCERTAIN = True
                raise AXOutcomeUnknown("AX app did not exit before the timeout; action outcome is unknown") from error
            except subprocess.CalledProcessError as error:
                message = error.stderr.strip()
                # A short-lived helper can exit before open attaches its wait event.
                # In that case the helper's private response still determines the result.
                if message != "Unable to block on applications (initial call to kevent() failed: No such process)":
                    raise ValueError(message or "could not launch the provisioned AX app") from error
        failure = diagnostic.read_text(encoding="utf-8").strip()
        result = reply.read_text(encoding="utf-8").strip()
        need(not failure, failure)
        need(result, "AX app exited without a response")
        return result


def ax(pid, *arguments, timeout=30):
    try:
        return json.loads(ax_output(arguments[0], str(pid), *arguments[1:], timeout=timeout))
    except subprocess.CalledProcessError as error:
        raise ValueError(error.stderr.strip() or "AX invocation failed") from error


def evidence_file(directory, name, extension):
    need(name and name.replace("-", "").replace("_", "").isalnum() and ".." not in name and name.isascii(),
         "use an ASCII synthetic name")
    return directory / (name + extension)


def ui_step(work, pid, row):
    operation = row["op"]
    if operation in ("watch", "press", "ensure"):
        arguments = [operation, row.get("role", "*"), row["label"]]
        if operation == "ensure":
            arguments.append(str(int(row["on"])))
        if operation == "press" and row.get("row"):
            arguments.append(row["row"])
        return ax(pid, *arguments)
    if operation == "tree":
        tree = ax(pid, "tree", "private")
        write(evidence_file(work / "private", row["name"], ".json"), tree)
        return {"elements": len(tree)}
    if operation == "input":
        return ax(pid, "input", row.get("role", "*"), row["label"], str(input_file(work, row["file"])), timeout=90)
    raise ValueError("unknown UI step; use the frozen operation names")


def acquisition_space(work, profile, row):
    case = SNAPSHOT_SETTINGS_ROWS.get(row.get("row"))
    need(case is not None, "downloads require an exact official snapshot Settings row")
    snapshot = next(candidate["snapshot"] for candidate in read(work / "plan/plan.json")["cases"]
                    if candidate["id"] == case)
    available = shutil.disk_usage(profile).free
    # SnapshotManager writes into a same-volume staging directory and then atomically publishes it.
    required = snapshot["total_bytes"] + 16 * 1024 * 1024
    need(available >= required, f"official snapshot {case} needs {required} available bytes; found {available}")
    return {"case": case, "availableBytes": available, "requiredBytes": required}


def input_file(work, value):
    path = work / value
    need(path.is_file() and path.resolve() == path and (path.is_relative_to(work / "private") or path.is_relative_to(work / "plan")),
         "input file must be generated or copied into this campaign's private synthetic inputs")
    return path


def select_attempts(profile, cutoff):
    path = profile / "workspace.sqlite"
    if not path.is_file():
        return []
    try:
        with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=0.2)) as cx:
            cx.row_factory = sqlite3.Row
            rows = cx.execute("""
                SELECT attempt_id, session_id, request_id, purpose, endpoint_profile, catalog_model_id, execution_root_id,
                    created_at, state, json_extract(summary_json,'$.outcome') AS outcome,
                    json_extract(summary_json,'$.finished_at_ms') AS finishedMs
                FROM usage_attempts LEFT JOIN usage_attempt_balances USING(attempt_id)
                WHERE created_at >= ? ORDER BY created_at, attempt_id
            """, (cutoff,))
            return [dict(row) for row in rows]
    except sqlite3.OperationalError as fault:
        if "locked" not in str(fault) and "no such table" not in str(fault):
            raise
        return []


def selected(row, attempt):
    return all(row.get(key) is None or row[key] == attempt[field] for key, field in
               (("purpose", "purpose"), ("snapshot", "catalog_model_id"), ("profile", "endpoint_profile"),
                ("session", "session_id"), ("workRoot", "execution_root_id"), ("outcome", "outcome")))


def finished_attempts(profile, row, cutoff):
    owner_prompt = row.get("ownerPrompt")
    if row.get("ownerReply"):
        need(isinstance(owner_prompt, str) and owner_prompt.strip(),
             "observe the accepted synthetic Home prompt before its owner reply")
    candidates = [attempt for attempt in select_attempts(profile, cutoff)
                  if selected(row, attempt) and attempt["finishedMs"] is not None]
    if not candidates or not row.get("ownerReply"):
        return candidates
    path = profile / "workspace.sqlite"
    try:
        with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=0.2)) as database:
            database.execute("BEGIN")
            intents = database.execute("""
                SELECT o.id
                FROM operations o
                JOIN transcript_chunks t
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
            """, (cutoff, owner_prompt)).fetchall()
            need(len(intents) <= 1, "multiple owner operations match the marked synthetic Home prompt")
            if not intents:
                return []
            published = set(database.execute("""
                SELECT json_extract(o.payload_json, '$.sessionId'),
                       CASE
                           WHEN json_extract(entry.value, '$.replySettlement.kind') = 'WorkspaceReplyCompleted'
                               THEN json_extract(entry.value, '$.replySettlement.attemptId')
                           WHEN json_extract(entry.value, '$.reconciliation.evidence.kind') = 'WorkspaceReplyCompleted'
                               THEN json_extract(entry.value, '$.reconciliation.evidence.attemptId')
                       END
                FROM operations o
                JOIN operation_attempts a ON a.operation_id = o.id
                JOIN json_each(a.observations_json) AS entry
                WHERE o.id = ? AND o.state = 'ObservedComplete'
                  AND a.state = 'ObservedComplete'
                  AND entry.type = 'object'
            """, (intents[0][0],)))
    except sqlite3.OperationalError as fault:
        if "locked" in str(fault):
            return []
        raise
    return [attempt for attempt in candidates if (attempt["session_id"], attempt["attempt_id"]) in published]


def await_attempt(profile, row, cutoff):
    deadline = time.monotonic() + row.get("seconds", 900)
    while time.monotonic() < deadline:
        candidates = finished_attempts(profile, row, cutoff)
        if candidates:
            need(len(candidates) == 1, "multiple durable attempts match; supply the exact session and expected kind")
            return candidates[0]
        time.sleep(0.25)
    raise ValueError("the exact durable attempt did not settle within the allowed observation interval")


def watch_preview(pid, process, profile, row, cutoff):
    deadline = time.monotonic() + row.get("seconds", 900)
    anchors = {name: hashlib.sha256(label.encode()).hexdigest() for name, label in
               (("reasoning", "Reasoning"), ("stream", "Streaming response"))}
    signatures = {name: [] for name in anchors}
    candidate = None
    while process.poll() is None and time.monotonic() < deadline:
        sample_started = now()
        try:
            result = ax(pid, "tree", timeout=15)
        except AXOutcomeUnknown:
            raise
        except (ValueError, subprocess.TimeoutExpired):
            result = []
        for name, anchor in anchors.items():
            for index, entry in enumerate(result):
                if anchor not in entry["labelSha256s"]:
                    continue
                # The verified candidate must expose the live preview under this exact anchor.
                # Use hashes so the raw transcript never leaves private operator storage.
                siblings = [item for item in result[index + 1:index + 7] if item["path"][:1] == entry["path"][:1]]
                signature = hashlib.sha256(json.dumps(siblings, sort_keys=True).encode()).hexdigest()
                samples = signatures[name]
                samples.append({"startedMs": sample_started, "atMs": now(), "sha256": signature})
                break
        candidates = finished_attempts(profile, row, cutoff)
        if len(candidates) == 1:
            candidate = candidates[0]
            break
        need(not candidates, "multiple preview attempt matches")
        time.sleep(0.12)
    need(candidate is not None, "preview did not identify one settled attempt")
    preview = {name: [] for name in anchors}
    for name, samples in signatures.items():
        for sample in samples:
            if not candidate["created_at"] <= sample["startedMs"] <= sample["atMs"] <= candidate["finishedMs"]:
                continue
            seen = preview[name]
            if not seen or seen[-1]["sha256"] != sample["sha256"]:
                seen.append({"atMs": sample["atMs"], "sha256": sample["sha256"]})
    return {"candidate": candidate, "anchorSha256s": anchors, "previewSamples": preview}


def stop_work(pid, profile, row, cutoff):
    need(row.get("workRoot") and row.get("snapshot"), "positioned Work Stop requires exact root and local snapshot")
    deadline = time.monotonic() + row.get("seconds", 900)
    where = {**row, "profile": "EmbeddedLocal"}
    while time.monotonic() < deadline:
        matches = [item for item in select_attempts(profile, cutoff) if selected(where, item)
                   and item["state"] == "Dispatched" and item["finishedMs"] is None]
        if len(matches) == 1:
            pressed = now()
            ax(pid, "press", "AXButton", "Stop")
            return {"attemptId": matches[0]["attempt_id"], "pressedAtMs": pressed,
                    "settled": await_attempt(profile, {**where, "outcome": "Cancelled", "seconds": 180}, cutoff)}
        need(not matches, "multiple active requests for the same Work root; continue with exact operator positioning")
        time.sleep(0.15)
    raise ValueError("no exact dispatched local Work request was visible before the stop deadline")


def session(args):
    work = owned(args.work)
    prepared, desktop = app_paths(work)
    lease = check_lease()
    facts = json.loads(ax_output("trust"))
    need(facts["trusted"] and facts["uid"] == facts["consoleUid"], "run in the actual approved interactive AX process context")
    script = read(input_file(work, args.script))
    need(script["scope"] == args.mode and isinstance(script["steps"], list), "script does not identify the selected profile and network mode")
    profile = work / PROFILES[args.mode]
    need(profile.resolve(strict=True) == profile, "disposable profile must be physical")
    if args.mode.startswith("acquire"):
        need(all(step["op"] in ("watch", "press", "tree", "hold") and (step["op"] != "press" or step["label"] in
                 ("Settings", "Models settings", "Download", "Repair by download", "Check files"))
                 and (step["op"] != "press" or step["label"] != "Models settings"
                      or step.get("role") == "AXCheckBox")
                 for step in script["steps"]),
             "online acquisition scripts are restricted to the snapshot manager surface")
    policy = verify_policy(args.mode) if args.mode in POLICIES else None
    command = [str(desktop), "--data-dir", str(profile)]
    if policy:
        port = args.fixture_port if args.mode == "mixed" else None
        policy_source = policy_text(args.mode, port)
        policy["installedPolicySha256"] = hashlib.sha256(policy_source.encode()).hexdigest()
        if args.mode == "offline":
            policy["kernelLoopbackPositiveControl"] = network_positive_control()
        command = [SANDBOX, "-p", policy_source, *command]
        if args.mode == "mixed":
            need(args.fixture_trace is not None, "mixed mode requires the live protected-routing fixture trace")
            with owned(args.fixture_trace).open(encoding="utf-8") as handle:
                first = json.loads(handle.readline())
            endpoint = f"http://127.0.0.1:{port}/v1"
            policy["fixtureEndpointSha256"] = hashlib.sha256(endpoint.encode("ascii")).hexdigest()
            need(first["event"] == "start" and first["protectedRouting"] is True
                 and first["endpointSha256"] == policy["fixtureEndpointSha256"],
                 "live fixture trace does not identify the exact protected loopback endpoint")
    private_log = evidence_file(work / "private", args.name, ".log")
    run_log = evidence_file(work / "evidence", args.name, ".jsonl")
    clean = False
    with private_log.open("x", encoding="utf-8") as raw, run_log.open("x", encoding="utf-8") as journal:
        def log(kind, **data):
            journal.write(json.dumps({"kind": kind, "atMs": now(), **data}, sort_keys=True) + "\n")
            journal.flush()
        started = now()
        with subprocess.Popen(command, stdout=raw, stderr=subprocess.STDOUT) as app:
            log("session", pid=app.pid, source=prepared["source"], planSha256=prepared["planSha256"],
                mode=args.mode, lease=lease, egressControl=policy)
            cutoff = started
            owner_prompt = None
            observer = None
            try:
                ax(app.pid, "watch", "AXCheckBox", "Notifications", timeout=40)
                runtime_log = private_log.read_text(encoding="utf-8", errors="replace")
                need(any(line.startswith("devworks: runtime booted in ") and f" at {profile} (recovery:" in line
                         for line in runtime_log.splitlines()), "native UI did not boot the exact disposable runtime and profile")
                if args.mode == "offline":
                    observer = OfflineObserver(app.pid, desktop)
                for row in script["steps"]:
                    need(app.poll() is None, "selected installed desktop exited during the procedure")
                    op = row["op"]
                    if op in ("watch", "press", "ensure", "input", "tree"):
                        if args.mode.startswith("acquire") and op == "press" and row["label"] in ("Download", "Repair by download"):
                            log("acquisition-space", **acquisition_space(work, profile, row))
                        result = ui_step(work, app.pid, row)
                        if op == "input" and row["label"] == HOME_COMPOSER:
                            payload = input_file(work, row["file"]).read_bytes()
                            need(hashlib.sha256(payload).hexdigest() == result["valueSha256"],
                                 "the synthetic Home prompt changed while the native composer read it")
                            owner_prompt = payload.decode("utf-8")
                    elif op == "mark":
                        cutoff, result = now(), None
                    elif op == "observe":
                        result = ax(app.pid, "watch", "*", row["label"], timeout=24)
                    elif op == "disturb":
                        need(args.repo is not None, "positioned snapshot test requires --repo")
                        result = disturb_generation(work, app.pid, profile, args.repo, args.mode, row, cutoff)
                    elif op == "stop-work":
                        result = stop_work(app.pid, profile, row, cutoff)
                    elif op == "settle":
                        result = await_attempt(profile, {**row, "ownerPrompt": owner_prompt}, cutoff)
                    elif op == "preview":
                        result = watch_preview(app.pid, app, profile, {**row, "ownerPrompt": owner_prompt}, cutoff)
                    elif op == "hold":
                        marker = evidence_file(work / "private", row["name"], ".continue")
                        need(not marker.exists(), "create the intentional resume marker only after this hold starts")
                        log("hold", name=row["name"])
                        print(f"Owner UI checkpoint {row['name']}: see {marker}", flush=True)
                        deadline = time.monotonic() + row.get("seconds", 600)
                        while app.poll() is None and not marker.is_file() and time.monotonic() < deadline:
                            time.sleep(0.25)
                        need(marker.is_file() and not marker.is_symlink(), "owner UI checkpoint remains pending")
                        result = None
                    else:
                        raise ValueError("unknown procedure op")
                    log("step", op=op, name=row.get("name"), result=result)
            finally:
                if observer is not None:
                    try:
                        log("offline-observer", **observer.finish())
                    except (OSError, ValueError, subprocess.SubprocessError):
                        log("offline-observer-incomplete")
                if app.poll() is None:
                    # Do not kill a loaded app to release the host lock. An inaccessible window
                    # needs a real owner close; the pinned launcher keeps tracking this process.
                    try:
                        ax(app.pid, "close", timeout=15)
                    except (subprocess.SubprocessError, ValueError):
                        log("ownerClosePending", pid=app.pid)
                        print(f"Close the exact disposable DevWorks window for PID {app.pid}", file=sys.stderr, flush=True)
                app.wait()
                clean = app.returncode == 0
        log("exit", cleanExit=clean)
    need(clean, "installed application didn't exit cleanly")



def snapshot_path(work, mode, model):
    need(re.fullmatch(r"[a-f0-9]{64}", model), "snapshot identity is not the exact catalogue digest")
    path = work / PROFILES[mode] / "model-snapshots" / model
    need(path.resolve(strict=True) == path, "registered snapshot cannot resolve through another directory")
    return path


def verify_snapshot(args):
    work = owned(args.work)
    prepared, _ = app_paths(work)
    plan = work / "plan/plan.json"
    case = next(case for case in read(plan)["cases"] if case["id"] == args.case)
    model = case["snapshot"]["identity"]
    command = args.repo / "tools/validation/installed_local_proof.py"
    run(sys.executable, "-I", command, "verify-snapshot", "--plan", plan, "--plan-sha256", prepared["planSha256"],
        "--case", args.case, "--snapshot", snapshot_path(work, args.mode, model),
        "--output", evidence_file(work / "evidence", args.name, ".json"))


def lookup_shard(work, repo, mode, name):
    plan = read(work / "plan/plan.json")
    need(plan["caseDefinitionSha256"] == digest(verifier(repo).CASE_PATH), "case definitions changed")
    case = next(case for case in plan["cases"] if case["id"] == "qwen4-q4")
    p = verifier(repo)
    need(plan["snapshotCatalogSha256"] == digest(p.CATALOG_PATH), "snapshot catalogue changed")
    catalogue = read(p.CATALOG_PATH)
    identity = case["snapshot"]["identity"]
    row = next(row for row in catalogue["snapshots"] if row["identity"] == identity)
    artifact = catalogue["artifacts"][row["artifact"]]
    need(re.fullmatch(r"ngram-table-\d{5}-of-\d{5}\.safetensors", name), "only an official Qwen4 Q4 lookup shard is supported")
    _, length, sha256 = next(member for member in artifact["files"] if member[0].split("/")[-1] == name)
    return snapshot_path(work, mode, identity) / name, length, sha256


def prepare_shard_move(work, repo, mode, row):
    need(mode == "offline", "only the owned offline Qwen4 Q4 registration may be disturbed")
    source, length, sha256 = lookup_shard(work, repo, mode, row["shard"])
    evidence = evidence_file(work / "evidence", row["verified"], ".json")
    verified = read(evidence)
    need(verified["kind"] == "DW-472Snapshot" and verified["case"] == "qwen4-q4"
         and verified["snapshot"] == source.parent.name and verified["planSha256"] == digest(work / "plan/plan.json"),
         "complete official snapshot verification must predate the positioned file operation")
    saved = evidence_file(work / "private", row["name"], ".owned-shard")
    info = source.lstat()
    need(stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and info.st_uid == os.getuid() and info.st_size == length
         and info.st_dev == saved.parent.stat().st_dev and not saved.exists(),
         "lookup shard is not a unique regular app-owned file on the campaign volume")
    return source, saved, sha256


def disturb_generation(work, pid, profile, repo, mode, row, cutoff):
    source, saved, sha256 = prepare_shard_move(work, repo, mode, row)
    deadline = time.monotonic() + row.get("seconds", 900)
    anchor = hashlib.sha256("Streaming response".encode()).hexdigest()
    while time.monotonic() < deadline:
        candidates = [a for a in select_attempts(profile, cutoff) if a["catalog_model_id"] == source.parent.name
                      and a["endpoint_profile"] == "EmbeddedLocal" and a["finishedMs"] is None and a["state"] == "Dispatched"]
        if len(candidates) == 1 and any(anchor in item["labelSha256s"] for item in ax(pid, "tree")):
            generation = now()
            source.rename(saved)
            return {"attemptId": candidates[0]["attempt_id"], "generationStartedMs": generation,
                    "disturbedMs": now(), "disturbedFileSha256": sha256}
        time.sleep(0.12)
    raise ValueError("did not observe a dispatched Qwen4 generation and the native streaming preview together")


def restore(args):
    work = owned(args.work)
    prepared, _ = app_paths(work)
    missing = read(evidence_file(work / "evidence", args.missing_capture, ".json"))
    source, length, sha256 = lookup_shard(work, args.repo, "offline", args.shard)
    need(missing["planSha256"] == prepared["planSha256"]
         and missing["snapshotStates"][source.parent.name]["state"] == "missing"
         and any("LocalSnapshotUnreadable" in fault for attempt in missing["attempts"].values() for fault in attempt["faults"]),
         "capture the settled native fault and durable Missing state before restoring bytes")
    database = work / "offline-profile/workspace.sqlite"
    with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True)) as cx:
        boot = cx.execute("SELECT stopped_at,shutdown_state FROM app_boots ORDER BY started_at DESC,rowid DESC LIMIT 1").fetchone()
        store = cx.execute("SELECT store_id FROM store_meta WHERE singleton=1").fetchone()
    need(boot and boot[0] and boot[1] == "Clean" and store == (missing["storeId"],),
         "the exact offline profile owning the saved snapshot must be stopped")
    backup = evidence_file(work / "private", args.name, ".owned-shard")
    info = backup.lstat()
    need(stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and info.st_size == length
         and not source.exists() and not source.is_symlink() and digest(backup) == sha256,
         "saved lookup shard does not match its exact managed registration and file digest")
    backup.rename(source)
    write(evidence_file(work / "evidence", args.name + "-restored", ".json"),
          {"restoredMs": now(), "restoredFileSha256": sha256, "snapshot": source.parent.name})


def recipe(args):
    work = owned(args.work)
    plan = read(work / "plan/plan.json")
    case = next(case for case in plan["cases"] if case["id"] == args.case)
    snapshot = case["snapshot"]["identity"]
    steps = []

    def press(label):
        return {"op": "press", "label": label}

    def prompt(role, text, outcome="Completed", setup=(), observation=None):
        name = f"{args.case}-{role}"
        path = evidence_file(work / "private", name, ".txt")
        with path.open("x", encoding="utf-8") as handle:
            handle.write(text)
        steps.extend([*setup, {"op": "input", "label": HOME_COMPOSER, "file": str(path.relative_to(work))},
                      {"op": "mark"}, press("Send message")])
        steps.append({"op": "preview" if observation else "settle", "name": name, "profile": "EmbeddedLocal",
                      "purpose": "Conversation", "snapshot": snapshot, "outcome": outcome,
                      **({"ownerReply": True} if outcome == "Completed" else {})})

    if args.phase == "home":
        steps.extend([press("Home"), press("Model or tier"), press(args.model_label)])
        efforts = {"Default": "Provider default", "Low": "Low", "High": "High", "XHigh": "Extra high"}
        for effort in case["requiredEfforts"]:
            label = next((label for key, label in efforts.items() if key.lower() == effort.lower()), effort)
            prompt(f"effort-{effort}", "Reply with the three words synthetic effort check.",
                   setup=(press("Effort"), press(label)))
        prompt("stream", "Write sixteen short numbered lines about a fictional red square. Do not use tools.",
               observation="Streaming response")
        prompt("schema", "Say schema check in the reply field.", setup=({"op": "ensure", "label": "JSON reply", "on": True},))
        steps.append({"op": "ensure", "label": "JSON reply", "on": False})
        if args.case == "qwen4-q4":
            prompt("thinking-off", "Reply exactly synthetic thinking-off check.",
                   setup=({"op": "ensure", "label": "Thinking off", "on": True},))
            steps.append({"op": "ensure", "label": "Thinking off", "on": False})
        prompt("image", "Which color is the centered solid square? Reply with the color only.",
               setup=(press("Attach images or files"), {"op": "hold", "name": f"{args.case}-attach"}))
        # The actual broker tool allowlist is role/session-specific. Use the exact installed owner tool name.
        if args.tool_label:
            prompt("tool", f"Use the {args.tool_label} read-only tool exactly once to read this synthetic session, then answer briefly.",
                   outcome="ToolCallsReady")
            steps.append({"op": "settle", "name": f"{args.case}-continuation", "profile": "EmbeddedLocal",
                          "purpose": "Conversation", "snapshot": snapshot, "outcome": "Completed", "ownerReply": True})
    else:
        steps.extend([{"op": "hold", "name": f"{args.case}-open-original-session"}])
        prompt("recovery", "Use the earlier recorded tool result from this session and summarize it. Do not call the tool again.")
    write(evidence_file(work / "private", args.name, ".json"), {"scope": "offline", "steps": steps})

def capture(args):
    work = owned(args.work)
    prepared, desktop = app_paths(work)
    command = args.repo / "tools/validation/installed_local_proof.py"
    attempts = [value for attempt in args.attempt for value in ("--attempt", attempt)]
    scope = ["--approval-id", args.approval_id] if args.approval_id else []
    run(sys.executable, "-I", command, "capture", "--plan", work / "plan/plan.json", "--plan-sha256",
        prepared["planSha256"], "--profile", work / PROFILES[args.mode], "--desktop", desktop,
        "--output", evidence_file(work / "evidence", args.name, ".json"), *attempts, *scope)



def compose(args):
    work = owned(args.work)
    prepared, _ = app_paths(work)
    raw = read(input_file(work, args.map))
    allowed = {item["id"] for item in read(work / "plan/plan.json")["cases"]}
    evidence = work / "evidence"

    def reference(name):
        need(Path(name).name == name and Path(name).suffix in (".json", ".jsonl"), "evidence references must be file names")
        path = evidence / name
        need(path.is_file() and not path.is_symlink(), "evidence file is absent or redirected")
        return {"file": name, "sha256": digest(path)}

    need(set(raw["cases"]) <= allowed, "unknown frozen case")
    cases = {}
    for case_id, item in raw["cases"].items():
        if item["state"] != "observed":
            need(item["state"] == "pending" and re.fullmatch(r"[A-Za-z0-9_-]{1,64}", item["code"]), "use a short pending status code")
            cases[case_id] = item
            continue
        cases[case_id] = {**item, "profile": reference(item["profile"]),
                          "witnesses": {key: reference(file) for key, file in item["witnesses"].items()}}
    write(evidence_file(evidence, args.name, ".json"), {"planSha256": prepared["planSha256"], "cases": cases})


def seal(args):
    work = owned(args.work)
    prepared, _ = app_paths(work)
    evidence = work / "evidence"
    command = args.repo / "tools/validation/installed_local_proof.py"
    result = subprocess.run([sys.executable, "-I", command, "seal", "--plan", work / "plan/plan.json",
                             "--plan-sha256", prepared["planSha256"], "--package-receipt", prepared["packageReceipt"],
                             "--observations", evidence_file(evidence, args.observations, ".json"),
                             "--output", evidence_file(evidence, args.name, ".json")])
    return result.returncode

def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="op", required=True)
    commands = {name: sub.add_parser(name.replace("_", "-")) for name in ("doctor", "stage", "session", "capture", "verify_snapshot", "restore", "recipe", "compose", "seal")}
    for name, command in commands.items():
        command.set_defaults(func=globals()[name])
        if name not in ("session", "compose", "recipe"):
            command.add_argument("--repo", type=Path, required=True)
        if name != "doctor":
            command.add_argument("--work", type=Path, required=True)
        if name in ("session", "capture", "verify_snapshot"):
            command.add_argument("--mode", choices=tuple(PROFILES) if name == "session" else ("offline", "mixed"), required=True)
        if name not in ("doctor", "stage"):
            command.add_argument("--name", required=True)
    commands["doctor"].add_argument("--policy-probe", action="store_true")
    commands["doctor"].add_argument("--volume", type=Path)
    commands["stage"].add_argument("--package", type=Path, required=True)
    commands["session"].add_argument("--repo", type=Path)
    commands["session"].add_argument("--script", required=True)
    commands["session"].add_argument("--fixture-port", type=int)
    commands["session"].add_argument("--fixture-trace", type=Path)
    commands["capture"].add_argument("--attempt", action="append", required=True)
    commands["capture"].add_argument("--approval-id")
    for command in ("verify_snapshot", "recipe"):
        commands[command].add_argument("--case", choices=("qwen4-q4", "qwen38-bf16", "qwen4-q8", "qwen4-bf16"), required=True)
    commands["recipe"].add_argument("--phase", choices=("home", "recovery"), required=True)
    commands["recipe"].add_argument("--model-label", required=True)
    commands["recipe"].add_argument("--tool-label")
    commands["restore"].add_argument("--shard", required=True)
    commands["restore"].add_argument("--missing-capture", required=True)
    commands["compose"].add_argument("--map", required=True)
    commands["seal"].add_argument("--observations", required=True)
    args = parser.parse_args()
    try:
        return args.func(args) or 0
    except (OSError, StopIteration, KeyError, TypeError, ValueError, sqlite3.Error, subprocess.SubprocessError) as error:
        parser.exit(2, f"DW-472 Mac procedure: {error}\n")


if __name__ == "__main__":
    sys.exit(main())
