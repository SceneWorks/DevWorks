# Models settings

The **Models** page lists every model your connections offer. A connection finds them by itself when you add it and refreshes them every hour.

- **Latest versions** are names that always use the newest version of a model. Use them in [Tiers & Auto](help:settings-Routing), and you never have to update a tier.
- The models you can use now follow, under the connection that serves them.
- **Not available yet** is folded. Each model there says what it is missing, such as a connection for it.

## Change a model

Switch a model off to stop DevWorks from using it. Open its arrow to correct the number of context tokens, or to bind the model to one connection instead of any connection of its kind. Save with **Save changes** in the bar below the page. If a model changed elsewhere meanwhile, its row says so; see [Settings](help:settings).

Select **Add a model by hand** for a model your provider does not list. Enter its ID, name and upstream model, and choose its effort levels and whether it reads images and uses tools. A model added by hand is not available until its connection serves it.

See [Provider connections](help:settings-connections), [Routing](help:routing-context) and [Usage](help:usage).

## Local models

On installations with a supported local runtime, Models lists the official Qwen 4 Q4, Q8 and BF16 snapshots, followed by Qwen 3.8 BF16. Each row shows the artifact and original publisher repositories and revisions, the license, exact file sizes, estimated load memory, and the scope of a measured peak. The recommendation uses the available memory reported for this computer. Prompts, images, and other running work can change the memory needed during generation.

Choose **Download** or **Import folder** on the exact build you want. An import accepts a prepared snapshot directory or its pinned Hugging Face cache snapshot. DevWorks verifies the files before keeping its own copy under the install location shown on the page. Use fast local storage for Qwen 4. It reads its lookup table during generation.

**Check files** verifies the selected snapshot locally. The page shows the last recorded status without scanning every installed model. **Disable** keeps a model and its identity. If files are missing or invalid, choose a repair action on that build to restore the same identity. Installing a snapshot does not add it to a routing tier.
