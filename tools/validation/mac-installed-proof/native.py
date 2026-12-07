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

# The native workflow copies these reviewed sources into a fresh host scratch directory.
spec = importlib.util.spec_from_file_location("mac_campaign", Path(__file__).with_name("campaign.py"))
c = importlib.util.module_from_spec(spec)
spec.loader.exec_module(c)
CONFIG_ENV = "DEVWORKS_MLX_PROOF_CONFIG_DIR"
SOURCE = re.compile(r"[a-f0-9]{40}\Z")
DIGEST = re.compile(r"[a-f0-9]{64}\Z")
RUN_OPERATIONS = {"session", "verify-snapshot", "capture", "restore", "fixture-start", "fixture-stop"}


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


def capacity(repo):
    proof = c.verifier(repo)
    cases = proof.case_plan("mlx")["cases"]
    sizes = {case["id"]: case["snapshot"]["total_bytes"] for case in cases if "snapshot" in case}
    # The current procedure retains all four offline copies plus its separate mixed Q4 copy.
    return sum(sizes.values()) + sizes["qwen4-q4"] + proof.PACKAGE_RESERVE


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


def approval_for_attempts(work, attempts):
    path = work / "mixed-profile/workspace.sqlite"
    placeholders = ",".join("?" for _ in attempts)
    with c.closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as cx:
        rows = cx.execute(f"""
            SELECT d.approval_id FROM protected_route_dispatches d JOIN decision_approvals a ON d.approval_id = a.id
            JOIN usage_attempts u ON u.request_id = json_extract(a.payload_json, '$.reviewed.intent.request')
            WHERE a.state = 'Approved' AND a.operation_kind = 'router.disclose_context'
              AND u.endpoint_profile = 'CompatibleChat' AND u.attempt_id IN ({placeholders})
        """, attempts).fetchall()
    c.need(len(rows) == 1, "no unique consumed native approval was found for the selected fixture attempts")
    return rows[0][0]


def seal_campaign(work, repo, config):
    source = c.input_file(work, config["observations"])
    report = c.read(source)
    for case in report["cases"].values():
        if case["state"] != "observed":
            continue
        case["attempts"] = {role: attested_attempt(work, value) for role, value in case["attempts"].items()}
        if "effortAttempts" in case:
            case["effortAttempts"] = [attested_attempt(work, value) for value in case["effortAttempts"]]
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
        with (self.args.work / "private/responder.log").open("x", encoding="utf-8") as log:
            self.process = subprocess.Popen([sys.executable, "-I", command, workloads, "--manifest-sha256",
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
        {"op": "press", "label": "Models"},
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
                    approval = approval_for_attempts(args.work, attempts)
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


def prepared_run(args):
    work = c.owned(args.work)
    root = c.root_path()
    facts = json.loads(c.output(c.AX, "trust", timeout=12))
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
    runtime = args.runtime.resolve(strict=True)
    c.need(c.output("git", "-C", runtime, "rev-parse", "HEAD") == package["runtime"]["commit"]
           and not c.output("git", "-C", runtime, "status", "--porcelain", "--untracked-files=no"),
           "runtime checkout must retain the exact immutable package pin and unmodified tracked files")
    configuration = None
    if args.mode == "campaign":
        configuration = load_configuration(package, root)
        c.need(volume["freeBytes"] >= capacity(args.repo), "the approved SSD lacks space for the frozen retained case inventory")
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
    parser.add_argument("--under-lease", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    try:
        if args.under_lease:
            c.check_lease()
            c.owned(args.work)
            return (discovery if args.mode == "discovery" else campaign)(args)
        return prepared_run(args)
    except (OSError, ValueError, KeyError, TypeError, StopIteration, sqlite3.Error, subprocess.SubprocessError) as error:
        parser.exit(2, f"DW-592 installed MLX: {error}\n")


if __name__ == "__main__":
    sys.exit(main())
