#!/usr/bin/env python3
"""Run the exact installed MLX discovery or an explicitly provisioned native campaign."""
import argparse
from contextlib import contextmanager
import importlib.util
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import signal
import sqlite3
import subprocess
import sys
import time
from types import SimpleNamespace
from xml.parsers.expat import ExpatError

# The native workflow copies these reviewed sources into a fresh host scratch directory.
spec = importlib.util.spec_from_file_location("mac_campaign", Path(__file__).with_name("campaign.py"))
c = importlib.util.module_from_spec(spec)
spec.loader.exec_module(c)
CONFIG_ENV = "DEVWORKS_MLX_PROOF_CONFIG_DIR"
AX_HELPER_IDENTIFIER = "com.sceneworks.devworks.qualification.ax"
AX_HELPER_EXECUTABLE = "devworks-qualification-ax"
SOURCE = re.compile(r"[a-f0-9]{40}\Z")
DIGEST = re.compile(r"[a-f0-9]{64}\Z")
RUN_OPERATIONS = {"session", "verify-snapshot", "capture", "restore", "fixture-start", "fixture-stop"}
LEARNED_SOURCE_GATES = {
    "DW-589 Home JSON reply and Thinking off": "88d8c8b99a27c8a33b1806709febed699feb0efd",
    "DW-471 protected owner routing": "5ae57bcd4149166beb1b28d822b7924a3bfa9a5c",
}
MODEL_CASES = ("qwen4-q4", "qwen38-bf16", "qwen4-q8", "qwen4-bf16")
CASE_IDS = (*MODEL_CASES, "device-release", "owner-mixed-route")


def host_volume(path):
    summary = c.output("/bin/df", "-P", path).splitlines()
    device = summary[-1].split()[0]
    c.need(device.startswith("/dev/disk"), "the proof volume must be a local SSD")
    info = plistlib.loads(subprocess.check_output(["/usr/sbin/diskutil", "info", "-plist", device], timeout=20))
    c.need(info.get("SolidState") is True and info.get("FilesystemName") == "APFS",
           "the proof profile and managed snapshot volumes must be native APFS SSDs")
    return {"solidState": True, "filesystem": "APFS", "freeBytes": shutil.disk_usage(path).free}


def safe_provisioned(path):
    c.need(path.is_absolute() and path.resolve(strict=True) == path and path.stat().st_mode & 0o022 == 0,
           "campaign configuration must be physical and protected from group/other writes")
    c.need(path.stat().st_uid in (0, os.getuid()), "campaign configuration has an unexpected owner")
    return path


def bind_ax_helper(root):
    host = root / "hosts" / c.active_host()
    runner = host / "runner"
    folder = runner / "devworks-qualification"
    try:
        folder.lstat()
    except FileNotFoundError:
        c.AX = c.HERE / "ax"
        c.AX_BUNDLE = None
        return {"executableSha256": c.digest(c.AX), "cdHash": None}
    app = folder / "DevWorks Qualification Helper.app"
    directories = (root, host.parent, host, runner, folder, app, app / "Contents", app / "Contents/MacOS")
    receipt_path = folder / "helper-receipt.json"
    info = app / "Contents/Info.plist"
    executable = app / "Contents/MacOS" / AX_HELPER_EXECUTABLE
    files = (receipt_path, info, executable)
    for path in directories:
        c.need(safe_provisioned(path).is_dir(), "invalid provisioned AX helper directory")
    for path in files:
        c.need(safe_provisioned(path).is_file(), "invalid provisioned AX helper file")
    # BSD ls prints each extended ACL entry on an additional line. Mode bits alone omit those grants.
    entries = c.output("/bin/ls", "-blde", *directories, *files, timeout=12).splitlines()
    c.need(len(entries) == len(directories) + len(files), "provisioned AX helper paths must have no extended ACL")
    c.need(receipt_path.stat().st_size <= 4096, "invalid AX helper receipt")
    receipt = c.read(receipt_path)
    c.need(type(receipt) is dict and set(receipt) == {"schemaVersion", "sourceSha256", "executableSha256", "cdHash"}
           and type(receipt["schemaVersion"]) is int and receipt["schemaVersion"] == 1
           and SOURCE.fullmatch(receipt["cdHash"]) and DIGEST.fullmatch(receipt["executableSha256"])
           and receipt["sourceSha256"] == c.digest(c.HERE / "ax.swift"), "invalid AX helper source custody")

    c.need(info.stat().st_size <= 65536, "invalid AX helper property list")
    try:
        metadata = plistlib.loads(info.read_bytes())
    except (plistlib.InvalidFileException, ExpatError) as error:
        raise ValueError("invalid AX helper property list") from error
    c.need(metadata["CFBundleIdentifier"] == AX_HELPER_IDENTIFIER
           and metadata["CFBundleExecutable"] == AX_HELPER_EXECUTABLE, "wrong AX helper bundle identity")
    c.need(os.access(executable, os.X_OK)
           and c.digest(executable) == receipt["executableSha256"], "wrong AX helper executable")
    subprocess.run(["/usr/bin/codesign", "--verify", "--strict", app], check=True, capture_output=True, timeout=12)
    signature = subprocess.run(["/usr/bin/codesign", "-d", "--verbose=4", app], check=True,
                               text=True, capture_output=True, timeout=12).stderr
    c.need(f"Identifier={AX_HELPER_IDENTIFIER}" in signature.splitlines()
           and f"CDHash={receipt['cdHash']}" in signature.splitlines(), "wrong AX helper code signature")
    c.AX = executable
    c.AX_BUNDLE = app
    return {"executableSha256": receipt["executableSha256"], "cdHash": receipt["cdHash"]}


def capacity(repo):
    proof = c.verifier(repo)
    cases = proof.case_plan("mlx")["cases"]
    sizes = {case["id"]: case["snapshot"]["total_bytes"] for case in cases if "snapshot" in case}
    # Q4 and Qwen3.8 must coexist for the in-process switch. Other cases may be staged in phases.
    pair = sizes["qwen4-q4"] + sizes["qwen38-bf16"]
    return max(pair, *sizes.values()) + proof.PACKAGE_RESERVE


def admit_source(repo, package, mode):
    if mode == "campaign":
        for capability, revision in LEARNED_SOURCE_GATES.items():
            result = subprocess.run(["git", "-C", repo, "merge-base", "--is-ancestor", revision, package["source"]],
                                    capture_output=True, timeout=15)
            c.need(result.returncode == 0, f"package is discovery-only until it includes {capability}")


def load_configuration(package, root):
    configured = os.environ.get(CONFIG_ENV)
    c.need(bool(configured), f"learned qualification needs the provisioned {CONFIG_ENV} directory")
    folder = safe_provisioned(Path(configured))
    runner_config = root / "hosts" / c.active_host() / "runner"
    c.need(folder.is_dir() and folder.is_relative_to(runner_config) and folder != runner_config,
           "campaign configuration must be in the executing host's approved runner storage")
    path = safe_provisioned(folder / "campaign.json")
    config = c.read(path)
    c.need(type(config) is dict and config["kind"] == "DW-592MLXCampaign" and config["schemaVersion"] == 1
           and config["source"] == package["source"] and config["runtimeCommit"] == package["runtime"]["commit"],
           "provisioned procedure is for a different native package source or runtime")
    c.need(len(config["files"]) <= 256 and len(config["steps"]) <= 256 and config["steps"], "invalid campaign size")
    sources = []
    for row in config["files"]:
        name, sha = row["file"], row["sha256"]
        c.need(re.fullmatch(r"[A-Za-z0-9_-]+\.(txt|json)", name) and DIGEST.fullmatch(sha), "invalid synthetic input reference")
        source = safe_provisioned(folder / name)
        c.need(source.is_file() and source.stat().st_size <= 2 * 1024 * 1024 and c.digest(source) == sha,
               "synthetic input file failed its provisioned checksum")
        sources.append(source)
    c.need(len({path.name for path in sources}) == len(sources) and
           all(step["op"] in RUN_OPERATIONS for step in config["steps"]), "duplicate inputs or unsupported operation")
    return path, config, sources


def attested_attempt(work, value):
    if isinstance(value, str) and re.fullmatch(r"[A-Za-z0-9_-]{1,128}", value):
        return value
    c.need(isinstance(value, dict) and set(value) == {"boot", "step"}, "supply an exact attempt ID or journal step")
    path = c.evidence_file(work / "evidence", value["boot"], ".jsonl")
    with path.open(encoding="utf-8") as handle:
        candidates = [row["result"] for row in map(json.loads, handle) if row.get("name") == value["step"]
                      and row["kind"] == "step" and row["op"] in ("settle", "preview", "stop-work", "disturb")]
    c.need(len(candidates) == 1, "native journal did not identify one attempt")
    row = candidates[0]
    return row.get("attemptId") or row.get("attempt_id") or row["candidate"]["attempt_id"]


def approval_for_attempts(work, repo, attempts):
    path = work / "mixed-profile/workspace.sqlite"
    with c.closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as cx:
        cx.row_factory = sqlite3.Row
        verifier = c.verifier(repo)
        windows = {attempt: verifier.read_attempt(cx, attempt) for attempt in attempts}
        verifier.mixed_reply_attempts(cx, windows)
        placeholders = ",".join("?" for _ in windows)
        rows = cx.execute(f"""
            SELECT d.approval_id FROM protected_route_dispatches d JOIN decision_approvals a ON d.approval_id = a.id
            JOIN usage_attempts u ON u.request_id = json_extract(a.payload_json, '$.reviewed.intent.request')
            WHERE a.state = 'Approved' AND a.operation_kind = 'router.disclose_context'
              AND u.endpoint_profile = 'CompatibleChat' AND u.attempt_id IN ({placeholders})
        """, tuple(windows)).fetchall()
    c.need(len(rows) == 1, "no unique consumed native approval was found for the selected fixture attempts")
    return rows[0][0]


def offline_observation(work, name, case, boots):
    evidence = work / "evidence"
    prepared = c.read(work / "campaign.json")
    capture_path = evidence / case["profile"]
    c.need(capture_path.resolve(strict=True) == capture_path and capture_path.parent == evidence,
           "offline witness requires the exact private profile capture")
    profile = c.read(capture_path)
    c.need(profile["kind"] == "DW-472InstalledProfile" and profile["planSha256"] == prepared["planSha256"]
           and profile["desktopSha256"] == prepared["desktopSha256"], "profile capture did not bind this installed plan")
    attempts = [profile["attempts"][id] for id in [*case["attempts"].values(), *case.get("effortAttempts", [])]]
    observations = []
    for boot in boots:
        journal = c.evidence_file(evidence, boot, ".jsonl")
        with journal.open(encoding="utf-8") as handle:
            rows = list(map(json.loads, handle))
        session = rows[0]
        [observation] = [row for row in rows if row["kind"] == "offline-observer"]
        control = session["egressControl"]
        c.need(session["mode"] == "offline" and session["planSha256"] == prepared["planSha256"]
               and session["source"] == prepared["source"] and observation["rootPid"] == session["pid"]
               and control["installedPolicySha256"] == c.digest(c.POLICIES["offline"])
               and control["kernelLoopbackPositiveControl"] is True
               and control["controls"]["nonLoopback"] == {"unrestrictedAllowed": True, "inheritingChildAllowed": False}
               and observation["nonLoopbackPeerSamples"] == observation["failedSamples"] == 0
               and observation["samples"] >= 2 and 0 <= observation["maxGapMs"] <= 2500
               and session["atMs"] <= observation["startedMs"] <= observation["endedMs"] <= rows[-1]["atMs"]
               and rows[-1]["kind"] == "exit" and rows[-1]["cleanExit"] is True,
               "missing uninterrupted clean offline process observation and kernel controls")
        observations.append(observation)
    c.need(bool(attempts) and all(any(check["rootPid"] == attempt["processId"]
                and check["startedMs"] <= attempt["created_at"] <= attempt["finishedAtMs"] <= check["endedMs"]
                for check in observations) for attempt in attempts), "offline sampling did not cover every actual attempt interval")
    filename = name + "-offline.json"
    c.write(evidence / filename, {"kind": "DW-472Offline", "case": name, "planSha256": prepared["planSha256"],
           "desktopSha256": prepared["desktopSha256"], "method": "Child Seatbelt IP deny and libproc socket census",
           "startedMs": min(item["startedMs"] for item in observations), "endedMs": max(item["endedMs"] for item in observations),
           "processIds": sorted({pid for item in observations for pid in item["processIds"]}),
           "nonLoopbackAllowed": 0, "blockedProbe": True,
           "kernelLoopbackPositiveControl": True, "kernelSamples": sum(item["samples"] for item in observations)})
    return filename


def seal_campaign(work, repo, config):
    source = c.input_file(work, config["observations"])
    report = c.read(source)
    for name, case in report["cases"].items():
        if case["state"] != "observed":
            continue
        case["attempts"] = {role: attested_attempt(work, value) for role, value in case["attempts"].items()}
        if "effortAttempts" in case:
            case["effortAttempts"] = [attested_attempt(work, value) for value in case["effortAttempts"]]
        if name in MODEL_CASES:
            c.need("offline" not in case["witnesses"], "use native boot observations for the offline witness")
            case["witnesses"]["offline"] = offline_observation(work, name, case, case.pop("offlineBoots"))
    resolved = work / "private/resolved-observations.json"
    c.write(resolved, report)
    c.compose(SimpleNamespace(work=work, map=str(resolved.relative_to(work)), name="observations"))
    return c.seal(SimpleNamespace(work=work, repo=repo, observations="observations", name="receipt"))


class LoopbackFixture:
    def __init__(self, args):
        self.args = args
        self.process = None
        self.trace = args.work / "evidence/responder.jsonl"
        self.port = None

    def start(self, step):
        c.need(self.process is None, "start one new mixed-route responder")
        workloads = Path(step["workloads"])
        c.need(workloads.is_absolute() and workloads.resolve(strict=True) == workloads
               and workloads.is_relative_to(c.root_path()) and DIGEST.fullmatch(step["manifestSha256"]),
               "fixture workload must be provisioned under DEV_HOST_ROOT with an exact digest")
        self.port = step["port"]
        c.need(type(self.port) is int and 1024 <= self.port <= 65535, "use one fixed unprivileged fixture port")
        command = self.args.repo / "tools/validation/stream_provider.py"
        # Isolated Python omits the script directory, including the reviewed sibling helper.
        entry = """\
import runpy
import sys
from pathlib import Path

script = Path(sys.argv.pop(1))
sys.path.insert(0, str(script.parent))
runpy.run_path(str(script), run_name="__main__")
"""
        with (self.args.work / "private/responder.log").open("x", encoding="utf-8") as log:
            self.process = subprocess.Popen([sys.executable, "-I", "-B", "-c", entry, command, workloads, "--manifest-sha256",
                                             step["manifestSha256"], "--protected-routing-trace", "--port", str(self.port),
                                             "--trace", self.trace], stdout=log, stderr=subprocess.STDOUT)
        deadline = time.monotonic() + 90
        while not self.trace.is_file() or self.trace.stat().st_size == 0:
            c.need(self.process.poll() is None and time.monotonic() < deadline, "protected fixture did not start")
            time.sleep(0.1)

    def stop(self):
        c.need(self.process is not None and self.process.poll() is None, "the exact protected fixture is not running")
        self.process.send_signal(signal.SIGINT)
        c.need(self.process.wait(timeout=12) == 0, "protected fixture did not close cleanly")
        self.process = None

    def close(self):
        if self.process is not None and self.process.poll() is None:
            self.stop()


def discovery(args):
    egress = args.work / "evidence"
    script = args.work / "private/discovery.json"
    c.write(script, {"scope": "offline", "steps": [
        {"op": "watch", "label": "Notifications"},
        {"op": "press", "label": "Settings"},
        {"op": "press", "role": "AXCheckBox", "label": "Models settings"},
        {"op": "watch", "label": "Local models"},
        {"op": "tree", "name": "installed-local-models"},
    ]})
    c.session(SimpleNamespace(work=args.work, repo=args.repo, mode="offline", name="discovery",
                              script=str(script.relative_to(args.work)), fixture_port=None, fixture_trace=None))
    profile = args.work / "offline-profile"
    with c.closing(sqlite3.connect((profile / "workspace.sqlite").as_uri() + "?mode=ro&immutable=1", uri=True)) as cx:
        attempts = cx.execute("SELECT count(*) FROM usage_attempts").fetchone()[0]
        snapshots = cx.execute("SELECT count(*) FROM local_snapshots").fetchone()[0]
        last = cx.execute("SELECT stopped_at,shutdown_state FROM app_boots ORDER BY started_at DESC,rowid DESC LIMIT 1").fetchone()
    c.need(snapshots == 0 and attempts == 0 and last and last[0] is not None and last[1] == "Clean",
           "discovery needs a clean no-weight installed boot with zero attempts and registrations")
    c.write(egress / "discovery.json", {"kind": "DW-592MLXDiscovery", "passed": True, "nativeBoot": "Clean",
                                      "learnedAttempts": attempts, "registeredSnapshots": snapshots,
                                      "sessionJournalSha256": c.digest(egress / "discovery.jsonl"),
                                      "planSha256": c.read(args.work / "campaign.json")["planSha256"]})
    return 0


def campaign(args):
    configuration = args.work / "private/campaign.json"
    runner = c.read(args.work / "evidence/runner.json")
    c.need(runner["mode"] == "campaign" and runner["stagedCampaignSha256"] == c.digest(configuration),
           "learned steps require the admitted and staged manual campaign")
    config = c.read(configuration)
    for row in config["files"]:
        c.need(c.digest(c.input_file(args.work, "private/" + row["file"])) == row["sha256"],
               "synthetic input changed after admission")
    fixture = LoopbackFixture(args)
    try:
        for step in config["steps"]:
            params = {**step, "work": args.work, "repo": args.repo}
            operation = step["op"]
            if operation == "session":
                params.update(fixture_port=fixture.port, fixture_trace=fixture.trace)
                c.session(SimpleNamespace(**params))
            elif operation == "verify-snapshot":
                c.verify_snapshot(SimpleNamespace(**params))
            elif operation == "restore":
                c.restore(SimpleNamespace(**params))
            elif operation == "capture":
                attempts = [attested_attempt(args.work, ref) for ref in step["attempt"]]
                c.need(bool(attempts), "capture needs at least one declared attempt")
                approval = step.get("approvalId")
                if approval == "from-capture-attempts":
                    c.need(step["mode"] == "mixed", "disclosure lookup is limited to the disposable mixed profile")
                    approval = approval_for_attempts(args.work, args.repo, attempts)
                params.update(attempt=attempts, approval_id=approval)
                c.capture(SimpleNamespace(**params))
            elif operation == "fixture-start":
                fixture.start(step)
            elif operation == "fixture-stop":
                fixture.stop()
            else:
                raise ValueError("unsupported operation in the frozen campaign")
        c.need(fixture.process is None, "finish the trace with an explicit graceful fixture stop")
        return seal_campaign(args.work, args.repo, config)
    finally:
        fixture.close()


def public_projection(mode, work, exit_code):
    result = {"kind": "DW-592MLXPublicReceipt", "schemaVersion": 1, "mode": mode, "passed": False}
    private = work / "evidence"

    def record(name, kind):
        path = private / name
        if not path.exists():
            return None
        c.need(path.is_file() and not path.is_symlink(), "private receipt is not a physical file")
        row = c.read(path)
        c.need(row["kind"] == kind, "unexpected private receipt kind")
        return row

    runner = record("runner.json", "DW-592MLXRunner")
    if runner is None:
        return result
    source, revision, tag = runner["source"], runner["runtime"]["commit"], runner["runtime"]["tag"]
    c.need(runner["mode"] == mode and SOURCE.fullmatch(source) and SOURCE.fullmatch(revision)
           and re.fullmatch(r"runtime-\d{4}\.\d{2}\.\d+", tag) and DIGEST.fullmatch(runner["packageReceiptSha256"]),
           "invalid native provenance in private runner receipt")
    result.update(source=source, runtime={"commit": revision, "tag": tag}, packageReceiptSha256=runner["packageReceiptSha256"])
    hardware = runner["windowAuthority"]
    volume = runner["volume"]
    c.need(hardware["trusted"] is True and hardware["uid"] == hardware["consoleUid"] and hardware["architecture"] == "arm64"
           and type(hardware["unifiedMemoryBytes"]) is int and hardware["unifiedMemoryBytes"] > 0
           and type(volume["freeBytes"]) is int and volume["freeBytes"] >= 0
           and volume["solidState"] is True and volume["filesystem"] == "APFS", "invalid native admission facts")
    result["host"] = {"architecture": "arm64", "interactiveAxTrusted": True, "unifiedMemoryBytes": hardware["unifiedMemoryBytes"],
                      "profileVolume": {"solidState": True, "filesystem": "APFS", "freeBytes": volume["freeBytes"]}}
    if mode == "discovery":
        discovery = record("discovery.json", "DW-592MLXDiscovery")
        if discovery is not None:
            c.need(discovery["passed"] is True and discovery["nativeBoot"] == "Clean"
                   and type(discovery["learnedAttempts"]) is int and discovery["learnedAttempts"] == 0
                   and type(discovery["registeredSnapshots"]) is int and discovery["registeredSnapshots"] == 0
                   and DIGEST.fullmatch(discovery["planSha256"]), "invalid no-weight discovery receipt")
            result.update(nativeBoot="Clean", learnedAttempts=0, registeredSnapshots=0, planSha256=discovery["planSha256"],
                          passed=exit_code == 0)
        return result
    receipt = record("receipt.json", "DW-472Receipt")
    if receipt is None:
        return result
    c.need(receipt["schemaVersion"] == 1 and receipt["source"] == source and receipt["platform"] == "mlx"
           and receipt["runtime"] == result["runtime"] and receipt["packageReceiptSha256"] == result["packageReceiptSha256"]
           and type(receipt["passed"]) is bool and DIGEST.fullmatch(receipt["planSha256"])
           and set(receipt["cases"]) == set(CASE_IDS), "invalid sealed native receipt provenance")
    cases = {}
    for case, row in receipt["cases"].items():
        status = row["state"]
        c.need(status in ("verified", "pending", "unverified"), "unknown proof case state")
        cases[case] = {"state": status}
        if case in MODEL_CASES and status == "verified":
            c.need(DIGEST.fullmatch(row["snapshot"]), "invalid installed snapshot identity")
            cases[case]["snapshot"] = row["snapshot"]
        if case in ("qwen4-q4", "qwen38-bf16") and status == "verified":
            capacity = row["capacity"]
            rendered = capacity["renderedPromptTokens"]
            reserve = capacity["effectiveOutputReservationTokens"]
            c.need(type(rendered) is int and rendered > 0 and type(reserve) is int and reserve > 0
                   and capacity["renderedPlusReservedTokens"] == rendered + reserve >= 16384, "invalid native capacity projection")
            cases[case].update(renderedPromptTokens=rendered, effectiveOutputReservationTokens=reserve,
                               renderedPlusReservedTokens=rendered + reserve)
        if case == "device-release" and status == "verified":
            device = row["device"]
            c.need(all(DIGEST.fullmatch(device[key]) for key in ("snapshot", "manifestSha256", "restoredSnapshotSha256")),
                   "invalid repaired snapshot projection")
            cases[case].update(snapshot=device["snapshot"], manifestSha256=device["manifestSha256"],
                               restoredSnapshotSha256=device["restoredSnapshotSha256"])
        if case == "owner-mixed-route" and status == "verified":
            mixed = row["mixed"]
            remote_requests = mixed["authorizedRemoteRequests"]
            c.need(DIGEST.fullmatch(mixed["responderTraceSha256"]) and mixed["preApprovalRemoteRequests"] == 0
                   and type(remote_requests) is int and remote_requests > 0
                   and remote_requests == len(mixed["remoteAttemptIds"]), "invalid mixed route projection")
            cases[case].update(responderTraceSha256=mixed["responderTraceSha256"], preApprovalRemoteRequests=0,
                               authorizedRemoteRequests=remote_requests)
    result.update(cases=cases, planSha256=receipt["planSha256"],
                  passed=exit_code == 0 and receipt["passed"] and all(row["state"] == "verified" for row in cases.values()))
    return result


def prepared_run(args):
    work = c.owned(args.work)
    root = c.root_path()
    helper = bind_ax_helper(root)
    facts = json.loads(c.ax_output("trust"))
    c.need(facts["trusted"] is True and facts["uid"] == facts["consoleUid"],
           "the actual workflow listener needs a trusted native AX process in its interactive console")
    facts.update(c.verify_policy("offline"))
    facts.update({"architecture": c.output("/usr/bin/uname", "-m"),
                  "hardwareModel": c.output("/usr/sbin/sysctl", "-n", "hw.model"),
                  "unifiedMemoryBytes": int(c.output("/usr/sbin/sysctl", "-n", "hw.memsize"))})
    c.need(facts["architecture"] == "arm64", "native Apple Silicon execution is required")
    volume = host_volume(work.parent)
    proof = c.verifier(args.repo)
    package = proof.checked_package(args.package)
    c.need(package["platform"] == "mlx" and SOURCE.fullmatch(package["source"]), "invalid exact Apple Silicon artifact")
    admit_source(args.repo, package, args.mode)
    runtime = args.runtime.resolve(strict=True)
    c.need(c.output("git", "-C", runtime, "rev-parse", "HEAD") == package["runtime"]["commit"]
           and not c.output("git", "-C", runtime, "status", "--porcelain", "--untracked-files=no"),
           "runtime checkout must retain the exact immutable package pin and unmodified tracked files")
    configuration = None
    if args.mode == "campaign":
        configuration = load_configuration(package, root)
        c.need(volume["freeBytes"] >= capacity(args.repo), "the approved SSD cannot stage the full pair or largest required case")
    c.stage(SimpleNamespace(work=work, repo=args.repo, package=args.package))
    staged_config = None
    if configuration:
        _, config, files = configuration
        staged_config = work / "private/campaign.json"
        c.write(staged_config, config)
        for item in files:
            destination = work / "private" / item.name
            with destination.open("xb") as handle, item.open("rb") as source:
                shutil.copyfileobj(source, handle)
            expected = next(row["sha256"] for row in config["files"] if row["file"] == item.name)
            c.need(c.digest(destination) == expected, "provisioned synthetic input changed while staging")
    # Task metadata stays separate from the plan so both platform verifiers use the same plan revision.
    c.write(work / "evidence/runner.json", {"kind": "DW-592MLXRunner", "mode": args.mode, "source": package["source"],
                                            "runtime": package["runtime"], "windowAuthority": facts, "volume": volume,
                                            "axHelper": helper,
                                            "minimumCampaignFreeBytes": capacity(args.repo),
                                            "packageReceiptSha256": c.digest(args.package),
                                            "campaignConfigSha256": c.digest(configuration[0]) if configuration else None,
                                            "stagedCampaignSha256": c.digest(staged_config) if staged_config else None})
    launcher = runtime / "scripts/ci/inference_metal_launcher.py"
    command = [sys.executable, "-I", launcher, "--wait-seconds", "900", "--", sys.executable, "-I", Path(__file__),
               "--under-lease", "--mode", args.mode, "--repo", args.repo, "--runtime", runtime,
               "--work", work, "--package", args.package]
    return subprocess.run(command).returncode


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", choices=("discovery", "campaign"), required=True)
    for name in ("repo", "runtime", "package", "work"):
        parser.add_argument(f"--{name}", type=Path, required=True)
    parser.add_argument("--public", type=Path)
    parser.add_argument("--under-lease", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    public = None
    code = 2
    try:
        if args.under_lease:
            c.check_lease()
            work = c.owned(args.work)
            c.need(bind_ax_helper(c.root_path()) == c.read(work / "evidence/runner.json")["axHelper"],
                   "AX helper identity changed before the Metal lease")
            return (discovery if args.mode == "discovery" else campaign)(args)
        c.need(args.public is not None, "supply a fresh public receipt directory separate from the private campaign")
        destination = c.owned(args.public)
        work = c.owned(args.work)
        c.need(not destination.is_relative_to(work) and not work.is_relative_to(destination),
               "public receipts must be outside the private campaign")
        destination.mkdir(mode=0o700)
        public = destination
        code = prepared_run(args)
    except (OSError, ValueError, KeyError, TypeError, StopIteration, sqlite3.Error, subprocess.SubprocessError) as error:
        print(f"DW-592 installed MLX: {error}", file=sys.stderr)
    if public is not None and public.is_dir():
        try:
            result = public_projection(args.mode, args.work, code)
        except (OSError, TypeError, KeyError, ValueError):
            code = 2
            result = {"kind": "DW-592MLXPublicReceipt", "schemaVersion": 1, "mode": args.mode, "passed": False}
        try:
            c.write(public / "report.json", result)
            if code == 0 and not result["passed"]:
                code = 2
        except OSError as error:
            print(f"DW-592 installed MLX public receipt: {error}", file=sys.stderr)
            return 2
    return code


if __name__ == "__main__":
    sys.exit(main())
