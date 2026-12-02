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
| Keep the network server entitlement, remove the client entitlement and point to a denying loopback proxy | The signed CLI initialized and opened and closed a session without models. The proxy observed zero CONNECT requests. A separate run reported that the local proxy connection was denied by the OS. |
| Restore the network client entitlement with the same denying proxy | The proxy received eight CONNECTs for an allowed Google authority. The signed CLI opened and closed a session without models. The proxy forwarded no requests and the CLI performed no inference. |

App Sandbox sets the helper's home to its container. The helper restores the account's native home from the OS user record before spawning the CLI. This leaves filesystem authority with App Sandbox. The only native Antigravity file granted by entitlement is `.gemini/antigravity-cli/installation_id` relative to that user's home. The probe doesn't copy credentials or read their contents. [Apple sandbox file access](https://developer.apple.com/documentation/security/accessing-files-from-the-macos-app-sandbox) · [Antigravity ACP authentication](https://antigravity.google/docs/ide/extensions/acp#authentication)

## DevWorks adapter and network policy

The ACP adapter accepts stdio, worktree and the session authority from the same sealed launch. Native subprocess fixtures cover streaming, option selection, human decisions, cached session custody, stale approvals, cancellation and close. Revocation during session creation retains the possibility that the vendor already created a session.

The owner must verify the current personal paid plan before the adapter submits a prompt. A cached personal identity and a successful ACP open can coexist with unknown plan access, a quota limit or a missing model list. The adapter gives each state an explicit refusal. The official `agy usage --json` command returned quota groups with remaining fractions and reset times for the existing unconfined native account. Its response did not identify the paid plan. The qualification probes made no model request.

The host-owned loopback proxy accepts only CONNECT requests for the exact configured Google endpoints on port 443 and refuses any DNS answer that includes a nonpublic address. Closing the proxy closes active tunnels. Its checks constrain the requested CONNECT name and the resolved peer. The proxy passes TLS through, so these checks do not establish the service in the encrypted request on a shared front end.

## Outstanding acceptance

Apple's network entitlements grant the ability to open or accept connections. The probe observed a loopback listener but did not restrict the runtime or its descendants to the proxy. DevWorks requires that restriction and verified provider destination scope before exposing Chat or delegation. The native host also needs to demonstrate worktree and approval enforcement, real tool effects, process settlement and paid-plan funding. [Apple App Sandbox outbound networking](https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.security.network.client) · [Antigravity CLI credit and provider settings](https://antigravity.google/docs/cli/reference)
