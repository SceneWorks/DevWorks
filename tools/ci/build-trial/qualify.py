"""Qualify the Linux boundary with the benign canary and this checkout's desktop binary.

Run only in the disposable CI job. This probe cannot register a production backend,
authorize an image, submit a receipt or install a build. No candidate-chosen command,
library, profile, grader or repository is passed into the new namespace.
"""
import ctypes
import ctypes.util
import errno
import fcntl
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import resource
import selectors
import struct
import subprocess
import sys
import tempfile
import time


# First compatible development source. Never substitute a rebuild for a released image.
BASELINE_SOURCE = "e9a1c827edd5858ea61892f1fcaaaa7398e0b279"
WORKER = "--devworks-build-trial-worker-v1"
BWRAP = "/usr/bin/bwrap"  # dev-host: allow-path system-provided Linux sandbox tool
LIBRARIES = Path("/usr/lib").resolve()  # dev-host: allow-path system Linux libraries
MAX_IMAGE = 2 * 1024**3
MAX_FRAME = 1024**2
# This single-threaded worker uses only stdio and memory after the ELF loader starts.
# New kernel or libc requirements fail closed. No sockets, processes, signals to
# other processes, keyrings, devices, mounts, namespaces or descriptor passing.
SYSCALLS = """
access arch_prctl brk clock_gettime close execve exit exit_group faccessat faccessat2
fcntl fstat futex getcwd getegid geteuid getgid getpid getppid getrandom gettid getuid
lseek madvise mmap mprotect mremap munmap newfstatat openat poll ppoll pread64
read readlink readlinkat restart_syscall rseq rt_sigaction rt_sigprocmask rt_sigreturn
sched_getaffinity set_robust_list set_tid_address sigaltstack statx write writev
""".split()


def sealed(name, source, expected):
    """Copy once, seal against all changes, hash, and give bwrap this exact descriptor."""
    fd = os.memfd_create(name, os.MFD_ALLOW_SEALING | os.MFD_CLOEXEC)
    file = os.fdopen(fd, "w+b")
    with source.open("rb") as stream:
        count = 0
        while chunk := stream.read(1024**2):
            count += len(chunk)
            if count > MAX_IMAGE:
                file.close()
                raise ValueError("build image exceeds qualification limit")
            file.write(chunk)
    file.flush()
    fcntl.fcntl(fd, fcntl.F_ADD_SEALS, fcntl.F_SEAL_SEAL | fcntl.F_SEAL_WRITE |
                fcntl.F_SEAL_SHRINK | fcntl.F_SEAL_GROW)
    file.seek(0)
    if hashlib.file_digest(file, "sha256").hexdigest() != expected:
        file.close()
        raise ValueError("opened build differs from the expected SHA-256")
    file.seek(0)
    return file


def syscall_filter():
    lib = ctypes.CDLL(ctypes.util.find_library("seccomp") or "libseccomp.so.2")
    lib.seccomp_init.argtypes = [ctypes.c_uint32]
    lib.seccomp_init.restype = ctypes.c_void_p
    lib.seccomp_syscall_resolve_name.argtypes = [ctypes.c_char_p]
    lib.seccomp_rule_add.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.c_int, ctypes.c_uint]
    lib.seccomp_export_bpf.argtypes = [ctypes.c_void_p, ctypes.c_int]
    lib.seccomp_release.argtypes = [ctypes.c_void_p]
    ctx = lib.seccomp_init(0x00050000 | errno.EPERM)
    if not ctx:
        raise RuntimeError("seccomp filter unavailable")
    file = tempfile.TemporaryFile()
    try:
        for name in SYSCALLS:
            nr = lib.seccomp_syscall_resolve_name(name.encode("ascii"))
            if nr >= 0 and lib.seccomp_rule_add(ctx, 0x7fff0000, nr, 0):
                raise RuntimeError("cannot add seccomp rule")
        if lib.seccomp_export_bpf(ctx, file.fileno()):
            raise RuntimeError("cannot export seccomp filter")
        file.seek(0)
        return file
    finally:
        lib.seccomp_release(ctx)


def approved_libraries():
    # Map only the exact ELF runtime dependencies of this CI-built image, without
    # executing it. The Ubuntu x86-64 target has one system multiarch library root.
    base = LIBRARIES / "x86_64-linux-gnu"
    return base.resolve(strict=True)


def runtime_files(image):
    base = approved_libraries()
    loader = "/lib64/ld-linux-x86-64.so.2"  # dev-host: allow-path Ubuntu x86-64 ELF interpreter
    def readelf(flag, path):
        return subprocess.check_output(["/usr/bin/readelf", flag, str(path)], text=True,
                                       pass_fds=(image.fileno(),), timeout=15,
                                       env={"LC_ALL": "C"})
    sealed_path = f"/proc/self/fd/{image.fileno()}"  # dev-host: allow-path kernel reference to sealed image
    headers = readelf("-lW", sealed_path)
    names = re.findall(r"Requesting program interpreter: ([^\]]+)", headers)
    if names and names != [loader]:
        raise ValueError("unsupported ELF interpreter")
    libraries = {}
    todo = [sealed_path]
    if names:
        libraries[loader] = (base / Path(loader).name).resolve(strict=True)
    while todo:
        current = todo.pop()
        for name in re.findall(r"\(NEEDED\).*?\[([^\]]+)\]", readelf("-dW", current)):
            if not re.fullmatch(r"lib[A-Za-z0-9_+.\-]+\.so(?:\.[0-9]+)*", name):
                raise ValueError("unsupported runtime library")
            dest = f"/lib/x86_64-linux-gnu/{name}"  # dev-host: allow-path sandbox loader search directory
            if dest in libraries:
                continue
            lib = (base / name).resolve(strict=True)
            if lib.parent != base or not lib.is_file() or lib.stat().st_uid != 0 or lib.stat().st_mode & 0o022:
                raise ValueError("untrusted system runtime library")
            libraries[dest] = lib
            todo.append(lib)
            if len(libraries) > 128:
                raise ValueError("too many runtime library dependencies")
    return libraries


def limits():
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    resource.setrlimit(resource.RLIMIT_CPU, (10, 10))
    resource.setrlimit(resource.RLIMIT_AS, (4 * 1024**3, 4 * 1024**3))
    resource.setrlimit(resource.RLIMIT_FSIZE, (MAX_IMAGE, MAX_IMAGE))


def execute(image, public, input_bytes, max_output, *, timeout=25, cancel_on=None):
    with syscall_filter() as policy:
        command = [BWRAP, "--die-with-parent", "--new-session", "--unshare-user",
                   "--disable-userns", "--unshare-ipc", "--unshare-net", "--unshare-pid",
                   "--unshare-uts", "--cap-drop", "ALL", "--clearenv", "--chdir", "/",
                   "--perms", "0555", "--ro-bind-data", str(image.fileno()), "/worker",
                   "--perms", "0444", "--ro-bind-data", str(public.fileno()), "/public"]
        for dest, src in runtime_files(image).items():
            command += ["--ro-bind", str(src), dest]
        command += ["--remount-ro", "/", "--seccomp", str(policy.fileno()), "--", "/worker", WORKER]
        # Use a pipe for stdout; never give the child a writable host file or a socket.
        child = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                 stderr=subprocess.DEVNULL, env={}, close_fds=True,
                                 pass_fds=(image.fileno(), public.fileno(), policy.fileno()),
                                 start_new_session=True, preexec_fn=limits)
        output = bytearray()
        try:
            # The scripted fixture fits in the Linux pipe's atomic write bound.
            if len(input_bytes) > 4096:
                raise ValueError("scripted fixture input too large")
            child.stdin.write(input_bytes)
            child.stdin.close()
            deadline = time.monotonic() + timeout
            with selectors.DefaultSelector() as selector:
                selector.register(child.stdout, selectors.EVENT_READ)
                while True:
                    left = deadline - time.monotonic()
                    if left <= 0 or not selector.select(left):
                        raise TimeoutError("trial worker timed out")
                    chunk = os.read(child.stdout.fileno(), 65536)
                    if not chunk:
                        break
                    output.extend(chunk)
                    if len(output) > max_output:
                        raise ValueError("trial worker exceeded its output bound")
                    if cancel_on is not None and output == cancel_on:
                        child.kill()
                        child.wait(timeout=3)
                        # A surviving worker with its output descriptor would keep this pipe open.
                        if not selector.select(3) or os.read(child.stdout.fileno(), 1):
                            raise RuntimeError("cancelled worker failed teardown")
                        return bytes(output)
            if child.wait(timeout=max(0.01, deadline - time.monotonic())) != 0:
                raise RuntimeError("native confinement or worker unavailable")
        finally:
            if child.poll() is None:
                child.kill()
            child.wait()
            child.stdin.close()
            child.stdout.close()
        return bytes(output)


def frame(value):
    data = json.dumps(value, separators=(",", ":")).encode()
    return struct.pack(">I", len(data)) + data


def frames(data):
    result = []
    while data:
        if len(data) < 4:
            raise ValueError("truncated worker frame")
        size, = struct.unpack(">I", data[:4])
        if not 0 < size <= MAX_FRAME or len(data) < 4 + size:
            raise ValueError("invalid worker frame size")
        result.append(json.loads(data[4:4+size]))
        data = data[4+size:]
    return result


def sha(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def run_arm(image, source, image_digest, root):
    # Real per-arm disposable checkout and empty profile, both owned by the outer runner.
    # The worker receives only the public projection. Grading happens after its exit.
    profile = root / "profile"
    repo = root / "repository"
    profile.mkdir(parents=True)
    repo.mkdir()
    git_env = {"HOME": str(profile), "XDG_CONFIG_HOME": str(profile), "GIT_CONFIG_NOSYSTEM": "1",
               "GIT_CONFIG_GLOBAL": os.devnull, "GIT_TERMINAL_PROMPT": "0", "PATH": os.defpath}
    subprocess.run(["git", "init", "--quiet", "--template=", "--initial-branch=main", str(repo)],
                   check=True, env=git_env)
    fixture = b"fixture with one tracked public file"
    (repo / "a.txt").write_bytes(fixture)
    subprocess.run(["git", "-C", str(repo), "add", "--", "a.txt"], check=True, env=git_env)
    tree = subprocess.check_output(["git", "-C", str(repo), "write-tree"], env=git_env, text=True).strip()
    names = subprocess.check_output(["git", "-C", str(repo), "ls-files"], env=git_env, text=True).splitlines()
    start = {"kind": "start", "scenario": {"task": "List public files", "files": names,
             "newPaths": [], "readOnly": True}}
    data = frame(start) + frame({"kind": "providerReply", "text": '{"answer":"a.txt"}'}) + frame({"kind": "finish"})
    with (repo / "a.txt").open("rb") as public:
        messages = frames(execute(image, public, data, 65536))
    if len(messages) != 3 or messages[0] != {"kind": "ready", "protocol": 1}:
        raise RuntimeError("incompatible worker")
    if messages[1].get("kind") != "generate" or messages[1].get("turn") != 1:
        raise RuntimeError("missing actual generation request")
    task = json.loads(messages[1]["prompt"])["scenario"]["task"]
    if task != start["scenario"]["task"] or messages[2] != {"kind": "action", "turn": 1, "action": {"answer": "a.txt"}}:
        raise RuntimeError("worker's observed prompt or action did not match the public fixture")
    return {"sourceCommit": source, "sha256": image_digest, "workerProtocol": 1,
            "fixtureTree": tree, "observedAction": messages[2], "scriptedRequestCount": 1}


def main():
    if sys.platform != "linux" or platform.machine() != "x86_64" or os.getuid() == 0:
        raise RuntimeError("native Ubuntu x86-64 unprivileged qualification required")
    if not Path(BWRAP).is_file():
        raise RuntimeError("Bubblewrap unavailable")
    metadata = json.loads(subprocess.check_output(["cargo", "metadata", "--no-deps",
                                                  "--format-version", "1", "--locked"]))
    subprocess.run(["cargo", "build", "-p", "devworks-desktop", "--locked"], check=True)
    desktop = Path(metadata["target_directory"]) / "debug/devworks-desktop"
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    if subprocess.run(["git", "diff", "--quiet", "HEAD", "--"]).returncode:
        raise RuntimeError("qualification requires the unmodified CI checkout")
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        canary = root / "canary"
        subprocess.run(["cc", "-static", "-O2", str(Path(__file__).with_name("canary.c")),
                        "-o", canary], check=True, timeout=30)
        private = root / "private"
        private.write_bytes(b"disposable private CI canary")
        public = root / "public"
        public.write_bytes(b"public CI fixture")
        public.chmod(0o444)
        os.environ["DW_TRIAL_PRIVATE_CANARY"] = "disposable"
        with private.open("rb") as secret, public.open("rb") as public_fd:
            os.dup2(secret.fileno(), 80, inheritable=True)
            try:
                with sealed("canary", canary, sha(canary)) as image:
                    if execute(image, public_fd, b"", 8) != b"isolated":
                        raise RuntimeError("sandbox canary did not verify")
                    wait_control = root / "wait-control"
                    wait_control.write_bytes(b"wait")
                    image.seek(0)
                    with wait_control.open("rb") as control:
                        if execute(image, control, b"", 7, cancel_on=b"waiting") != b"waiting":
                            raise RuntimeError("cancellation canary unavailable")
                results = []
                digest = sha(desktop)
                with sealed("candidate", desktop, digest) as image:
                    results.append(run_arm(image, revision, digest, root / "candidate"))
                # Check out only the reviewed first compatible source, already present in this
                # branch's history. A shallow clone or missing revision cannot qualify a pair.
                subprocess.run(["git", "merge-base", "--is-ancestor", BASELINE_SOURCE, revision], check=True)
                baseline = root / "baseline-source"
                subprocess.run(["git", "-c", "core.hooksPath=" + os.devnull, "worktree", "add",
                                "--quiet", "--detach", str(baseline), BASELINE_SOURCE], check=True)
                try:
                    subprocess.run(["cargo", "build", "-p", "devworks-desktop", "--locked",
                                    "--target-dir", metadata["target_directory"]], cwd=baseline, check=True)
                    baseline_digest = sha(desktop)
                    if baseline_digest == digest:
                        raise RuntimeError("baseline and candidate resolved to the same executable")
                    with sealed("baseline", desktop, baseline_digest) as image:
                        results.append(run_arm(image, BASELINE_SOURCE, baseline_digest, root / "baseline"))
                finally:
                    subprocess.run(["git", "worktree", "remove", "--force", str(baseline)], check=True)
                if results[0]["fixtureTree"] != results[1]["fixtureTree"]:
                    raise RuntimeError("the two arms observed different fixture trees")
                print(json.dumps({"candidate": results[0], "baseline": results[1],
                                  "scope": "two developer-built workers and benign confinement canaries"}))
            finally:
                os.close(80)


if __name__ == "__main__":
    main()
