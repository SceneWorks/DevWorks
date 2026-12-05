# Provider connection setup and credential recovery

The **Provider connections** page lists accounts and endpoints with their status. Open a row to see its last test, credential, billing, endpoint and available actions. A connection that needs sign-in opens by itself. Select **Add** beside a kind of connection to open its form.

Provider connections are separate from tier membership, model metadata, and prices. Add the intended profile with its exact endpoint, give it a useful name, and use the native credential/sign-in controls. Inspect its status and last successful model discovery before using it.

## Profiles and credentials

OpenAI Responses and Anthropic Messages API profiles use API keys. Anthropic API requests use the pinned versioned API profile and are billed separately from your Claude plan. Codex subscription uses device-code sign-in.

Compatible Chat and Embedding accept configured local or remote endpoints, including keyless local services where supported. Plain HTTP is an explicit compatible/local configuration exception, not a downgrade for subscription/API profiles.

## Claude Code and Antigravity accounts

On Apple silicon, open **Provider connections** in **Settings** and go to **CLI accounts** to check either account. Choose **Sign in or repair**, copy the command, and run it in Terminal. Claude Code signs in to its DevWorks profile. Antigravity signs in through Google's CLI with a personal Google account. Select **Check account** after you finish. Install Claude Code 2.1.336 or the supported Antigravity CLI if DevWorks reports the installation is unavailable, then restart DevWorks.

Turn off **Usage credits** in Claude to use the included plan. DevWorks checks that setting before each hosted Claude prompt. The Antigravity account check verifies the plan reported by Google's CLI. Project Chat checks that the account can be used for the selected worktree.

Choose **Prepare project worktree** under **Project Chat**, then choose an available model to start an interactive session in that worktree. Enable delegation for the CLI in the project's settings to let DevWorks Auto hand it an assigned task. Tool permissions apply to the session's checkout.

The former direct Claude subscription connection now shows **Retired**. Its connection and model records, chat history, and usage history remain available. To keep using a conversation that pinned the old connection, choose a different named model. To use your subscription in Claude Code, start a new Project Chat after preparing its worktree.

## Default endpoints

| Profile | Default base endpoint |
| --- | --- |
| Codex subscription Responses | `https://chatgpt.com/backend-api/codex` |
| Anthropic API Messages | `https://api.anthropic.com` |
| OpenAI API Responses | `https://api.openai.com/v1` |
| OpenRouter Chat | `https://openrouter.ai/api/v1` |
| Compatible Chat | `http://localhost:11434/v1` |
| Compatible Embedding | `http://localhost:11434/v1` |
| SystemOne decision | `http://localhost:8000/v1` |

Enter the endpoint serving your configured upstream models. Endpoint, profile or account changes can invalidate credential bindings. A local-free billing control defaults off and requires your explicit choice.

## Refresh and edit safely

OAuth refresh is shared per connection. A network failure is availability trouble, not automatic credential revocation. Reauthentication-required means the current credential needs attention. Secret-store locking or access denial can make credentials temporarily unavailable; inspect the native facility status. Session-only secret storage does not persist credentials across restart.

Model inventories refresh hourly/manual/on overdue reopen. A failed/malformed/partial refresh keeps the last complete inventory. Missing models remain configured but unavailable. Refreshing inventory must not overwrite a human's concurrent name/endpoint/policy edit. Retain your draft on conflict and explicitly rebase it.

OpenRouter allow/exclude patterns, cost tier and provider-routing constraints remain attached to that connection and are sent on every qualified request. Never replace a subscription credential with an API key automatically. See [Routing](help:routing-context), [Approvals](help:approvals), and [Recovery](help:recovery).

## Remove a connection

Select **Remove connection**. If discovered models are bound to the connection, DevWorks shows how many it will remove. Select **Remove connection and models** to confirm. If the bindings change before you confirm, open **Remove connection** again to review the current list.

Before removing the connection, open the models you configured for it on the [Models](help:settings-models) page and choose another connection, or **Any … connection**. Change a decision model's connection on the [Embeddings & decisions](help:settings-embeddings) page.
