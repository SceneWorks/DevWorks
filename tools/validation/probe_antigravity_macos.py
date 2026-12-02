#!/usr/bin/env python3
"""Verify cached Antigravity ACP sign-in under a macOS App Sandbox probe."""

import hashlib
import json
import os
from pathlib import Path
import platform
import plistlib
import selectors
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import uuid


VERSION = "1.5.22"
SHA256 = "3c7890dbe3ecd9311ff89a0b68d82acc3438d4cdd1990e5c178b412e5ed0f90d"
GOOGLE_SIGNER = '=anchor apple generic and certificate leaf[subject.OU] = "EQHXZ8M8AV"'
INSTALLATION_ID = "/.gemini/antigravity-cli/installation_id"  # dev-host: allow-path home-relative App Sandbox entitlement syntax
FRAME_LIMIT = 1024 * 1024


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
    checked_run(["codesign", "--verify", "--strict", "-R", GOOGLE_SIGNER, binary])
    source = Path(__file__).with_name("antigravity_macos_scope.m")
    builder = root / "bookmark"
    checked_run(["clang", "-Wall", "-Wextra", "-Werror", "-fobjc-arc", "-framework",
                 "Foundation", source, "-o", builder])
    shutil.copyfile(builder, executable)
    executable.chmod(0o700)
    with (contents / "Info.plist").open("wb") as f:
        plistlib.dump({"CFBundleExecutable": executable.name,
                       "CFBundleIdentifier": "com.sceneworks.devworks.antigravityprobe",
                       "CFBundlePackageType": "APPL", "CFBundleVersion": "1"}, f)
    return bundle, executable, binary, builder


def checked_run(command):
    return subprocess.run(command, check=True, capture_output=True, timeout=20)


class Client:
    def __init__(self, process):
        self.process = process
        self.reader = selectors.DefaultSelector()
        self.reader.register(process.stdout, selectors.EVENT_READ)
        self.pending = bytearray()

    def send(self, frame):
        self.process.stdin.write(json.dumps(frame).encode("utf-8") + b"\n")
        self.process.stdin.flush()

    def response(self, method, params):
        nonce = uuid.uuid4().hex
        self.send(dict(jsonrpc="2.0", id=nonce, method=method, params=params))
        stop = time.monotonic() + 15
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
                               error={"code": -32601, "message": "Probe has no tools"}))
        raise TimeoutError("ACP response expired")


def sign(root, bundle, identity_file, listener):
    entitlements = {"com.apple.security.app-sandbox": True,
                    "com.apple.security.network.client": True}
    if listener:
        entitlements["com.apple.security.network.server"] = True
    if identity_file:
        entitlements["com.apple.security.temporary-exception.files.home-relative-path.read-only"] = [
            INSTALLATION_ID]
    manifest = root / "entitlements.plist"
    manifest.write_bytes(plistlib.dumps(entitlements))
    checked_run(["codesign", "--force", "--sign", "-", "--options", "runtime",
                 "--entitlements", manifest, bundle])
    checked_run(["codesign", "--verify", "--strict", bundle])


def stop_process(process):
    process.stdin.close()
    try:
        process.wait(timeout=2)
    except subprocess.TimeoutExpired:
        os.killpg(process.pid, signal.SIGTERM)
        try:
            process.wait(timeout=2)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait(timeout=2)
    process.stdout.close()
    if process.returncode != 0:
        raise ValueError("The sandboxed helper did not exit cleanly")


def test_scope(root, app, case, identity_file, listener):
    bundle, executable, binary, builder = app
    workspace = root / case
    workspace.mkdir()
    (workspace / "outside-link").symlink_to("../outside")
    sign(root, bundle, identity_file, listener)
    bookmark = checked_run([builder, "bookmark", workspace]).stdout
    environment = {"PATH": os.defpath, "TERM": "dumb", "TMPDIR": str(workspace)}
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
            if not session or not any(o.get("category") == "model" for o in result["configOptions"]):
                raise ValueError("Authenticated session did not return model options")
            closed = client.response("session/close", {"sessionId": session})
            if "result" not in closed:
                raise ValueError("Session close did not acknowledge")
            return "cached_sign_in_and_close"
        finally:
            client.reader.close()
            stop_process(process)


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
    except (OSError, ValueError, KeyError, AttributeError, TimeoutError, subprocess.SubprocessError):
        sys.exit("Antigravity sandbox probe failed. Provider output was discarded.")
    print(json.dumps(report, indent=2))
    if any(report[name] != expected for name, _, _, expected in cases):
        sys.exit("The native controls or cached sign-in did not match.")


if __name__ == "__main__":
    main()
