#!/usr/bin/env python3
"""Observe DW-554's pinned Claude Code build offline. No model turns or product admission."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import signal
import subprocess
import sys
import tempfile


# Anthropic's signed 2.1.336 manifest, platforms.darwin-arm64.checksum.
VERSION = "2.1.336"
SHA256 = "5ff7d132ea6b4c7bed79e6d51d617585a7e3dd24b69bec55904fbed685e47772"
POLICY = """
(version 1)
(allow default)
(deny network*)
(deny file-write*)
(allow file-write* (subpath (param "SCRATCH")))
(deny file-read* (subpath (param "DEFAULT_ANTHROPIC")))
(deny process-exec*)
(allow process-exec* (literal (param "CLI")))
"""
NATIVE_LOGIN = POLICY + '(allow process-exec* (literal "/usr/bin/security"))'
NO_NATIVE_LOGIN = POLICY + """
(deny mach-lookup (global-name "com.apple.securityd") (global-name "com.apple.SecurityServer"))
(deny file-read* (literal (param "DEFAULT_CREDENTIALS")))
"""
COMMON = ["--restricted", "--strict-mcp-config", "--mcp-config", '{"mcpServers":{}}',
          "--tools", "", "--no-session-persistence", "--no-chrome", "--setting-sources", ""]
SENTINEL = "invalid-qualification-sentinel"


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


def initialized_observation(account):
    """Accept only known metadata. First-party routing alone gives no plan evidence."""
    if account.get("apiProvider") != "firstParty":
        return "unknown"
    token, key = account.get("tokenSource"), account.get("apiKeySource")
    if token == "none" and key is None:
        return "signed_out"
    if token == "ANTHROPIC_AUTH_TOKEN" and key is None:
        return "gateway_bearer"
    if token == key == "apiKeyHelper":
        return "api_key_helper"
    plan = account.get("subscriptionType")
    if token is None and key is None and plan in (
        "Claude Pro", "Claude Max", "Claude Ultra", "Claude Team", "Claude Enterprise"
    ):
        return "reported_" + plan.split()[-1].lower() + "_login"
    return "unknown"


def control_observations(stdout, control_ids):
    replies = {}
    for line in stdout.splitlines():
        frame = json.loads(line)
        if frame.get("type") == "system":
            continue
        if frame.get("type") != "control_response":
            raise ValueError("unexpected control frame")
        reply = frame["response"]
        request_id = reply["request_id"]
        if reply["subtype"] != "success" or request_id not in control_ids or request_id in replies:
            raise ValueError("unexpected control reply")
        replies[request_id] = reply.get("response")
    if set(replies) != set(control_ids):
        raise ValueError("incomplete control exchange")
    return initialized_observation(replies["initialize"]["account"])


def run_offline(command, project, env, data):
    with subprocess.Popen(command, cwd=project, env=env, stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
                          encoding="utf-8", start_new_session=True) as child:
        try:
            stdout, _ = child.communicate(data, timeout=10)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            child.communicate()
            raise
        return child.returncode, stdout


def probe(binary, scratch, native_profile=None):
    home = Path.home().resolve()  # dev-host: allow-path sandbox denies the existing credential paths
    empty_native = scratch / "empty-native"
    empty_anthropic = scratch / "empty-anthropic"
    federation = scratch / "sentinel-federation"
    project = scratch / "project"
    for path in (empty_native, empty_anthropic, federation, project):
        path.mkdir()
    prefix = ["/usr/bin/sandbox-exec", "-D", f"CLI={binary}", "-D", f"SCRATCH={scratch}",
              "-D", f"DEFAULT_ANTHROPIC={home / '.config' / 'anthropic'}",
              "-D", f"DEFAULT_CREDENTIALS={(native_profile or home / '.claude') / '.credentials.json'}",
              "-D", f"SENTINEL_PROFILE={federation}", "-p"]
    env = dict(HOME=str(home), PATH=os.defpath, TMPDIR=str(scratch), CI="1",
               ANTHROPIC_CONFIG_DIR=str(empty_anthropic), CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1",
               CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL="1")
    if "USER" in os.environ:
        env["USER"] = os.environ["USER"]
    if native_profile is not None:
        env["CLAUDE_CONFIG_DIR"] = str(native_profile)

    def run(args, extra, policy, data="", safe_mode=True):
        isolation = ["--safe-mode"] if safe_mode else []
        command = [*prefix, policy, str(binary), *COMMON, *isolation, *args]
        return run_offline(command, project, {**env, **extra}, data)

    def auth(extra, policy, settings=(), safe_mode=True):
        exit_code, stdout = run([*settings, "auth", "status", "--json"], extra, policy,
                                safe_mode=safe_mode)
        observation = login_observation(json.loads(stdout))
        expected_exit = 1 if observation == "signed_out" else 0
        if exit_code != expected_exit:
            raise ValueError("auth status unavailable")
        return observation

    def initialize(extra, policy, settings=(), safe_mode=True, control_ids=("initialize",)):
        # Only these control requests reach the child's stdin. No user message is sent.
        messages = [dict(type="control_request", request_id=kind, request=dict(subtype=kind))
                    for kind in control_ids]
        data = "".join(json.dumps(message) + "\n" for message in messages)
        exit_code, stdout = run([*settings, "-p", "--input-format", "stream-json",
                                 "--output-format", "stream-json", "--verbose",
                                 "--permission-prompt-tool", "stdio"], extra, policy, data,
                                safe_mode=safe_mode)
        if exit_code != 0:
            raise ValueError("control exchange failed")
        return control_observations(stdout, control_ids)

    observed = auth({}, NATIVE_LOGIN)
    initialized = initialize({}, NATIVE_LOGIN)
    controls = ("initialize", "interrupt")
    if (auth({}, NO_NATIVE_LOGIN), initialize({}, NO_NATIVE_LOGIN, control_ids=controls)) != (
        "signed_out", "signed_out"
    ):
        raise ValueError("native credential was reachable in the unavailable-account control")

    native_override = {"CLAUDE_CONFIG_DIR": str(empty_native)}
    host_routing = {"CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST": "1"}
    if any((auth(extra, NATIVE_LOGIN), initialize(extra, NATIVE_LOGIN)) != ("signed_out", "signed_out")
           for extra in (native_override, host_routing)):
        raise ValueError("native login isolation differs from the pinned observation")

    key = auth({"ANTHROPIC_API_KEY": SENTINEL}, NO_NATIVE_LOGIN)
    bearer_env = {"ANTHROPIC_AUTH_TOKEN": SENTINEL}
    bearer = auth(bearer_env, NO_NATIVE_LOGIN)
    bearer_initialized = initialize(bearer_env, NO_NATIVE_LOGIN)
    # Deliberately load an inline helper to test detection. The sandbox denies shell execution.
    helper = ["--settings", json.dumps({"apiKeyHelper": f"printf {SENTINEL}"})]
    helper_status = auth({}, NO_NATIVE_LOGIN, helper, safe_mode=False)
    helper_initialized = initialize({}, NO_NATIVE_LOGIN, helper, safe_mode=False)
    if (key, bearer, bearer_initialized, helper_status, helper_initialized) != (
        "api_key", "unverified_oauth_token", "gateway_bearer", "api_key_helper", "api_key_helper"
    ):
        raise ValueError("credential precedence differs from the pinned observation")

    # The fake active profile uses no real identity, and the kernel denies all network access.
    configs = federation / "configs"
    configs.mkdir()
    identity = federation / "fake-identity"
    identity.write_text(SENTINEL, encoding="utf-8")
    (configs / "default.json").write_text(json.dumps({
        "version": "1.0",
        "organization_id": "00000000-0000-4000-8000-000000000000",
        "workspace_id": "wrkspc_dw554_sentinel",
        "authentication": {
            "type": "oidc_federation",
            "federation_rule_id": "fdrl_dw554_sentinel",
            "service_account_id": "svac_dw554_sentinel",
            "identity_token": {"source": "file", "path": str(identity)},
        },
    }), encoding="utf-8")
    federation_env = {"ANTHROPIC_CONFIG_DIR": str(federation)}
    federation_status = auth(federation_env, NO_NATIVE_LOGIN)
    federation_initialized = initialize(federation_env, NO_NATIVE_LOGIN)
    deny_federation = NO_NATIVE_LOGIN + '(deny file-read* (subpath (param "SENTINEL_PROFILE")))'
    if (federation_status, federation_initialized,
        auth(federation_env, deny_federation), initialize(federation_env, deny_federation)) != (
        "unverified_oauth_token", "unknown", "signed_out", "signed_out"
    ):
        raise ValueError("federation profile isolation differs from the pinned observation")

    return dict(runtime=VERSION, sha256=SHA256, platform="darwin-arm64",
                reported_login=observed, initialized_login=initialized,
                native_credential_unavailable="signed_out",
                empty_native_profile="signed_out", host_managed_routing="signed_out",
                competing_api_key=key, competing_gateway_bearer=bearer,
                initialized_gateway_bearer=bearer_initialized,
                competing_helper=helper_status, initialized_helper=helper_initialized,
                competing_federation=federation_status,
                initialized_federation=federation_initialized, denied_federation="signed_out",
                acknowledged_controls=list(controls), funding="unverified",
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
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profile", type=Path, help="use this existing native Claude configuration directory")
    profile = parser.parse_args().profile
    if profile is not None and (not profile.is_absolute() or not profile.is_dir()):
        parser.error("--profile must name an existing absolute directory")
    found = shutil.which("claude")
    if (sys.platform, platform.machine()) != ("darwin", "arm64") or found is None:
        sys.exit(f"This probe requires the official macOS arm64 Claude Code {VERSION} binary.")
    try:
        with tempfile.TemporaryDirectory(prefix="dw554-") as temporary:
            directory = Path(temporary).resolve()
            binary = stage_binary(Path(found), directory)
            scratch = directory / "scratch"
            scratch.mkdir()
            report = probe(binary, scratch, profile)
    except (OSError, ValueError, KeyError, TypeError, AttributeError, subprocess.TimeoutExpired):
        # Neither stderr nor invalid JSON is safe to include in a qualification receipt.
        sys.exit("Offline probe failed. Funding remains unverified and admission unavailable.")
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
