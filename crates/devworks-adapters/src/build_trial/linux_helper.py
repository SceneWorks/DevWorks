"""Trusted Linux process owner embedded in the native adapter. The fixed interpreter,
kernel sandbox utility and system runtime files come from the host installation.
The child receives an empty environment, a read-only mount namespace and two pipes.
"""
import ctypes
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


class ArgumentComparison(ctypes.Structure):
    _fields_ = [("argument", ctypes.c_uint), ("comparison", ctypes.c_int),
                ("value", ctypes.c_uint64), ("masked_value", ctypes.c_uint64)]


def allow_init_wait(lib, ctx):
    # Bubblewrap's isolated PID 1 installs the filter, then calls wait(&status).
    # On x86-64 glibc this is wait4((pid_t)-1, status, 0, NULL). The worker cannot
    # create children and this syscall can never select a task outside its PID namespace.
    equal, masked_equal = 4, 7  # libseccomp enum scmp_compare
    conditions = (ArgumentComparison * 3)(
        ArgumentComparison(0, masked_equal, 0xffffffff, 0xffffffff),
        ArgumentComparison(2, equal, 0, 0),
        ArgumentComparison(3, equal, 0, 0))
    lib.seccomp_rule_add_array.argtypes = [
        ctypes.c_void_p, ctypes.c_uint32, ctypes.c_int, ctypes.c_uint,
        ctypes.POINTER(ArgumentComparison)]
    nr = lib.seccomp_syscall_resolve_name(b"wait4")
    if nr < 0 or lib.seccomp_rule_add_array(ctx, 0x7fff0000, nr, len(conditions), conditions):
        raise RuntimeError("cannot authorize the namespace init wait")


def syscall_filter():
    lib = ctypes.CDLL("libseccomp.so.2")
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
        allow_init_wait(lib, ctx)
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


ELF_LOADER = "/lib64/ld-linux-x86-64.so.2"  # dev-host: allow-path Ubuntu x86-64 ELF interpreter


def library_destination(name, interpreter):
    # Ubuntu libc.so.6 declares the already-authorized interpreter as DT_NEEDED.
    # Its exact soname is the only non-lib* name allowed from the system library directory.
    loader = interpreter == ELF_LOADER and name == Path(ELF_LOADER).name
    if not loader and not re.fullmatch(r"lib[A-Za-z0-9_+.\-]+\.so(?:\.[0-9]+)*", name):
        raise ValueError("unsupported runtime library")
    return f"/lib/x86_64-linux-gnu/{name}"  # dev-host: allow-path sandbox loader search directory


def runtime_files(image):
    base = approved_libraries()
    def readelf(flag, path):
        return subprocess.check_output(["/usr/bin/readelf", flag, str(path)], text=True,
                                       pass_fds=(image.fileno(),), timeout=15,
                                       env={"LC_ALL": "C"})
    sealed_path = f"/proc/self/fd/{image.fileno()}"  # dev-host: allow-path kernel reference to sealed image
    headers = readelf("-lW", sealed_path)
    names = re.findall(r"Requesting program interpreter: ([^\]]+)", headers)
    if names and names != [ELF_LOADER]:
        raise ValueError("unsupported ELF interpreter")
    def trusted_library(name):
        path = (base / name).resolve(strict=True)
        if path.parent != base or not path.is_file() or path.stat().st_uid != 0 or path.stat().st_mode & 0o022:
            raise ValueError("untrusted system runtime library")
        return path

    interpreter = names[0] if names else None
    libraries = {}
    todo = [sealed_path]
    if interpreter:
        libraries[interpreter] = trusted_library(Path(interpreter).name)
    while todo:
        current = todo.pop()
        for name in re.findall(r"\(NEEDED\).*?\[([^\]]+)\]", readelf("-dW", current)):
            dest = library_destination(name, interpreter)
            if dest in libraries:
                continue
            lib = trusted_library(name)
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


def sandbox_command(image, public, policy, libraries):
    command = [BWRAP, "--die-with-parent", "--new-session", "--unshare-user",
               "--disable-userns", "--unshare-ipc", "--unshare-net", "--unshare-pid",
               "--unshare-uts", "--cap-drop", "ALL", "--clearenv", "--chdir", "/",
               "--perms", "0555", "--ro-bind-data", str(image.fileno()), "/worker",
               "--perms", "0444", "--ro-bind-data", str(public.fileno()), "/public"]
    for dest, src in libraries.items():
        command += ["--ro-bind", str(src), dest]
    command += ["--remount-ro", "/", "--seccomp", str(policy.fileno()), "--", "/worker", WORKER]
    return command


def execute(image, public, input_bytes, max_output, *, timeout=25, cancel_on=None, libraries=None):
    with syscall_filter() as policy:
        command = sandbox_command(image, public, policy, libraries if libraries is not None else runtime_files(image))
        # Use a pipe for stdout; never give the child a writable host file or a socket.
        child = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                 stderr=None if sys.argv[1:] == ["--host-preflight"] else subprocess.DEVNULL,
                                 env={}, close_fds=True,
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
            status = child.wait(timeout=max(0.01, deadline - time.monotonic()))
            if status != 0:
                raise RuntimeError(f"trusted native isolation probe exited {status}")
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


def read_exact(length):
    data = bytearray()
    while len(data) < length:
        chunk = sys.stdin.buffer.read(min(65536, length - len(data)))
        if not chunk:
            raise ValueError("missing launcher input")
        data.extend(chunk)
    return bytes(data)


def read_sealed(name, bound):
    length, = struct.unpack(">Q", read_exact(8))
    if not 0 < length <= bound:
        raise ValueError("invalid launcher input length")
    expected = read_exact(32)
    file = os.fdopen(os.memfd_create(name, os.MFD_ALLOW_SEALING | os.MFD_CLOEXEC), "w+b")
    remaining = length
    while remaining:
        chunk = read_exact(min(65536, remaining))
        file.write(chunk)
        remaining -= len(chunk)
    file.flush()
    fcntl.fcntl(file, fcntl.F_ADD_SEALS, fcntl.F_SEAL_SEAL | fcntl.F_SEAL_WRITE |
                fcntl.F_SEAL_SHRINK | fcntl.F_SEAL_GROW)
    file.seek(0)
    if hashlib.file_digest(file, "sha256").digest() != expected:
        raise ValueError("sealed image mismatch")
    file.seek(0)
    return file, expected.hex()


def control(data):
    file = os.fdopen(os.memfd_create("public-control", os.MFD_CLOEXEC), "w+b")
    file.write(data)
    file.flush()
    file.seek(0)
    return file


def file_digest(path):
    with Path(path).open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def start_worker():
    if sys.platform != "linux" or platform.machine() != "x86_64" or os.getuid() == 0:
        raise RuntimeError("unsupported Linux build-trial host")
    # Close every unrelated descriptor inherited from the desktop before opening controlled inputs.
    os.closerange(3, os.sysconf("SC_OPEN_MAX"))
    os.umask(0o077)
    canary, canary_digest = read_sealed("trusted-canary", 8*1024**2)
    image, image_digest = read_sealed("authorized-build", MAX_IMAGE)
    libraries = runtime_files(image)
    # The canary gets exactly the same dependency mounts and policy as the actual worker.
    # Give the actual launcher an inheritable harmless descriptor and environment
    # marker. Probing absent values without first defining them tests nothing.
    if not os.access("/etc/passwd", os.R_OK):  # dev-host: allow-path public host system file for the absence probe
        raise RuntimeError("host filesystem control unavailable")
    with control(b"private fixture") as private:
        if private.fileno() == 80:
            raise RuntimeError("private descriptor control unavailable")
        os.dup2(private.fileno(), 80, inheritable=True)
        os.environ["DW_TRIAL_PRIVATE_CANARY"] = "host-only-test"
        try:
            with control(b"test") as public:
                if execute(canary, public, b"", 8, libraries=libraries) != b"isolated":
                    raise RuntimeError("kernel isolation canary failed")
            canary.seek(0)
            with control(b"wait") as public:
                if execute(canary, public, b"", 7, cancel_on=b"waiting", libraries=libraries) != b"waiting":
                    raise RuntimeError("process termination canary failed")
        finally:
            os.close(80)
            del os.environ["DW_TRIAL_PRIVATE_CANARY"]
    enforced = hashlib.sha256(json.dumps([canary_digest, platform.release(),
        file_digest(BWRAP), file_digest(sys.executable),
        sorted((name, file_digest(path)) for name, path in libraries.items())],
        separators=(",", ":")).encode()).hexdigest()
    policy = syscall_filter()
    public = control(b"public worker transport")
    command = sandbox_command(image, public, policy, libraries)
    for item in (image, public, policy):
        os.set_inheritable(item.fileno(), True)
    # Only the trusted parent writes this frame. The actual worker must next complete its
    # v1 handshake before any inference is admitted. Exec keeps the same supervised PID.
    sys.stdout.buffer.write(frame({"executable":image_digest,"environment":enforced}))
    sys.stdout.buffer.flush()
    limits()
    os.execve(BWRAP, command, {})


if __name__ == "__main__":
    start_worker()
