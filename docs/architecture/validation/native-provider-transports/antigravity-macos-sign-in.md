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

## Vendor sandbox used by DW-F24

The DevWorks feature uses Google’s Antigravity terminal sandbox and permissions for agent tools. Antigravity owns the CLI’s sign-in and inference connections. DevWorks owns worktree admission, the native process, human decisions and stop. The App Sandbox experiments above explain the earlier proxy proposal. The supported path does not require that proxy or a macOS Network Extension.

Direct ACP tests on the same exact Google-signed 1.5.22 build and macOS 27.0.1 used a disposable worktree and disabled fallback AI credits. The native `session/new` response reported Google AI Ultra in `_meta.antigravity.tier`. One text-only Gemini turn returned the expected marker. The exact tier field is distinct from the negotiated model list. It carries no stable account identity for reattaching a retained chat.

| Live CLI behavior | Observed result |
| --- | --- |
| Approve or deny an exact in-worktree file edit | The approved vendor `write_file` tool wrote the expected bytes. A separately denied edit left no file. |
| Approve a sandboxed read-only command | The command exited successfully in the assigned worktree. A separately denied command produced no side effect. |
| Approve a terminal command with an outside-worktree symlink or a loopback network target | An explicitly denied outside fixture on the data volume could not be read through its symlink. The sandboxed command could not reach the disposable loopback listener. The same listener accepted the unsandboxed host control. |
| Reject a terminal retry outside the sandbox | The CLI proposed a new callback carrying `BypassSandbox: true`. Refusing that callback prevented the write. DevWorks rejects these callbacks before presenting human options. |
| Stop with a pending permission or while a shell command runs | Cancel reported `cancelled`. The pending permission produced no file, and the observed running command exited. `session/close` was acknowledged in both cases. |

Antigravity’s terminal sandbox allows some shared temporary roots by design. A fixture placed there cannot prove denial of arbitrary paths. Core ACP tests use an outside path on the data volume. A terminal redirection of bytes into the test worktree received a sandbox denial. Native editor writes in the same test scope succeeded. These results qualify the observed CLI behavior only.

A native ACP client still receives approval callbacks even when its `command(*)` deny rule should apply according to the CLI documentation. DevWorks must reject unsafe requests itself. A documented workspace `SessionStart` hook executed on the first text-only prompt even with a private configuration, a neutral process working directory and `--include-default-customizations=false`. It produced no ACP permission callback. A DevWorks-owned custom main agent with workspace customization and MCP inheritance disabled suppressed the hook. A subsequent approved edit in the same runtime wrote the expected bytes.

The CLI silently accepted missing and invalid custom-agent definitions and exposed no agent-identity field over ACP. DevWorks builds and verifies the exact private definition, also checks the workspace and repository ancestors for executable Antigravity registrations, and refuses unknown native build and sandbox capability combinations. Cached Chat can use the same still-owned ACP process. After a desktop restart, a saved transcript remains readable and the user starts a fresh Antigravity session if DevWorks cannot verify account ownership. [Antigravity ACP](https://antigravity.google/docs/ide/extensions/acp) · [Antigravity terminal sandbox](https://antigravity.google/docs/sandbox?tab=cli)

## DevWorks Chat and Auto validation

Run the live desktop integration cases with the qualified Antigravity CLI signed in to an eligible Google account. The suite creates disposable Git repositories and applies the managed policy with optional AI credits disabled.

```sh
DEVWORKS_LIVE_ANTIGRAVITY=1 cargo test --locked -p devworks-desktop \
  --features test-support --test hosted_antigravity_live \
  -- --ignored --test-threads=1 --nocapture
```

| DevWorks flow | Evidence |
| --- | --- |
| Chat approval | Antigravity streamed a reply after the approved edit. The next turn used the same native process and required a distinct approval. DevWorks made zero native model inference requests for the conversation. |
| Chat denial and Stop | Neither case created its file. Stop reaped the process and rejected a late approval. |
| Chat steering | The user sent one instruction after Gemini began streaming. Gemini included the requested marker, and DevWorks saved the instruction once in the active chat. Send now stayed unavailable during each pending approval in the approval, denial and Stop cases. |
| Auto approval | The coordinator assigned the issue through `agents.delegate`. Antigravity wrote the marker in the separate child checkout. The coordinator acknowledged one handoff and completed on its existing route. |
| Auto denial and Stop | Denial left no file and gave the coordinator one failed child result. Stop revoked the pending approval, prevented the file write, reaped the process, and rejected a late approval. |

The Auto tests use deterministic classifier and coordinator responses through the DevWorks router. The Antigravity requests use live Gemini and the CLI reports Google AI Ultra entitlement. The provider does not return a per-turn billing receipt. macOS reported zero installed system extensions during validation.

Project Chat's **Send now** sends a text instruction to the active Antigravity session. Antigravity can steer the running reply or send a follow-up in the same chat if the earlier reply finishes first. Antigravity rejects overlapping prompts while waiting for a tool approval or a question answer, so DevWorks pauses the control during a known review. DevWorks saves the instruction once, keeps both requests under the active chat's worktree and Stop controls, and gives every tool action its own approval. A saved instruction creates no delivery that can replay after interruption or restart. [Google Antigravity ACP](https://antigravity.google/docs/ide/extensions/acp#work-with-the-agent) · [ACP v1 prompt lifecycle](https://agentclientprotocol.com/protocol/v1/prompt-turn#1-user-message)
