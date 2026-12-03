# Tiers & Auto settings

The **Tiers & Auto** page decides which model handles which size of work. Each of **Max**, **High**, **Mid** and **Low** lists model IDs, separated by commas. Eligible models of a tier take turns. Use a latest-version name such as `sol-latest`, and you never have to update the list.

The defaults are Max: fable-latest and astra-latest; High: opus-latest and sol-latest; Mid: sonnet-latest and terra-latest; Low: haiku-latest and luna-latest. A name in a tier does not make a model available. Its connection, whether it is enabled, its constraints, current capabilities, effort and cooldown still decide. The [Models](help:settings-models) page shows what can be used now. Model names must not encode effort.

## DevWorks Auto

Choose **DevWorks Auto** in the conversation route selector. To apply it by default to new managed assignments, turn on **DevWorks Auto for new sessions** on the **Tiers & Auto** page. Open **DevWorks Auto rubric** to see how the classifier chooses Low, Mid, High, or Max.

The first assignment supplies the prompt and its role or task context. DevWorks tries eligible SystemOne models first, then eligible Low models. It saves the selected tier for the session. If a generation model becomes unavailable, DevWorks can choose another eligible model in that tier. OpenRouter Auto and Auto Beta are separate route choices.

## Save the change

Change the values you want, on as many pages as you like, then select **Save changes** in the bar below the page. Open the arrow on a setting for its full description, its default, the value in effect, when a change takes effect, and its key. See [Settings](help:settings) for conflicts and uncertain saves, the [Complete settings reference](help:settings-reference) for every key, and [Permissions](help:permissions).
