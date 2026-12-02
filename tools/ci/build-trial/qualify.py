"""Build and test two reviewed development sources on their native Linux host."""
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
from contextlib import ExitStack
import subprocess
import tempfile
import sys


BASELINE = "4db3c6af50a6c6fa6a4f0d48ea07218f6db366c0"
# The original worker baseline assigned eval migrations before the F12 catalogue.
# Session restart requires the reviewed baseline whose on-disk catalogue can migrate.
SESSION_BASELINE = "968a81a5d83804c6270093272b3914c6cc3c7f46"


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


def host_preflight():
    # Fast, benign architecture and process probe before either complete application build.
    # The application-specific dependency mounts are still qualified again at each actual launch.
    import struct
    adapter = Path("crates/devworks-adapters/src/build_trial")
    if platform.system() != "Linux" or platform.machine() != "x86_64" or os.getuid() == 0:
        raise RuntimeError("native preflight requires unprivileged Linux x86-64")
    subprocess.run(["/usr/bin/bwrap", "--version"], check=True)  # dev-host: allow-path system sandbox utility
    print("Ubuntu runtime packages", subprocess.check_output(
        ["dpkg-query", "-W", "-f=${Package}=${Version} ", "apparmor", "bubblewrap", "libc6", "libseccomp2"],
        text=True), flush=True)
    for key in ["kernel/apparmor_restrict_unprivileged_userns", "user/max_user_namespaces"]:
        value = Path("/proc/sys", key)  # dev-host: allow-path read-only Linux kernel capability metadata
        if value.exists():
            print(key, value.read_text().strip(), flush=True)
    with tempfile.TemporaryDirectory() as scratch:
        compiled = []
        for name, flags in [("static-canary", ["-static"]), ("dynamic-canary", [])]:
            binary = Path(scratch, name)
            subprocess.run(["cc", "-Os", *flags, adapter / "canary.c", "-o", binary], check=True)
            compiled.append(binary.read_bytes())
        failures = []
        for name, probe in zip(["static", "dynamic"], compiled):
            payload = b"".join(struct.pack(">Q", len(image)) + hashlib.sha256(image).digest() + image
                               for image in [compiled[0], probe])
            # Each probe exercises only the two compiled canaries and the production launcher.
            print(f"Checking the {name} native canary", flush=True)
            result = subprocess.run(["/usr/bin/python3", "-I", "-S", "-B", adapter / "linux_helper.py", "--host-preflight"],
                                    input=payload, stdout=subprocess.PIPE, timeout=60)
            if result.returncode or len(result.stdout) < 4:
                failures.append(name)
                continue
            size, = struct.unpack(">I", result.stdout[:4])
            proof = json.loads(result.stdout[4:4 + size])
            if (proof["executable"] != hashlib.sha256(probe).hexdigest()
                    or result.stdout[4 + size:] != b"isolated"):
                failures.append(name)
            else:
                print(f"Passed the {name} native canary", proof, flush=True)
        if failures:
            raise RuntimeError("native host failed preflight: " + ", ".join(failures))


def checkout(root, role, commit, cleanup):
    source = root / (role + "-source")
    subprocess.run(["git", "-c", "core.hooksPath=" + os.devnull, "worktree", "add",
                    "--quiet", "--detach", str(source), commit], check=True)
    cleanup.callback(subprocess.run, ["git", "worktree", "remove", "--force", str(source)], check=True)
    return source


def build_desktop(source, target, image, env):
    subprocess.run(["cargo", "build", "-p", "devworks-desktop", "--locked",
                    "--target-dir", target], cwd=source, env=env, check=True)
    shutil.copy2(target / "debug/devworks-desktop", image)
    with image.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=source, text=True).strip()
    print(json.dumps({"role": image.name, "source": commit, "bytes": image.stat().st_size,
                      "sha256": digest}), flush=True)
    return digest


def bundled_worker_env(source, target, worker, env):
    subprocess.run(["cargo", "build", "--locked", "-p", "devworks-engine",
                    "--bin", "devworks-trial-worker", "--target-dir", target],
                   cwd=source, env=env, check=True)
    shutil.copy2(target / "debug/devworks-trial-worker", worker)
    return {**env, "DEVWORKS_BUNDLED_MANAGED_WORKER": str(worker)}


def main():
    if sys.argv[1:] == ["--host-preflight"]:
        host_preflight()
        return
    sessions_only = sys.argv[1:] == ["--sessions-only"]
    if sys.argv[1:] and not sessions_only:
        raise RuntimeError("unrecognized qualification mode")
    if not sessions_only and (platform.system() != "Linux" or platform.machine() != "x86_64" or os.getuid() == 0):
        raise RuntimeError("qualification requires unprivileged native Ubuntu x86-64")
    current = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    subprocess.run(["git", "diff", "--quiet", "HEAD", "--"], check=True)
    for baseline in (BASELINE, SESSION_BASELINE):
        subprocess.run(["git", "merge-base", "--is-ancestor", baseline, current], check=True)
    metadata = json.loads(subprocess.check_output(["cargo", "metadata", "--no-deps", "--locked",
                                                  "--format-version", "1"]))
    target = Path(metadata["target_directory"])
    with tempfile.TemporaryDirectory() as directory, ExitStack() as cleanup:
        root = Path(directory)
        session = root / "disposable-session"
        session.mkdir()
        common_test = Path.cwd() / "crates/devworks-desktop/tests/production_build_identity.rs"
        sources = []
        for role, commit in [("baseline", BASELINE), ("candidate", current)]:
            source = checkout(root, role, commit, cleanup)
            sources.append(source)
            if not sessions_only:
                env = os.environ.copy()
                if role == "candidate":
                    worker = root / "bundled-worker"
                    candidate_env = bundled_worker_env(
                        source, target, worker, {**env, "DEVWORKS_RELEASE_BUILD": commit}
                    )
                    env = candidate_env
                image = root / role
                build_desktop(source, target, image, env)
                if role == "candidate" and worker.read_bytes() not in image.read_bytes():
                    raise RuntimeError("the exact qualified worker is missing from the desktop")
                (root / (role + ".commit")).write_text(commit)
        if not sessions_only:
            qualification = {**os.environ, "DEVWORKS_TRIAL_QUALIFICATION": str(root)}
            subprocess.run(["cargo", "test", "--locked", "-p", "devworks-desktop", "--lib",
                            "host::production_host_composes_managed_assignments_with_the_running_image",
                            "--", "--exact", "--nocapture"], check=True, cwd=sources[1],
                           env=candidate_env)
            subprocess.run(["cargo", "test", "--locked", "-p", "devworks-engine",
                            "--test", "providers",
                            "build_trials::native_build_pair_runs_through_trial_and_comparison_owners",
                            "--", "--exact", "--ignored", "--nocapture"], check=True, cwd=sources[1],
                           env=qualification)
            managed = subprocess.run(
                ["cargo", "test", "--locked", "-p", "devworks-engine",
                 "--features", "test-support", "--test", "runs",
                 "managed_effects::managed_pair::native_managed_policy_pair_reaches_the_current_settings_approval",
                 "--", "--exact", "--ignored", "--nocapture"],
                check=False, cwd=sources[1], env=qualification, stdout=subprocess.PIPE, text=True)
            print(managed.stdout, end="", flush=True)
            managed.check_returncode()
            if "native managed primary and delegated pairs reached settings approval" not in managed.stdout:
                raise RuntimeError("native managed policy test did not execute")
        session_baseline = checkout(root, "session-baseline", SESSION_BASELINE, cleanup)
        for source in (session_baseline, sources[1]):
            exercise_session(source, target, session, common_test)


if __name__ == "__main__":
    main()
