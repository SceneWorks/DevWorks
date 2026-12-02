# DW-554 Claude Code hosting qualification

On December 2, 2026, the owner confirmed that DevWorks is for personal use and authorized qualification with their own Claude plan. The unmodified macOS arm64 Claude Code 2.1.317 binary completed one live, no-tool turn under the owner’s native plan sign-in. Its rate-limit event reported that the turn used no overage.

## Release and native observations

The installed binary's SHA-256 was `09f153b46b5df9e8b3454716d682a91901de020cbca630f61dec1a015b32b5e9`. It matched the darwin-arm64 entry in Anthropic's release manifest. GPG verified the manifest signature against the published primary fingerprint `31DD DE24 DDFA B679 F42D 7BD2 BAA9 29FF 1A7E CACE`. macOS also verified the Anthropic PBC Developer ID signature with team ID `Q6L2SF6YDW`. [Anthropic release verification](https://code.claude.com/docs/en/setup#binary-integrity-and-code-signing)

Run the manual probe from the repository with the dev-host temporary directory configured.

```sh
eval "$(dev-host env --format sh)"
python3 tools/validation/probe_claude_code_macos.py
```

The probe stages and hash-checks one private copy before launching any child. All children use a cleared environment, empty user and project setting sources, an empty MCP configuration and an empty tool list. The macOS sandbox denies all network access and restricts writes to scratch. The probe sends only control requests, discards raw output and reports fixed classifications.

| Probe | Observed result |
| --- | --- |
| Existing native profile with Keychain access | `auth status` reported a claude.ai Max login on `firstParty`. The streaming child reported `Claude Ultra` without a token or API key source. |
| Same profile with native credentials unavailable to the child | The sandbox denied the Keychain service, execution of the Keychain helper and reads from the credential fallback file. Status reported signed out. The streaming child reported no token and acknowledged both initialization and an idle interrupt. |
| Fresh `CLAUDE_CONFIG_DIR` with Keychain access | Status and initialization reported signed out. The isolated directory did not borrow the existing sign-in. |
| Existing profile with `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST=1` | Status and initialization reported signed out. This flag removed visible native plan authentication on 2.1.317. |
| Unavailable native credential and invalid `ANTHROPIC_API_KEY` | Status selected the API key on `firstParty`. |
| Unavailable native credential and invalid `ANTHROPIC_AUTH_TOKEN` | Status reported `oauth_token` on `firstParty`. The streaming child identified the configured bearer source. |
| Unavailable native credential and inline `apiKeyHelper` | Status and initialization selected the helper even though the sandbox denied shell execution. This control omitted safe mode so Claude Code could load the test setting. |
| Unavailable native credential and an active synthetic federation profile | Status reported `oauth_token` on `firstParty`. Initialization reported `firstParty` without paid-plan metadata. With reads of that profile denied, status and initialization reported signed out. |

The credential-denial case is a local simulation. It exercises metadata and control messages when the existing native login is unavailable to the child. It leaves the account signed in and provides no evidence about remote refresh, expiry or revocation.

A dedicated `CLAUDE_CONFIG_DIR` has its own Keychain entry and fallback credential file on macOS. To keep native sign-in in that directory the owner signs in there through Claude Code. Console keyless and federation profiles use a separate Anthropic configuration directory. A production host still needs to confine that directory and alternate credential sources, handle effective managed settings, and preserve those restrictions for the lifetime of each turn. The adapter already requires a cleared environment and rejects ambiguous or alternate-source initialization metadata. [Native credential storage](https://code.claude.com/docs/en/authentication#credential-management) · [Anthropic profile location](https://platform.claude.com/docs/en/manage-claude/wif-reference#configuration-directory) · [SDK setting sources](https://code.claude.com/docs/en/agent-sdk/typescript#options)

## Personal account check

A separate manual check initialized a fresh, empty Git repository and launched the verified binary with a cleared environment, `CI=1`, empty setting sources, an empty MCP configuration, no tools, no browser integration and no IDE connection. Both the status command and the streaming child used safe and restricted modes. The host blocked direct network access, allowed writes only to scratch and denied reads from the default Anthropic profile directory. That directory was empty before launch.

The status command reported `claude.ai`, `firstParty` and `max`. The actual `-p --input-format stream-json --output-format stream-json` child acknowledged `initialize` and reported `firstParty` and `Claude Ultra`. It reported no API-key or bearer-token source. Anthropic identifies Ultra as the new name for Max 20x. Both observations support a native paid-plan sign-in. [Ultra plan](https://support.claude.com/en/articles/17728952-what-is-the-ultra-plan)

The operator opened Claude Code’s read-only `/usage` command in an already-trusted checkout. The screen reported that it could not load usage and offered a retry. After the sandbox allowed the macOS resolver socket and outbound HTTPS, a credential-free check reached the official API host. The native usage screen still returned the error and showed neither remaining quota nor usage-credit status. The operator changed no account settings. This initial check sent no smoke prompt. [Claude Code usage screen](https://code.claude.com/docs/en/costs)

## Live personal subscription turn

With the owner’s explicit authorization, the operator sent one prompt from another fresh Git checkout. The privately staged 2.1.317 binary ran with the restricted settings and credential isolation described above. The host allowed DNS and outbound HTTPS for the live request. Immediately before launch, native status again reported a first-party claude.ai Max login. The streaming child then acknowledged `initialize` with the `firstParty` provider, the `Claude Ultra` plan and no reported key or bearer source. Only then did the operator send the prompt to that same child. It advertised zero tools and zero MCP servers.

| Observation | Live result |
| --- | --- |
| Prompt and response | `Reply with exactly DW554_OK` produced `DW554_OK`. Claude Code reported success after one turn using `claude-haiku-5-5`. |
| Rate-limit event | `status=allowed`, `overageStatus=rejected`, `isUsingOverage=false`. The provider reported no overage use for this request. |
| Token usage | 2 input tokens, 659 cache-creation input tokens, 0 cache-read input tokens and 8 output tokens. |
| Cost estimate | Claude Code estimated USD 0.000136. The test collected no invoice or account debit. [Claude Code cost reporting](https://code.claude.com/docs/en/headless#pipe-data-through-claude) |
| Cleanup | After the successful terminal result with stdin closed, the child remained alive at the end of a two-second grace period. The host sent SIGKILL to its process group. The final process status was signal 9. |

The operator submitted one prompt, saw no retry event and made no changes to the account or usage-credit settings.

## Rust adapter qualification

The DevWorks adapter launches a child through `ProcessSupervisor` and uses its owned stdin, stdout, stderr and cancellation paths. It requests host permission decisions over private stdio, binds allow replies to the original tool arguments, and correlates terminal results to the submitted message UUID. A native host must supply the confined launch, authorize funding for the lifetime of each turn and verify settlement beyond the owned process group. The transport refuses inherited environments, alternate provider variables and ambiguous first-party account metadata.

A macOS arm64 test staged the published 2.1.317 binary and used the owner's native paid login with direct network access denied. Through the real supervisor, the child acknowledged initialization and an idle interrupt. The diagnostic host refused funding and the adapter stopped before writing a user prompt. The host could not verify descendants beyond the reaped group, so the caller received an explicit unresolved stop. The live Haiku turn above ran through the manual probe. This Rust test ran no inference.

Run the manual native control test with the signed binary installed and the owner's existing native login available.

```sh
DEVWORKS_TEST_CLAUDE_BINARY="$(command -v claude)" cargo test -p devworks-adapters --test claude_code -- --ignored
```

## DevWorks Chat and assignment fixtures

Native DevWorks tests open a scoped project Chat, persist two replies, reuse the native session on the second turn and reject duplicate dispatch. An Auto coordinator delegates the whole work item via its existing tool and resumes when the child returns its evidence. A separate case verifies that an uncertain result holds later prompts for reconciliation. These tests use a controlled hosted connector.

The headless desktop test uses the standard project Chat controls to select an offered model, display streamed text and saved history, stop a specific turn and resume. It also exercises a late update after Stop, a failed history read and retry, and a project switch with unavailable state. Its connector does not contact Claude.

Desktop connector fixtures use a supervised local subprocess, the native approval gateway and SQLite to exercise streamed output, usage, one exact human decision, proposal withdrawal, and verified or unresolved stop. The fixture commits Stop before delivering the in-memory signal and verifies that a prior approval can no longer be used. The normal Auto assignment test enables the project setting through trusted native ingress. The same setting save is refused through generic ingress and when desktop control is held or unknown.

The native desktop composition enables the hosted route only after the live native host is qualified. The direct Claude subscription option continues to use its existing route.

## Outstanding acceptance

**AC1.** The owner’s clarification settled the scope of this personal-use qualification. Anthropic permits plan sign-in to the unmodified binary and separately publishes conditions for offering Claude Code in a product. The live turn established native plan sign-in, a successful response and a provider report of no overage for that request. The offline probe showed why the host must exclude alternate credentials and refuse unknown funding before sending work. Remote expiry and revocation with a competing credential remain unverified. [Anthropic conditions](https://code.claude.com/docs/en/legal-and-compliance#can-customers-offer-claude-code-in-their-products) · [Credential precedence and expiry](https://code.claude.com/docs/en/authentication#after-the-login-expires)

Usage credits can automatically fund a request once the account reaches its included limits. Anthropic documents an account-wide toggle and a usage view that can show cached values when its request fails. The earlier native usage check returned an error. The SDK initialization and account fields describe credentials and the plan. They carry no authorization for a specific turn to use only included usage, and the single live rate-limit event arrived after dispatch. The CLI’s budget cap uses a client-side estimate and can be exceeded. Anthropic’s newer `enforceAnthropicSignIn` is a managed identity policy requiring Claude Code 2.1.329 or later. The account ledger and a durable no-overage setting remain unverified. [Plan funding](https://support.claude.com/en/articles/15036540-use-the-claude-agent-sdk-with-your-claude-plan) · [Usage credits](https://support.claude.com/en/articles/12429409-manage-usage-credits-for-paid-claude-plans) · [Usage view](https://code.claude.com/docs/en/costs#when-the-usage-request-fails) · [SDK account metadata](https://code.claude.com/docs/en/agent-sdk/typescript#accountinfo) · [CLI budget cap](https://code.claude.com/docs/en/cli-reference) · [Managed sign-in enforcement](https://code.claude.com/docs/en/settings-reference#enforceanthropicsignin)


**AC2.** The live turn selected the Haiku alias and produced a terminal answer over streaming JSON. Live application Chat, incremental answer display, exact tool approvals, in-flight cancellation, resume and process-tree quiescence still require validation. The production host needs to enforce the configured file, network and process policy for the entire runtime. The documented Claude Code Bash sandbox applies to shell commands. Direct file tools, hooks, and MCP require their own enforcement. [Claude Code programmatic interface](https://code.claude.com/docs/en/headless) · [Claude Code sandbox scope](https://code.claude.com/docs/en/sandboxing)

**AC3.** The whole-assignment fixture exercises DevWorks’ normal handoff with a controlled hosted connector. Live parent handoff, duplicate and stale terminal events, and reconciliation after an interrupted effect still need verification on the qualified runtime.
