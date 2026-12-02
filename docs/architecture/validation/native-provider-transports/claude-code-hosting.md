# DW-554 Claude Code hosting qualification

On December 2, 2026, the owner confirmed that DevWorks is for personal use and authorized qualification with their own Claude plan. The unmodified macOS arm64 Claude Code 2.1.317 binary recognized that plan in print mode. The native usage screen could not load current billing information, so the operator withheld the smoke prompt.

## Release and native observations

The installed binary's SHA-256 was `09f153b46b5df9e8b3454716d682a91901de020cbca630f61dec1a015b32b5e9`. It matched the darwin-arm64 entry in Anthropic's release manifest. GPG verified the manifest signature against the published primary fingerprint `31DD DE24 DDFA B679 F42D 7BD2 BAA9 29FF 1A7E CACE`. macOS also verified the Anthropic PBC Developer ID signature with team ID `Q6L2SF6YDW`. [Anthropic release verification](https://code.claude.com/docs/en/setup#binary-integrity-and-code-signing)

Run the manual probe from the repository with the dev-host temporary directory configured.

```sh
eval "$(dev-host env --format sh)"
python3 tools/validation/probe_claude_code_macos.py
```

The probe stages and verifies one private copy of the executable before it starts any child. All children use the same copy. The sandbox denies direct network access and restricts file writes to a separate scratch directory. All three status probes use the same flags, working directory and native account configuration. Each competing credential is an invalid sentinel supplied only to its child. The receipt reports a small set of known classifications. It discards raw command output.

| Probe | Observed result |
| --- | --- |
| `--safe-mode --restricted` with an empty tool list, strict MCP selection, and `auth status --json` | The local CLI reported a claude.ai Max login on the first-party provider. |
| Same command with `ANTHROPIC_API_KEY` | The CLI reported an API key, even though the sentinel had never authenticated with Anthropic. |
| Same command with `ANTHROPIC_AUTH_TOKEN` | The CLI reported `oauth_token` for the gateway bearer. This classification gives no subscription-funding evidence. |
| Separate disposable account directory, streaming JSON with `-p`, host permission channel and no user prompt | The binary returned matching success replies to `initialize` and idle `interrupt`. |

## Personal account check

A separate manual check initialized a fresh, empty Git repository and launched the verified binary with a cleared environment, `CI=1`, empty setting sources, an empty MCP configuration, no tools, no browser integration and no IDE connection. Both the status command and the streaming child used safe and restricted modes. The host blocked direct network access, allowed writes only to scratch and denied reads from the default Anthropic profile directory. That directory was empty before launch.

The status command reported `claude.ai`, `firstParty` and `max`. The actual `-p --input-format stream-json --output-format stream-json` child acknowledged `initialize` and reported `firstParty` and `Claude Ultra`. It reported no API-key or bearer-token source. Anthropic identifies Ultra as the new name for Max 20x. Both observations support a native paid-plan sign-in. [Ultra plan](https://support.claude.com/en/articles/17728952-what-is-the-ultra-plan)

The operator opened Claude Code’s read-only `/usage` command in an already-trusted checkout. The screen reported that it could not load usage and offered a retry. After the sandbox allowed the macOS resolver socket and outbound HTTPS, a credential-free check reached the official API host. The native usage screen still returned the error and showed neither remaining quota nor usage-credit status. The operator changed no account settings and submitted no smoke prompt. [Claude Code usage screen](https://code.claude.com/docs/en/costs)

## Outstanding acceptance

**AC1.** The owner’s clarification settled the scope of this personal-use qualification. Anthropic permits plan sign-in to the unmodified binary and separately publishes conditions for offering Claude Code in a product. For this account, the remaining gates concern billing and dispatch. Enabled usage credits can incur charges, and an expired login can fall back to a saved credential. The check established the active sign-in at initialization. It supplied no provider evidence of the charge for a model turn and did not test credential expiry or revocation during dispatch. [Anthropic conditions](https://code.claude.com/docs/en/legal-and-compliance#can-customers-offer-claude-code-in-their-products) · [Credential precedence and expiry](https://code.claude.com/docs/en/authentication#after-the-login-expires) · [Plan funding](https://support.claude.com/en/articles/15036540-use-the-claude-agent-sdk-with-your-claude-plan) · [Usage credits](https://support.claude.com/en/articles/12429409-manage-usage-credits-for-paid-claude-plans)

**AC2.** The idle control exchange exercised no model selection for an entitled account, streamed answer, permission decision, in-flight cancellation, session resume or application tool effect. DevWorks currently refuses confined launches in its public process tools. Its Unix supervisor owns a process group, and descendants can leave that group. The probe's temporary restrictions do not implement the production file, network or process boundary. [Claude Code programmatic interface](https://code.claude.com/docs/en/headless)

**AC3.** The native assignment service and child launcher already check activation and generation on child completion. No Claude Code child executed a work item through that path. Parent handoff, duplicate and stale terminal events, and reconciliation after an interrupted effect still need verification on the qualified runtime.
