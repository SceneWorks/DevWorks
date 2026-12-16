"""Native signed Update review. Run from the combined source on an unprivileged Ubuntu x64 host."""
from contextlib import ExitStack, closing
from hashlib import file_digest, sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import runpy
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import threading
import tomllib

# DW-661 added migration 96. Use its integration commit as the older updater
# build with that exact ledger, before the rest of DW-F27 changed the app.
BASE = "7e3bee0b3f3b4eb44f86fbd0b9dab897fbf37308"
HERE = Path(__file__).resolve().parent
qualify = runpy.run_path(str(HERE / "qualify.py"))


def run(*args, **kwargs):
    return subprocess.run(args, check=True, **kwargs)


def digest(path):
    with path.open("rb") as file:
        return file_digest(file, "sha256").hexdigest()


def release_revision(source, base_version):
    """Make the minimum marked package change in a detached temporary worktree."""
    major, minor, patch = map(int, base_version.split("."))
    version = f"{major}.{minor}.{patch + 1}"
    cargo = source / "crates/devworks-desktop/Cargo.toml"
    lock = source / "Cargo.lock"
    for path, before, after in [
        (cargo, "version.workspace = true", f'version = "{version}"'),
        (lock, f'name = "devworks-desktop"\nversion = "{base_version}"',
         f'name = "devworks-desktop"\nversion = "{version}"'),
    ]:
        text = path.read_text()
        if text.count(before) != 1:
            raise ValueError(f"unexpected desktop version declaration in {path.name}")
        path.write_text(text.replace(before, after))
    run("git", "-c", "core.hooksPath=" + os.devnull, "add", "--", cargo, lock, cwd=source)
    # No refs, hooks, signatures or user config participate in the test packaging identity.
    parent = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=source, text=True).strip()
    tree = subprocess.check_output(["git", "write-tree"], cwd=source, text=True).strip()
    timestamp = subprocess.check_output(["git", "log", "-1", "--format=%cI", parent], cwd=source,
                                        text=True).strip()
    names = {f"GIT_{role}_{field}": value for role in ["AUTHOR", "COMMITTER"]
             for field, value in [("NAME", "Development Qualification"), ("EMAIL", "fixture@invalid"),
                                  ("DATE", timestamp)]}
    commit = subprocess.check_output(["git", "-c", "commit.gpgsign=false", "commit-tree", tree, "-p", parent, "-m",
                                      "Mark the disposable desktop qualification release"], cwd=source,
                                     env={**os.environ, **names}, text=True).strip()
    run("git", "-c", "core.hooksPath=" + os.devnull, "checkout", "--quiet", "--detach", commit, cwd=source)
    print(f"Candidate source {parent}, marked package source {commit}, version {version}", flush=True)
    return commit, version


def stage(directory, image, release, key, replacement):
    directory.mkdir(parents=True, exist_ok=True)
    marker = b"Replacement public development package\n" if replacement else b"Public development package\n"
    with tempfile.TemporaryDirectory(dir=directory) as temp:
        temp = Path(temp)
        archive = temp / "app.bundle"
        with archive.open("xb") as output, image.open("rb") as stream:
            output.write(marker)
            shutil.copyfileobj(stream, output, 2**20)
        name = "QUALIFICATION.txt"
        manifest = {
            "format": 1, "product": "SceneWorks/DevWorks", "releaseId": 488,
            "tag": "v" + release["version"], "target": release["target"], "owner": "linux_standalone",
            "build": release["build"], "helpDigest": release["helpDigest"], "migrations": release["migrations"],
            "archiveAsset": f"DevWorks-{release['target']}.bundle",
            "archive": {"bytes": archive.stat().st_size, "sha256": digest(archive)},
            "files": [{"path": name, "content": {"bytes": len(marker), "sha256": sha256(marker).hexdigest()},
                       "executable": False},
                      {"path": "devworks-desktop", "content": {"bytes": image.stat().st_size, "sha256": digest(image)},
                       "executable": True}], "destructiveMigration": False,
        }
        document = temp / "manifest.json"
        document.write_bytes(json.dumps(manifest, separators=(",", ":")).encode())
        run("openssl", "pkeyutl", "-sign", "-rawin", "-inkey", key, "-in", document,
            "-out", temp / "manifest.sig")
        commitment = digest(document)
        temp.rename(directory / commitment)
    return {"manifest": manifest, "manifest_digest": commitment}


class Fixture(BaseHTTPRequestHandler):
    def send(self, content_type, body):
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path != "/v1/models":
            self.send_error(404)
            return
        self.send("application/json", b'{"object":"list","data":[{"id":"qualification","object":"model"}]}')

    def do_POST(self):
        length = int(self.headers.get("Content-Length", 0))
        if self.path != "/v1/chat/completions" or not (0 < length <= 2**20):
            self.send_error(400)
            return
        request = json.loads(self.rfile.read(length))
        if request["model"] != "qualification" or not request.get("stream") or self.headers.get("Authorization"):
            self.send_error(400)
            return
        judgment = any(message.get("role") == "system" and
                       "Apply the rubric to the anonymous outputs" in message.get("content", "")
                       for message in request["messages"])
        with self.server.lock:
            if judgment:
                self.server.judge_requests.append(request)
                action = [{"verdict": "pass", "reason": "The output names the exact fixture file."}] * 2
            else:
                index = len(self.server.trial_requests)
                self.server.trial_requests.append(request)
                action = {"describe": "process.execute"} if index % 2 == 0 else {"answer": "example.txt"}
        message = {"choices": [{"index": 0, "delta": {"content": json.dumps(action)}, "finish_reason": "stop"}]}
        self.send("text/event-stream", f"data: {json.dumps(message)}\n\ndata: [DONE]\n\n".encode())


def check_receipts(root, images, commits, selection):
    project = (root / "project-id").read_text()
    with closing(sqlite3.connect((root / "profile/workspace.sqlite").as_uri() + "?mode=ro", uri=True)) as db:
        state = json.loads(db.execute("SELECT record_json FROM app_update_state WHERE singleton=1").fetchone()[0])
        assert state["approval"] is None and state["update"]["stage"] == selection
        rows = db.execute("SELECT body FROM eval_evidence WHERE project_id=? AND evidence_key='trial/receipt'",
                          (project,)).fetchall()
        receipts = [json.loads(row[0]) for row in rows]
        assert len(receipts) == 8
        snapshots = {r["snapshot"] for r in receipts}
        assert len(snapshots) == 4 and len({r["proposalPreparation"] for r in receipts}) == 1
        for snapshot in snapshots:
            pair = [r for r in receipts if r["snapshot"] == snapshot]
            assert {r["build"]["role"] for r in pair} == {"baseline", "candidate"}
            assert len({r["checkId"] for r in pair}) == 1
        checks = {"completion", "file-name"}
        assert {r["checkId"] for r in receipts} == checks
        for check in checks:
            assert len({r["snapshot"] for r in receipts if r["checkId"] == check}) == 2
        assert len({r["measurementBinding"] for r in receipts}) == 1
        attempts = set()
        for receipt in receipts:
            build = receipt["build"]
            role = build["role"]
            assert receipt["passed"] is True and receipt["score"] == 1.0 and receipt["isolationVerified"]
            assert receipt["unavailable"] is None and receipt["verifiedSubject"]["name"] == "DevWorks"
            assert build["sourceCommit"] == commits[role]
            assert build["artifact"]["sha256"] == receipt["subjectRevision"]["content"] == images[role]
            assert build["stagedRelease"] == {"manifest": selection["manifest_digest"],
                "archive": selection["manifest"]["archive"]["sha256"], "executable": images["candidate"]}
            assert len(receipt["steps"]) == 2
            steps = [json.loads(db.execute("SELECT body FROM eval_evidence WHERE project_id=? AND run_id=? AND evidence_key=?",
                            (project, receipt["id"], "trial/step/" + step)).fetchone()[0]) for step in receipt["steps"]]
            assert [s["action"] for s in steps] == [{"describe":"process.execute"},{"answer":"example.txt"}]
            for s in steps:
                assert s["inference"]["model"] == "build-qualification-model"
                attempts.add(s["inference"]["attempt"])
            print("Signed desktop native receipt", json.dumps(receipt), flush=True)
        assert len(attempts) == 16
        summaries = db.execute("SELECT body_json FROM configuration_revisions WHERE namespace LIKE 'eval.proposal.%'").fetchall()
        reports = [report for row in summaries if "evidenceDigest" in (report := json.loads(row[0]))]
        assert len(reports) == 1
        report = reports[0]
        assert report["preparation"] == receipts[0]["proposalPreparation"]
        assert len(bytes.fromhex(report["evidenceDigest"])) == 32 and report["targetMetric"] == "quality"
        assert {metric["metric"] for metric in report["metrics"]} == checks | {"quality"}
        for metric in report["metrics"]:
            assert metric["label"] == "inconclusive", metric
            graded = "4" if metric["metric"] == "quality" else "2"
            for arm in ["baseline", "candidate"]:
                assert metric[arm + "Runs"] == 4 and metric[arm + "Rate"] == 1.0
                coverage = metric[arm + "Coverage"]
                assert coverage["graded"] == coverage["passed"] == graded
                assert coverage["eligible"] == "4"
        rows = db.execute("SELECT run_id, body FROM eval_evidence WHERE project_id=? AND evidence_key='manifest'",
                          (project,)).fetchall()
        pairs = []
        vote_attempts = set()
        for identifier, body in rows:
            manifest = json.loads(body)["run"]
            if manifest.get("proposal") != "trial-proposal":
                continue
            assert manifest["rubric"]["id"] == "quality"
            sample, = manifest["sample"]
            assert sample["source_blind"] is True
            pair = sample["outputs"]
            assert {output["arm"] for output in pair} == {"baseline", "candidate"}
            pairs.extend(output["id"] for output in pair)
            votes = db.execute(
                "SELECT body FROM eval_evidence WHERE project_id=? AND run_id=? AND evidence_key LIKE 'vote/0/%'",
                (project, identifier)).fetchall()
            assert len(votes) == 3
            for vote, in votes:
                recorded = json.loads(vote)
                assert recorded["blind"] and recorded["grader_error"] is None
                assert [result["verdict"] for result in recorded["judgments"]] == ["pass", "pass"]
                vote_attempts.add(recorded["attempt"])
        assert sorted(pairs) == sorted(receipt["id"] for receipt in receipts)
        assert len(vote_attempts) == 12
        print("DW-75 report used by the signed-stage approval", json.dumps(report), flush=True)


def run_desktop(image, root, mode, environment):
    run("dbus-run-session", "--", "xvfb-run", "-a", "-s", "-screen 0 1600x1200x24", "sh", "-c",
        'openbox >/dev/null 2>&1 & exec /usr/bin/python3 -I "$@"', "qualification-ui",  # dev-host: allow-path distro Python and X session output
        HERE / "signed_stage_ui.py", image, root, mode, env=environment, timeout=300)


def main():
    qualify["host_preflight"]()
    missing = [name for name in ["dbus-run-session", "xvfb-run", "xauth", "openbox", "xdotool",
                                  "gsettings", "openssl"] if not shutil.which(name)]
    if missing:
        raise RuntimeError("Missing native GUI or signing tools: " + ", ".join(missing))
    run("/usr/bin/python3", "-I", "-c", 'import gi; gi.require_version("Atspi","2.0"); from gi.repository import Atspi')  # dev-host: allow-path Ubuntu system introspection runtime
    subprocess.run(["git", "diff", "--quiet", "HEAD", "--"], check=True)
    current = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    assert current != BASE, "signed rollback needs a distinct predecessor"
    run("git", "merge-base", "--is-ancestor", BASE, current)
    target = Path(json.loads(subprocess.check_output(["cargo", "metadata", "--no-deps", "--locked",
                                                      "--format-version", "1"]))["target_directory"])
    with tempfile.TemporaryDirectory() as directory, ExitStack() as cleanup:
        root = Path(directory).resolve()
        public_key = root / "fixture-public.key"
        secret = root / "fixture-signing.pem"
        run("openssl", "genpkey", "-algorithm", "ed25519", "-out", secret)
        encoded = subprocess.check_output(["openssl", "pkey", "-in", secret, "-pubout", "-outform", "DER"])
        assert encoded[:-32].hex() == "302a300506032b6570032100"
        public_key.write_bytes(encoded[-32:])
        env = {**os.environ, "DEVWORKS_RELEASE_PUBLIC_KEYS": encoded[-32:].hex()}
        sources = {role: qualify["checkout"](root, role, commit, cleanup)
                   for role, commit in [("predecessor", BASE), ("candidate", current)]}
        predecessor_source = sources["predecessor"]
        predecessor_env = qualify["bundled_worker_env"](
            predecessor_source, target, root / "predecessor-worker",
            {**env, "DEVWORKS_RELEASE_BUILD": BASE},
        )
        predecessor_image = qualify["build_desktop"](
            predecessor_source, target, root / "predecessor", predecessor_env,
        )
        baseline_version = tomllib.loads((sources["candidate"] / "Cargo.toml").read_text())["workspace"]["package"]["version"]
        # The running baseline owns the forward evaluation. Build it from the reviewed source
        # before marking the candidate package, and keep the pinned predecessor for rollback.
        worker = root / "bundled-worker"
        baseline_env = qualify["bundled_worker_env"](
            sources["candidate"], target, worker, {**env, "DEVWORKS_RELEASE_BUILD": current},
        )
        baseline_image = qualify["build_desktop"](sources["candidate"], target, root / "baseline", baseline_env)
        marked, version = release_revision(sources["candidate"], baseline_version)
        commits = {"baseline": current, "candidate": marked}
        candidate_env = qualify["bundled_worker_env"](
            sources["candidate"], target, worker,
            {**env, "DEVWORKS_RELEASE_BUILD": marked},
        )
        images = {
            "baseline": baseline_image,
            "candidate": qualify["build_desktop"](sources["candidate"], target, root / "candidate",
                                                candidate_env),
        }
        assert images["baseline"] != images["candidate"]
        artifact_env = {**candidate_env, "DEVWORKS_STAGE_SETUP": str(root),
                        "DEVWORKS_STAGE_METADATA": str(root / "release.json")}
        def fixture(name, setup=root):
            run("cargo", "test", "--locked", "--target-dir", target, "-p", "devworks-desktop", "--test", "app_updates",
                "signed_stage::" + name, "--", "--exact", "--ignored", "--nocapture",
                env={**artifact_env, "DEVWORKS_STAGE_SETUP": str(setup)}, cwd=sources["candidate"])
        fixture("export_signed_build_release_metadata")
        release = json.loads((root / "release.json").read_text())
        assert release["build"] == marked and release["version"] == version and release["target"] == "x86_64-unknown-linux-gnu"
        (root / "profile/app-update-stages").mkdir(parents=True)
        selections = {mode: stage(root / "signed", root / "candidate", release, secret, mode == "replacement")
                      for mode in ["evaluate", "replacement"]}
        rollback = root / "rollback"
        stages = rollback / "profile/app-update-stages"
        stages.mkdir(parents=True)
        shutil.copy2(public_key, rollback / "fixture-public.key")
        prior_release = json.loads(subprocess.check_output([root / "predecessor", "--release-evidence"]))
        assert prior_release["build"] == BASE and prior_release["version"] == baseline_version
        assert prior_release["target"] == release["target"] and prior_release["migrations"] == release["migrations"]
        predecessor = stage(stages, root / "predecessor", prior_release, secret, False)
        staged = selections["evaluate"]
        shutil.copytree(root / "signed" / staged["manifest_digest"], stages / staged["manifest_digest"])
        (rollback / "installed.json").write_text(json.dumps(staged))
        (rollback / "selection.json").write_text(json.dumps(predecessor))
        secret.unlink()  # Seal every package before launching the desktop or any worker.
        temp = root / "desktop-tmp"
        temp.mkdir(mode=0o700)
        home = root / "home"
        installed = home / ".local/opt/devworks/devworks-desktop"
        installed.parent.mkdir(parents=True)
        shutil.copy2(root / "baseline", installed)
        assert digest(installed) == images["baseline"]
        runtime = root / "desktop-runtime"
        runtime.mkdir(mode=0o700)
        desktop_env = {"HOME": str(home), "PATH": "/usr/bin:/bin", "XDG_RUNTIME_DIR": str(runtime),
                       "TMPDIR": str(temp), "NO_AT_BRIDGE": "0", "LANG": "C.UTF-8",
                       "GSETTINGS_BACKEND": "dconf", "WGPU_BACKEND": "vulkan",
                       "NO_PROXY": "127.0.0.1,localhost", "HTTP_PROXY": "http://127.0.0.1:9",
                       "HTTPS_PROXY": "http://127.0.0.1:9"}
        server = ThreadingHTTPServer(("127.0.0.1", 0), Fixture)
        server.trial_requests, server.judge_requests, server.lock = [], [], threading.Lock()
        (root / "port").write_text(str(server.server_port))
        threading.Thread(target=server.serve_forever, daemon=True).start()
        cleanup.callback(server.server_close)
        cleanup.callback(server.shutdown)
        initial = selections["evaluate"]
        for mode, selection in selections.items():
            commitment = selection["manifest_digest"]
            (root / "signed" / commitment).rename(root / "profile/app-update-stages" / commitment)
            (root / "selection.json").write_text(json.dumps(selection))
            fixture("seed_signed_desktop_stage")
            run_desktop(installed, root, mode, desktop_env)
            assert digest(installed) == images["baseline"]
            assert len(server.trial_requests) == 16 and len(server.judge_requests) == 15
            if mode == "evaluate":
                check_receipts(root, images, commits, selection)
            else:
                assert initial["manifest_digest"] != selection["manifest_digest"]
                assert initial["manifest"]["files"][-1] == selection["manifest"]["files"][-1]
                with closing(sqlite3.connect((root / "profile/workspace.sqlite").as_uri()+"?mode=ro",uri=True)) as db:
                    assert json.loads(db.execute("SELECT record_json FROM app_update_state WHERE singleton=1").fetchone()[0])["approval"] is None

        rollback_home = rollback / "home"
        rollback_image = rollback_home / ".local/opt/devworks/devworks-desktop"
        rollback_image.parent.mkdir(parents=True)
        shutil.copy2(root / "candidate", rollback_image)
        assert digest(rollback_image) == images["candidate"]
        fixture("seed_signed_rollback", rollback)
        run_desktop(rollback_image, rollback, "rollback", {**desktop_env, "HOME": str(rollback_home)})
        assert digest(rollback_image) == predecessor_image
        assert len(server.trial_requests) == 16 and len(server.judge_requests) == 15
        with closing(sqlite3.connect((rollback / "profile/workspace.sqlite").as_uri() + "?mode=ro", uri=True)) as db:
            preserved = (rollback / "preserved-project-id").read_text()
            assert db.execute("SELECT title FROM projects WHERE id=?", (preserved,)).fetchone() == (
                "Project created after adoption",
            )
            state = json.loads(db.execute("SELECT record_json FROM app_update_state WHERE singleton=1").fetchone()[0])
            assert state["approval"] is None and state["last"]["state"] == "ObservedComplete", state
            assert state["last"]["digest"] == predecessor_image, state
        print("The normal signed rollback restarted the exact predecessor and retained the later project.", flush=True)


if __name__ == "__main__":
    if sys.argv[1:]:
        raise SystemExit("signed_stage.py accepts no arguments")
    main()
