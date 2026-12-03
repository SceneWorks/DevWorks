# GitHub settings: account and synchronization

The **GitHub** page holds the account and what DevWorks keeps in step with it. Enter the credential in **GitHub credential**, then select **Verify** on **GitHub.com account**. Open that row to read the authorization and the scopes GitHub reported, or to disconnect. **Repositories on GitHub** finds the repositories the account can reach, for one organization if you enter a filter.

Keep the workspace GitHub.com credential in the native secret facility (`github.credential`); granted token scopes and authorization errors are inspectable without exposing the token, and local Git transport credentials remain independent of the GitHub API credential. DevWorks synchronizes personal and organization repositories through conditional paginated polling without opening a public webhook endpoint.

## Synchronization, triage, and authority

- **Watch for changes** (`github.pollForChanges`): Observes default-branch ref updates, pull requests, exact-head checks, and reviews. Default-branch advances queue incremental baseline indexing independently of agent notifications.
- **Import open issues** (`github.importOpenIssues`) and **Issue triage interval**, under **Advanced** (`github.issueTriageIntervalSeconds`): Imports open issues on connect and newly reported issues thereafter through an app-wide persisted admission clock (30 minutes at first, without catch-up bursts after restarts). Shared-repository issues route across candidate projects. Bug reports are verified before automatic work starts only when a trusted check in `.devworks/github-checks.json` from the indexed commit reproduces the failure inside a network-disabled container; feature requests and unverifiable reports raise an in-app notification for human decision.
- **Receive linked issue updates** (`github.syncLinkedIssueFields`): Appends remote clarifications as evidence without silently overwriting local plans, stages an approval when remote edits expand or conflict with local scope, preserves human pauses across remote reopenings, retires unstarted unreproducible bugs when closed remotely while keeping started fixes and feature requests under local control, and posts a resolution summary before closing a remote issue only once every active obligation is verified with its merged pull request observed.

## Save the change

Change the values you want, on as many pages as you like, then select **Save changes** in the bar below the page. Open the arrow on a setting for its full description, its default, the value in effect, when a change takes effect, and its key. See [Settings](help:settings) for conflicts and uncertain saves, the [Complete settings reference](help:settings-reference) for every key, and [Permissions](help:permissions). Also see [Standalone issues](help:issues) and [Git and delivery](help:git-delivery).
