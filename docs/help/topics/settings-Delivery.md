# Review & delivery settings

The **Review & delivery** page says what has to happen before work is merged, released or deployed.

The page sets the workspace value of **Auto-merge**, **Review final pull requests**, **Publish releases** and **Deploy**. A project's value replaces the workspace's, and a repository's replaces its project's. Select a repository in the **Repositories** screen to see each value in effect and where it comes from. There you can set **Auto-merge**, **Publish releases**, **Deploy**, **Review final pull requests**, **Review rounds**, **Wait for the review bot** and **GitHub review bot ID** for that repository only. Select **Use the project value** to clear a repository's own value, then save.

**Publish releases** and **Deploy** each start as Ask me for agents. Automatic permits the action under the agent's current permissions. Off prevents the action. Each release or deployment requires its own permission.

**Review rounds** can lower the number of automated reviews. Feature pull requests allow up to five rounds, and standalone pull requests up to three. The wait for the review bot and the bot's ID are under **Advanced**. Independent local review of every feature task is fixed by DevWorks.

## Save the change

Change the values you want, on as many pages as you like, then select **Save changes** in the bar below the page. Open the arrow on a setting for its full description, its default, the value in effect, when a change takes effect, and its key. See [Settings](help:settings) for conflicts and uncertain saves, the [Complete settings reference](help:settings-reference) for every key, and [Permissions](help:permissions). Also see [Git and delivery](help:git-delivery).
