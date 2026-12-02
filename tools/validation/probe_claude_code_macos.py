#!/usr/bin/env python3
"""Observe DW-554's pinned Claude Code build offline. No model turns or product admission."""

import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile


# Anthropic's signed 2.1.317 manifest, platforms.darwin-arm64.checksum.
VERSION = "2.1.317"
SHA256 = "09f153b46b5df9e8b3454716d682a91901de020cbca630f61dec1a015b32b5e9"
POLICY = """
(version 1)
(allow default)
(deny network*)
(deny file-write*)
(allow file-write* (subpath (param "SCRATCH")))
(deny process-exec*)
(allow process-exec* (literal (param "CLI")) (literal "/usr/bin/security"))
"""
COMMON = ["--safe-mode", "--restricted", "--strict-mcp-config", "--tools", "",
          "--no-session-persistence"]


def login_observation(status):
    """Classify reported configuration only. Never return identifiers or credential values."""
    if status.get("loggedIn") is False and status.get("authMethod") == "none":
        return "signed_out"
    if status.get("loggedIn") is not True:
        return "unknown"
    method = status.get("authMethod")
    if status.get("apiProvider") == "firstParty" and method == "claude.ai":
        plan = status.get("subscriptionType")
        if status.get("apiKeySource") is None and plan in ("pro", "max", "ultra", "team", "enterprise"):
            return "reported_" + plan + "_login"
    if method in ("api_key", "api_key_helper", "third_party"):
        return method
    # The CLI also reports oauth_token for a gateway bearer without a paid plan.
    if method == "oauth_token":
        return "unverified_oauth_token"
    return "unknown"


def probe(binary, scratch):
    prefix = ["/usr/bin/sandbox-exec", "-D", f"CLI={binary}", "-D", f"SCRATCH={scratch}",
              "-p"]
    project = scratch / "project"
    project.mkdir()
    env = {key: os.environ[key] for key in ("HOME", "USER") if key in os.environ}
    env.update(PATH=os.defpath, TMPDIR=str(scratch), CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1",
               CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL="1")

    def run(args, child_env, data="", policy=POLICY):
        command = prefix + [policy, str(binary), *COMMON, *args]
        return subprocess.run(command, cwd=project, env=child_env, input=data,
                              capture_output=True, text=True, encoding="utf-8", timeout=10)

    def auth(extra):
        child = run(["auth", "status", "--json"], {**env, **extra})
        status = json.loads(child.stdout)
        if not isinstance(status, dict):
            raise ValueError("invalid auth status")
        observation = login_observation(status)
        if child.returncode != 0 and (child.returncode != 1 or observation != "signed_out"):
            raise ValueError("auth status unavailable")
        return observation

    observed = auth({})
    key = auth({"ANTHROPIC_API_KEY": "invalid-qualification-sentinel"})
    bearer = auth({"ANTHROPIC_AUTH_TOKEN": "invalid-qualification-sentinel"})
    if key != "api_key" or bearer != "unverified_oauth_token":
        raise ValueError("credential precedence differs from the pinned observation")

    # Only control requests. An empty account directory keeps this handshake independent of
    # the operator's native sign-in. An interrupt acknowledgement here covers an idle turn.
    isolated = {**env, "HOME": str(scratch / "home"), "CLAUDE_CONFIG_DIR": str(scratch / "config")}
    for name in ("home", "config"):
        (scratch / name).mkdir()
    control_ids = ("initialize", "interrupt")
    messages = [dict(type="control_request", request_id=kind, request=dict(subtype=kind))
                for kind in control_ids]
    child = run(["-p", "--input-format", "stream-json", "--output-format", "stream-json",
                 "--verbose", "--permission-prompt-tool", "stdio"], isolated,
                "".join(json.dumps(message) + "\n" for message in messages),
                POLICY + '(deny process-fork) (deny mach-lookup (global-name "com.apple.securityd"))')
    replies = []
    for line in child.stdout.splitlines():
        frame = json.loads(line)
        if frame["type"] == "system":
            continue
        if frame["type"] != "control_response" or frame["response"]["subtype"] != "success":
            raise ValueError("unexpected control frame")
        replies.append(frame["response"]["request_id"])
    if child.returncode != 0 or sorted(replies) != sorted(control_ids):
        raise ValueError("incomplete control exchange")
    return dict(runtime=VERSION, sha256=SHA256, platform="darwin-arm64",
                reported_login=observed, competing_api_key=key, competing_gateway_bearer=bearer,
                acknowledged_controls=list(control_ids), funding="unverified",
                model_turn_started=False, product_admission="unavailable")


def stage_binary(source, directory):
    """Bind every launch to the same privately staged release bytes."""
    binary = directory / "claude"
    digest = hashlib.sha256()
    with source.open("rb") as reader, binary.open("xb") as writer:
        for chunk in iter(lambda: reader.read(1024 * 1024), b""):
            digest.update(chunk)
            writer.write(chunk)
    if digest.hexdigest() != SHA256:
        sys.exit("Binary differs from the pinned signed release. No probe was started.")
    binary.chmod(0o500)
    return binary


def main():
    found = shutil.which("claude")
    if (sys.platform, platform.machine()) != ("darwin", "arm64") or found is None:
        sys.exit("This probe requires the official macOS arm64 Claude Code 2.1.317 binary.")
    try:
        with tempfile.TemporaryDirectory(prefix="dw554-") as temporary:
            directory = Path(temporary).resolve()
            binary = stage_binary(Path(found), directory)
            scratch = directory / "scratch"
            scratch.mkdir()
            report = probe(binary, scratch)
    except (OSError, ValueError, KeyError, TypeError, subprocess.TimeoutExpired):
        # Neither stderr nor invalid JSON is safe to include in a qualification receipt.
        sys.exit("Offline probe failed. Funding remains unverified and admission unavailable.")
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
