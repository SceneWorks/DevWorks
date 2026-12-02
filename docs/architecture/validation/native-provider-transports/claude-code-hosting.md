# DW-554 Claude Code hosting qualification

On December 2, 2026, the macOS arm64 probe observed a Max login and exercised two control messages against the unmodified Claude Code 2.1.317 binary. DevWorks has insufficient evidence to start a subscription-funded turn in this candidate configuration.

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

## Outstanding acceptance

**AC1.** Anthropic permits end users to sign in to its published binary in a hosted product under conditions that include applicable commercial terms, preserving built-in authentication methods and billing the user directly. Product hosting requires confirmation that the terms cover the proposed integration. Anthropic documents that plan sign-in can draw from subscription limits, that enabled usage credits may incur additional charges and that an expired login may fall back to another saved credential. DevWorks has no verified dispatch-time guarantee against that fallback or an unauthorized overage. Credential-status output provides a snapshot. The probe made zero model requests. [Hosting conditions](https://code.claude.com/docs/en/legal-and-compliance#can-customers-offer-claude-code-in-their-products) · [Credential precedence and expiry](https://code.claude.com/docs/en/authentication#after-the-login-expires) · [Plan funding](https://support.claude.com/en/articles/15036540-use-the-claude-agent-sdk-with-your-claude-plan) · [Usage credits](https://support.claude.com/en/articles/12429409-manage-usage-credits-for-paid-claude-plans)

**AC2.** The idle control exchange exercised no model selection for an entitled account, streamed answer, permission decision, in-flight cancellation, session resume or application tool effect. DevWorks currently refuses confined launches in its public process tools. Its Unix supervisor owns a process group, and descendants can leave that group. The probe's temporary restrictions do not implement the production file, network or process boundary. [Claude Code programmatic interface](https://code.claude.com/docs/en/headless)

**AC3.** The native assignment service and child launcher already check activation and generation on child completion. No Claude Code child executed a work item through that path. Parent handoff, duplicate and stale terminal events, and reconciliation after an interrupted effect still need verification on the qualified runtime.
