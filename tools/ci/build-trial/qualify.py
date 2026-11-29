"""Build and test two reviewed development sources on their native Linux host."""
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tempfile
import sys


BASELINE = "4db3c6af50a6c6fa6a4f0d48ea07218f6db366c0"


def exercise_session(source, target, session_root, common_test):
    test = source / "crates/devworks-desktop/tests/production_build_identity.rs"
    if test != common_test:
        # This same test driver observes both products. All production sources stay exact.
        if test.exists() and test.read_bytes() != common_test.read_bytes():
            raise RuntimeError("incompatible baseline session qualification driver")
        if not test.exists():
            shutil.copyfile(common_test, test)
    arguments = ["cargo", "test", "--no-run", "--locked", "-p", "devworks-desktop",
                 "--test", "production_build_identity", "--target-dir", target,
                 "--message-format=json-render-diagnostics"]
    output = subprocess.check_output(arguments, cwd=source, text=True)
    executables = [record["executable"] for line in output.splitlines()
                   if (record := json.loads(line)).get("target", {}).get("name") == "production_build_identity"
                   and record.get("executable")]
    if len(executables) != 1:
        raise RuntimeError("missing native desktop session test")
    binary = Path(executables[0])
    with binary.open("rb") as stream:
        digest = hashlib.sha256()
        while chunk := stream.read(1024**2):
            digest.update(chunk)
    # Only this fixed, source-built native test driver is executed outside the trial sandbox.
    subprocess.run([binary, "ordinary_session_records_the_effective_process_on_resume",
                    "--ignored", "--exact", "--nocapture"], check=True,
                   env={**os.environ, "DEVWORKS_TRIAL_TEST_IMAGE_SHA256": digest.hexdigest(),
                        "DEVWORKS_TRIAL_SESSION_QUALIFICATION": str(session_root)})


def main():
    sessions_only = sys.argv[1:] == ["--sessions-only"]
    if sys.argv[1:] and not sessions_only:
        raise RuntimeError("unrecognized qualification mode")
    if not sessions_only and (platform.system() != "Linux" or platform.machine() != "x86_64" or os.getuid() == 0):
        raise RuntimeError("qualification requires unprivileged native Ubuntu x86-64")
    current = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    subprocess.run(["git", "diff", "--quiet", "HEAD", "--"], check=True)
    subprocess.run(["git", "merge-base", "--is-ancestor", BASELINE, current], check=True)
    metadata = json.loads(subprocess.check_output(["cargo", "metadata", "--no-deps", "--locked",
                                                  "--format-version", "1"]))
    target = Path(metadata["target_directory"])
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        checkout = root / "baseline-source"
        session = root / "disposable-session"
        session.mkdir()
        common_test = Path.cwd() / "crates/devworks-desktop/tests/production_build_identity.rs"
        subprocess.run(["git", "-c", "core.hooksPath=" + os.devnull, "worktree", "add",
                        "--quiet", "--detach", str(checkout), BASELINE], check=True)
        try:
            for role, source, commit in [("baseline", checkout, BASELINE),
                                         ("candidate", Path.cwd(), current)]:
                exercise_session(source,target,session,common_test)
                if sessions_only:
                    continue
                subprocess.run(["cargo", "build", "-p", "devworks-desktop", "--locked",
                                "--target-dir", target], cwd=source, check=True)
                shutil.copyfile(target / "debug/devworks-desktop", root / role)
                (root / (role + ".commit")).write_text(commit)
            if sessions_only:
                return
            subprocess.run(["cargo", "test", "--locked", "-p", "devworks-engine",
                            "--test", "providers",
                            "build_trials::native_build_pair_runs_through_trial_and_comparison_owners",
                            "--", "--exact", "--ignored", "--nocapture"], check=True,
                           env={**os.environ, "DEVWORKS_TRIAL_QUALIFICATION": str(root)})
        finally:
            subprocess.run(["git", "worktree", "remove", "--force", str(checkout)], check=True)


if __name__ == "__main__":
    main()
