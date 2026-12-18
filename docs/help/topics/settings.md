# Settings: find, change and save

Settings has fifteen pages in the menu on the left: **General**; under Models, **Provider connections**, **Models**, **Tiers & Auto** and **Embeddings & decisions**; under Agents, **Roles & skills**, **Access & safety**, **Tools & web**, **MCP & add-ons** and **Limits & watchers**; under Code, **Repositories**, **GitHub** and **Review & delivery**; under Data, **Knowledge** and **Storage & backup**. **Help** on a page opens the topic for that page.

## Find something

Type in **Search settings**. The search covers every page: settings, connections, models, the MCP servers of the workspace and of the current project, and the other things on the pages. The menu shows how many matches each page has. Change an ordinary setting in its result. Select **Show** to open anything else on its page. The results say when a list is still being read or could not be read.

## Read a row

Each setting is one row: what it is, one line on what it does, and its control. Open the arrow for the full description, the default, the value in effect and where it comes from, the scopes it can be set for, when a change takes effect, and its key. **Changed** marks a value that differs from the default. Settings that few people change are folded under **Advanced**. Values under **Fixed by DevWorks** are shown for information and cannot be changed, even under Full access.

Times and sizes use readable units. A number that does not come to a whole stored unit is refused rather than rounded.

## Save once

The bar below the page counts every unsaved change and names the pages they are on. **Save changes** saves the settings, the changed models, the repository indexing sources and the incoming MCP connections together. **Validate** checks the settings without saving. **Discard all** drops every change the bar counts, except one whose save is not confirmed yet.

Each part is saved by itself, so one that is refused does not stop the others. It stays unsaved with the reason on its row. If the stored value changed while you edited it, the row says so: what you did not edit now shows the stored value, and saving again keeps your change. Unsaved changes stay when you leave the page or restart DevWorks.

An uncertain save keeps the original command. Select **Confirm outcomes** to check it. DevWorks does not send that part a second time before its outcome is known.

Credentials, provider connections, decision models, the access of connecting apps, MCP servers, roles and skills have their own save buttons in their rows. Do not place credentials in ordinary setting text. Use the credential fields, so the secret stays in the secret store and only a reference to it enters settings and history.

## Scopes and proposals

The Settings screen changes the workspace value. A project's repository base directory and container runtime are set in **All projects**, and every repository-scoped delivery setting also on a repository in the **Repositories** screen (see [Review & delivery settings](help:settings-Delivery)). A setting resolves from the workspace to the project, and delivery settings also to the repository. Resetting an override restores the wider value.

Agents use the same validation and revision checks. A change an agent proposes takes effect only after the decision it needs. Changing a setting does not install the component it describes.

See the [Complete settings reference](help:settings-reference), [Permissions](help:permissions), [App updates and restart](help:app-updates) and [Recovery](help:recovery).
