# Embeddings & decisions settings

The **Embeddings & decisions** page holds models with one specific job. They are kept apart from the chat tiers.

## Embedding spaces

An embedding space is one embedding model on one connection, with a fixed vector shape. Search indexes are built with the space you select. Nothing is selected automatically.

1. Add an embedding endpoint on the [Provider connections](help:settings-connections) page.
2. Select **Add** beside **Add an embedding space**. Choose the connection, the upstream model and the number of dimensions, then select **Create embedding space**. This sends nothing to the provider.
3. Open the new space and select **Qualify (may incur usage)**. DevWorks sends one fixed test sentence through the connection and records its usage.
4. Select **Use**. **Stop using** clears the selection.

Conventions search needs the Cosine distance. See [Routing](help:routing-context) for when a space stops applying.

## Use a SystemOne decision model

Under **SystemOne decisions**, select **Add** beside **Add a decision model** and enter the upstream ID from a SystemOne connection's model inventory. Select the question types and media that model supports. To make the model eligible for automatic allocation, select **Include in decision pool** and set its input, question and batch limits.

Open **Run a decision** and fill in the request JSON. Use `"usePool": true` to allocate an eligible pool model. For an exact request, supply `modelId` and `expectedModelRevision` instead of `usePool`. Choose **Check decision result** to read the status of the recorded request. Treat returned answers and provider usage as untrusted observations. If the outcome is uncertain, check the recorded request before starting another.

See [Provider connections](help:settings-connections), [Usage](help:usage) and [Recovery](help:recovery).
