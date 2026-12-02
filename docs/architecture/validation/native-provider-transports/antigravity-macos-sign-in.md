# DW-551 Antigravity sign-in inside macOS App Sandbox

On macOS 27.0.1 arm64, the Google-signed Antigravity 1.5.22 binary opened and closed an ACP v1 session with the owner's existing native Google sign-in from an App Sandbox helper. The session advertised model options. The probe made no model request.

## Reproduce

```sh
eval "$(dev-host env --project devworks --local-build --format sh)"
python3 tools/validation/probe_antigravity_macos.py
```

The probe stages one copy of the installed CLI, matches its release digest, and verifies its Google Developer ID before launching it. It creates an ad hoc signed helper and grants the helper a disposable worktree using a transient Foundation bookmark. The helper creates a file inside the worktree and verifies that a symlink pointing to an outside fixture is denied before it starts Antigravity. It passes neither inherited API overrides nor an MCP server.

| Probe | Observed result |
| --- | --- |
| Omit read access to the Antigravity installation-ID file | ACP initializes. Session creation fails when the language server attempts to open its installation ID. |
| Omit the network server entitlement | ACP initializes. The language server's bind to `127.0.0.1:0` is denied. |
| Restore native home lookup, grant read access to the installation-ID file and enable the network server entitlement | The unmodified CLI uses the existing native sign-in, creates a session with model options, and acknowledges its close. |

App Sandbox sets the helper's home to its container. The helper restores the account's native home from the OS user record before spawning the CLI. This leaves filesystem authority with App Sandbox. The only native Antigravity file granted by entitlement is `.gemini/antigravity-cli/installation_id` relative to that user's home. The probe doesn't copy credentials or read their contents. [Apple sandbox file access](https://developer.apple.com/documentation/security/accessing-files-from-the-macos-app-sandbox) · [Antigravity ACP authentication](https://antigravity.google/docs/ide/extensions/acp#authentication)

## Outstanding acceptance

Apple's network-server entitlement permits listeners beyond loopback. This probe exercises only the vendor's observed loopback bind. DevWorks still needs a production launch path that enforces its configured network and process limits, validates worktree and approval authority, and observes real tool effects and settlement. Paid entitlement and credit usage also remain unverified. The production adapter remains unwired.
