# Limits & watchers settings

The **Limits & watchers** page says how many agents run, when context is compacted, and how waiting works.

**Most subagents** starts at 10 ordinary worker slots for each feature and standalone issue. Feature coordinators have one reserved slot for independent plan review. Resource availability and permissions can still restrict dispatch. **Compact context at** starts at 80% full; its row shows the range it allows. An open conversation can belong to an inactive worker.

**Backup check** checks unfinished watchers again by a separate path, so a missed result still reaches its agent. How often it runs, and how long a polling watcher keeps checking, are under **Advanced**. See [Watchers](help:watchers).

## Save the change

Change the values you want, on as many pages as you like, then select **Save changes** in the bar below the page. Open the arrow on a setting for its full description, its default, the value in effect, when a change takes effect, and its key. See [Settings](help:settings) for conflicts and uncertain saves, the [Complete settings reference](help:settings-reference) for every key, and [Permissions](help:permissions).
