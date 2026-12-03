# Knowledge settings

The **Knowledge** page says how documents are read, when a lesson becomes a rule, and how large a search page is.

**Read scanned documents** starts on, but actual extraction first needs a supported document reader and a qualified routed vision producer. **Vision models** lists the model IDs to try, in order. With none, DevWorks uses the session's eligible pinned model, then the Low tier. Offline lexical retrieval does not need a model. **A lesson becomes a rule after** starts at three distinct source events and inherits Workspace then Project; direct user-origin lessons take effect immediately. An inferred rule taking effect by recurrence is not a separate approval workflow. **Search page size** (8,000 by default, under **Advanced**) sets how many approximate tokens of claim text one Knowledge search page holds for an agent that names no budget, and **Largest search page** (32,000 by default) bounds what any caller, a person or an agent, may name (a budget outside the range is refused); both inherit Workspace then Project. Searching in the app has no token limit.

## Save the change

Change the values you want, on as many pages as you like, then select **Save changes** in the bar below the page. Open the arrow on a setting for its full description, its default, the value in effect, when a change takes effect, and its key. See [Settings](help:settings) for conflicts and uncertain saves, the [Complete settings reference](help:settings-reference) for every key, and [Permissions](help:permissions). Also see [Documents and retrieval](help:documents-retrieval).
