"""Build and test two reviewed development sources on their native Linux host."""
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tempfile


BASELINE = "4db3c6af50a6c6fa6a4f0d48ea07218f6db366c0"


def main():
    if platform.system() != "Linux" or platform.machine() != "x86_64" or os.getuid() == 0:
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
        subprocess.run(["git", "-c", "core.hooksPath=" + os.devnull, "worktree", "add",
                        "--quiet", "--detach", str(checkout), BASELINE], check=True)
        try:
            for role, source, commit in [("baseline", checkout, BASELINE),
                                         ("candidate", Path.cwd(), current)]:
                subprocess.run(["cargo", "build", "-p", "devworks-desktop", "--locked",
                                "--target-dir", target], cwd=source, check=True)
                shutil.copyfile(target / "debug/devworks-desktop", root / role)
                (root / (role + ".commit")).write_text(commit)
            subprocess.run(["cargo", "test", "--locked", "-p", "devworks-engine",
                            "--test", "providers",
                            "build_trials::native_build_pair_runs_through_trial_and_comparison_owners",
                            "--", "--exact", "--ignored", "--nocapture"], check=True,
                           env={**os.environ, "DEVWORKS_TRIAL_QUALIFICATION": str(root)})
        finally:
            subprocess.run(["git", "worktree", "remove", "--force", str(checkout)], check=True)


if __name__ == "__main__":
    main()
