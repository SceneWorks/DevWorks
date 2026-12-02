#!/usr/bin/env python3
"""Verify cached Antigravity ACP sign-in under a macOS App Sandbox probe."""

import hashlib
import json
import os
from pathlib import Path
import platform
import plistlib
import select
import selectors
import shutil
import signal
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
import uuid


VERSION = "1.5.22"
SHA256 = "3c7890dbe3ecd9311ff89a0b68d82acc3438d4cdd1990e5c178b412e5ed0f90d"
GOOGLE_SIGNER = '=anchor apple generic and certificate leaf[subject.OU] = "EQHXZ8M8AV"'
INSTALLATION_ID = "/.gemini/antigravity-cli/installation_id"  # dev-host: allow-path home-relative App Sandbox entitlement syntax
FRAME_LIMIT = 1024 * 1024
PROVIDER_AUTHORITIES = {
    b"daily-cloudcode-pa.googleapis.com:443",
    b"cloudcode-pa.googleapis.com:443",
    b"oauth2.googleapis.com:443",
}


class CleanupUnverified(RuntimeError):
    pass


def build_bundle(root, installed):
    bundle = root / "DWAntigravityProbe.app"
    contents = bundle / "Contents"
    resource = contents / "Resources"
    executable = contents / "MacOS" / "DWAntigravityProbe"
    resource.mkdir(parents=True)
    executable.parent.mkdir()
    binary = resource / "agy"
    shutil.copyfile(installed, binary)
    digest = hashlib.sha256()
    with binary.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            digest.update(chunk)
    if digest.hexdigest() != SHA256:
        raise ValueError("Installed agy differs from the pinned release")
    binary.chmod(0o500)
    checked_run(["/usr/bin/codesign", "--verify", "--strict", "-R", GOOGLE_SIGNER, binary])
    source = Path(__file__).with_name("antigravity_macos_scope.m")
    builder = root / "bookmark"
    checked_run(["/usr/bin/clang", "-Wall", "-Wextra", "-Werror", "-fobjc-arc", "-framework",
                 "Foundation", source, "-o", builder])
    shutil.copyfile(builder, executable)
    executable.chmod(0o700)
    with (contents / "Info.plist").open("wb") as f:
        plistlib.dump({"CFBundleExecutable": executable.name,
                       "CFBundleIdentifier": "com.sceneworks.devworks.antigravityprobe",
                       "CFBundlePackageType": "APPL", "CFBundleVersion": "1"}, f)
    return bundle, executable, binary, builder


def checked_run(command):
    return subprocess.run(command, check=True, capture_output=True, timeout=20,
                          env={"PATH": os.defpath, "LC_ALL": "C"})


class Client:
    def __init__(self, process):
        self.process = process
        self.writer = process.stdin.fileno()
        os.set_blocking(self.writer, False)
        self.reader = selectors.DefaultSelector()
        self.reader.register(process.stdout, selectors.EVENT_READ)
        self.pending = bytearray()

    def send(self, frame, deadline):
        pending = memoryview(json.dumps(frame).encode("utf-8") + b"\n")
        while pending:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([], [self.writer], [], remaining)[1]:
                raise TimeoutError("ACP write expired")
            try:
                pending = pending[os.write(self.writer, pending):]
            except BlockingIOError:
                continue

    def response(self, method, params):
        nonce = uuid.uuid4().hex
        stop = time.monotonic() + 15
        self.send(dict(jsonrpc="2.0", id=nonce, method=method, params=params), stop)
        while (remaining := stop - time.monotonic()) > 0:
            if b"\n" not in self.pending:
                if not self.reader.select(remaining):
                    break
                chunk = os.read(self.process.stdout.fileno(), 8192)
                if not chunk:
                    raise ValueError("ACP disconnected")
                self.pending.extend(chunk)
                if len(self.pending) > FRAME_LIMIT:
                    raise ValueError("ACP frame exceeds probe limit")
                continue
            line, _, remainder = self.pending.partition(b"\n")
            self.pending[:] = remainder
            frame = json.loads(line)
            if frame.get("id") == nonce and "method" not in frame:
                return frame
            if "method" in frame and "id" in frame:
                self.send(dict(jsonrpc="2.0", id=frame["id"],
                               error={"code": -32601, "message": "Probe has no tools"}), stop)
        raise TimeoutError("ACP response expired")


def sign(root, bundle, identity_file, listener, outbound):
    entitlements = {"com.apple.security.app-sandbox": True}
    if outbound:
        entitlements["com.apple.security.network.client"] = True
    if listener:
        entitlements["com.apple.security.network.server"] = True
    if identity_file:
        entitlements["com.apple.security.temporary-exception.files.home-relative-path.read-only"] = [
            INSTALLATION_ID]
    manifest = root / "entitlements.plist"
    manifest.write_bytes(plistlib.dumps(entitlements))
    checked_run(["/usr/bin/codesign", "--force", "--sign", "-", "--options", "runtime",
                 "--entitlements", manifest, bundle])
    checked_run(["/usr/bin/codesign", "--verify", "--strict", bundle])


def group_is_live(group):
    snapshot = subprocess.run(["/bin/ps", "-axo", "pgid=,state="],
                              check=True, capture_output=True, timeout=2)
    return any(pgid == str(group).encode() and not state.startswith(b"Z")
               for pgid, state in (line.split() for line in snapshot.stdout.splitlines()))


def wait_for_group(group, seconds):
    deadline = time.monotonic() + seconds
    while group_is_live(group):
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return False
        time.sleep(min(0.05, remaining))
    return True


def stop_process(process):
    process.stdin.close()
    try:
        # Leave the group leader unreaped while settling its children so its
        # native PID and group ID cannot be reused during escalation.
        for stop_signal in (signal.SIGTERM, signal.SIGKILL):
            if wait_for_group(process.pid, 2):
                break
            try:
                os.killpg(process.pid, stop_signal)
            except ProcessLookupError:
                break
        if not wait_for_group(process.pid, 2):
            raise CleanupUnverified()
        process.wait(timeout=2)
    except (OSError, subprocess.SubprocessError) as error:
        raise CleanupUnverified() from error
    finally:
        process.stdout.close()
    if process.returncode != 0:
        raise ValueError("The sandboxed helper did not exit cleanly")


def test_scope(root, app, case, identity_file, listener, outbound=True, proxy=None):
    bundle, executable, binary, builder = app
    workspace = root / case
    workspace.mkdir()
    (workspace / "outside-link").symlink_to("../outside")
    sign(root, bundle, identity_file, listener, outbound)
    bookmark = checked_run([builder, "bookmark", workspace]).stdout
    environment = {"PATH": os.defpath, "TERM": "dumb", "TMPDIR": str(workspace)}
    if proxy:
        environment.update(HTTPS_PROXY=proxy, HTTP_PROXY=proxy, NO_PROXY="127.0.0.1,localhost,::1")
    with tempfile.TemporaryFile(dir=root) as grant:
        grant.write(bookmark)
        grant.seek(0)
        process = subprocess.Popen([executable, str(grant.fileno()), binary,
                                    workspace / "agy.log"], env=environment,
                                   pass_fds=(grant.fileno(),), start_new_session=True,
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                   stderr=subprocess.DEVNULL)
        client = Client(process)
        try:
            init = client.response("initialize", dict(protocolVersion=1, clientCapabilities={},
                                                       clientInfo={"name": "DevWorks", "version": "0.1.0"}))
            details = init["result"]
            if details["protocolVersion"] != 1 or details["agentInfo"]["version"] != VERSION:
                raise ValueError("Unexpected ACP version")
            response = client.response("session/new", {"cwd": str(workspace), "mcpServers": []})
            result = response.get("result", {})
            error = response.get("error", {})
            message = error.get("message", "")
            if error and INSTALLATION_ID in message and "operation not permitted" in message:
                return "installation_id_denied"
            if error and "listen tcp 127.0.0.1:0: bind: operation not permitted" in message:
                return "loopback_bind_denied"
            if error and error.get("code") == -32000:
                return "native_sign_in_required"
            session = result["sessionId"]
            if not session:
                raise ValueError("Authenticated session did not return an ID")
            models = any(o.get("category") == "model" and o.get("options")
                         for o in result.get("configOptions", []))
            models = models or bool((result.get("models") or {}).get("availableModels"))
            closed = client.response("session/close", {"sessionId": session})
            if "result" not in closed:
                raise ValueError("Session close did not acknowledge")
            return "cached_sign_in_and_close" if models else "session_without_models"
        finally:
            client.reader.close()
            stop_process(process)


class DeniedProxy(socketserver.TCPServer):
    def __init__(self):
        super().__init__(("127.0.0.1", 0), DeniedConnect)
        self.connects = 0
        self.provider_connects = 0


class DeniedConnect(socketserver.StreamRequestHandler):
    def handle(self):
        self.request.settimeout(1)
        try:
            method, authority, _ = self.rfile.readline(2049).split()
            if method == b"CONNECT":
                self.server.connects += 1
                self.server.provider_connects += authority in PROVIDER_AUTHORITIES
            self.wfile.write(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        except (OSError, ValueError):
            pass


def proxy_case(root, app, case, outbound):
    with DeniedProxy() as server:
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        proxy = f"http://127.0.0.1:{server.server_address[1]}"
        try:
            state = test_scope(root, app, case, True, True, outbound=outbound, proxy=proxy)
        finally:
            server.shutdown()
            worker.join(timeout=2)
        # The child and worker are settled. Handle requests queued at shutdown
        # before taking this listener's final count.
        for _ in range(16):
            if not select.select([server.socket], [], [], 0)[0]:
                return state, server.connects, server.provider_connects
            server.handle_request()
        raise ValueError("Proxy queue did not settle")


def network_controls(root, app):
    # The two runs use separate denying listeners. The receipt never records
    # plaintext headers or unrecognized destination names.
    no_client, no_client_connects, _ = proxy_case(root, app, "no_client_proxy", False)
    client, _, approved = proxy_case(root, app, "client_proxy_denied", True)
    if no_client_connects or not approved:
        raise ValueError("Unexpected native proxy reachability")
    return {"no_client_proxy": no_client, "client_proxy_denied": client,
            "connects_without_client": no_client_connects, "provider_connects_with_client": approved}


def main():
    installed = shutil.which("agy")
    if (sys.platform, platform.machine()) != ("darwin", "arm64") or installed is None:
        sys.exit("This probe requires the official macOS arm64 Antigravity CLI 1.5.22.")
    try:
        with tempfile.TemporaryDirectory(prefix="dw551-macos-") as temporary:
            root = Path(temporary).resolve()
            (root / "outside").write_text("outside-worktree control\n", encoding="utf-8")
            app = build_bundle(root, installed)
            cases = [
                ("without_installation_id", False, True, "installation_id_denied"),
                ("without_listener", True, False, "loopback_bind_denied"),
                ("existing_sign_in", True, True, "cached_sign_in_and_close"),
            ]
            report = {name: test_scope(root, app, name, identity, listener)
                      for name, identity, listener, _ in cases}
            report.update(network_controls(root, app))
            expected_network = {"no_client_proxy": "session_without_models",
                                "client_proxy_denied": "session_without_models"}
    except CleanupUnverified:
        sys.exit("Antigravity sandbox probe could not verify process-group cleanup.")
    except (OSError, ValueError, KeyError, AttributeError, TimeoutError, subprocess.SubprocessError):
        sys.exit("Antigravity sandbox probe failed. Provider output was discarded.")
    print(json.dumps(report, indent=2))
    if (any(report[name] != expected for name, _, _, expected in cases)
            or any(report[name] != expected for name, expected in expected_network.items())):
        sys.exit("The native controls or cached sign-in did not match.")


if __name__ == "__main__":
    main()
