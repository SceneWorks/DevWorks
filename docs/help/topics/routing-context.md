# Models, routing, and context boundaries

All application inference must use the shared router: conversations, planning, review, compaction, titles, vision, semantic work, embeddings, and package/MCP-initiated inference when those producers are installed. Configuring a connection or having a provider-shaped DTO does not establish that the corresponding runtime is qualified.

Claude subscription access runs through hosted Claude Code in project Chat and explicitly enabled Auto delegation. When a native Chat pin points to the retired direct Claude subscription connection, DevWorks keeps the pin visible and asks you to choose a route before sending again. See [Provider connections](help:settings-connections).

## Select identity and effort

A tier is a configured pool; a named model identifies a concrete catalog entry or supported family alias. Session routing pins the selected model and connection. An eligible replacement can become the persistent pin after failover; recovery of the old model does not silently switch it back. Explicit effort is independent of tier and cannot disappear on failover. Unknown image, tool, structured-output, embedding, effort, or cache support is not inferred from a provider brand or compatible URL.

The eight stable family aliases are astra-latest, sol-latest, terra-latest, luna-latest, fable-latest, opus-latest, sonnet-latest, and haiku-latest. Each selects the highest listed numeric version within its configured profile/connection/namespace. A concrete pin preserves its exact upstream snapshot rather than following an edited catalog row. A missing model becomes unavailable without destroying user settings; a returning model does not re-enable one the user disabled.

Provider lists refresh hourly while open, manually, and when overdue after reopening. A failed or incomplete refresh preserves the last complete inventory. Subscription and API billing never cross automatically. OpenRouter's exact upstream IDs `openrouter/auto` and `openrouter/auto-beta` retain distinct provider plugins. They are distinct from DevWorks Auto classification; a listed Auto option is not proof that first-turn classification is installed.

SystemOne decisions use an exact configured model ID or the separate decision pool. The pool allocates each new request across eligible models and keeps its position across restarts. A recorded request keeps its allocation on replay. See [Embeddings & decisions](help:settings-embeddings).

## Context and caching

Native tool calls/results and required opaque continuation retain exact identity and order. A change of connection/account/profile/model/epoch cannot reuse foreign opaque material. Provider caching is optional and endpoint/model/access-specific. Stable prefixes help reuse but cannot override new instructions, disabled tools, required compaction, or correctness. The compaction threshold preference is 80%; an unavailable compaction runtime is not emulated.

## Embedding spaces

An embedding space is the saved identity of one embedding model on one connection: its account, endpoint, the actual upstream model and the encoder settings. Vectors from different spaces are never mixed. A new space is only a candidate. It is not used for search, and it costs nothing, until you take these steps on the [Embeddings & decisions](help:settings-embeddings) page:

1. **Create** the space on a connection.
2. **Qualify** it. DevWorks sends one fixed test sentence through the connection and records what came back. This is a real inference request, so a paid connection records usage and cost. A failed or unknown attempt does not qualify the space.
3. **Use** a qualified space. This is a separate, revisioned choice. **Stop using** clears it.

Renaming a model, changing its tariff or refreshing a credential does not change the space. A different account, endpoint, upstream model or encoder setting does, and old vectors are not reused for it. If the connection becomes unavailable, the selection stops applying and the saved facts remain. No paid route is picked automatically, and the first conversation never starts one. `router.embedding_spaces` reports the status of the spaces for a scope.

## Qualified local adapters

A qualified local Qwen harness adapter is offered only as an **opt-in named route** behind the shared router on an admitted native DevWorks installation. DevWorks never automatically switches a session off its base route and never adds an adapter route to a default tier. You can select the base model route again at any time.

Each offered installed configuration is verified against four required gates before it can be selected:

1. **Published serving qualification matrix**: the exact runtime tag, backend, platform, base model snapshot (`config.json` SHA-256), and build tier must match a qualified matrix entry. Qwen 4 supports `q4`, `q8`, and `bf16` builds; Qwen 3.8 supports `bf16` builds only (`q4` and `q8` are refused).
2. **Paired sealed comparison qualification**: an accepted sealed-comparison report with a `Qualified` verdict must bind the exact base model snapshot, adapter digest, and offered native build, including passing build-parity evidence whenever evaluation ran on a different build.
3. **Installed-build qualification**: an accepted installed-build receipt must bind the exact local build digest, platform, runtime tag, and backend.
4. **Capability witnesses**: the exact installed configuration must carry passing witnesses for tools, reasoning, structured output, images, and clean cancellation.

If any requirement is missing, mismatched, revoked, or fails verification, the adapter combination stays unavailable with a concrete reason in routing status and Settings, and dispatch is refused fail-closed. Qualified adapter routes run on an enabled local-free (`LocalFree`) connection, keep strict weight and KV-cache isolation between overlapping base and adapted requests, and re-verify durable qualification, base configuration SHA-256, and adapter artifact digests when reloading after eviction or after restart.

See [Connections](help:settings-connections), [Usage](help:usage), and [Provider adapter SDK](help:sdk-provider).
