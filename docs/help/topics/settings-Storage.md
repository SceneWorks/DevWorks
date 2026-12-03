# Storage & backup settings

The **Storage & backup** page backs up the workspace, brings work in, and limits what is kept. Open **Import work history** to bring selected work in from another tracker; see [Import](help:work-imports).

Artifact location and explicit-deletion retention are harness-enforced. **Storage limit per project** starts as no limit; an empty field means no limit; reaching a configured limit refuses new saves rather than deleting existing originals. **Largest artifact file** is separate. Logs and ended overlay records have their own bounded retention.

## Back up, restore, or verify the workspace

Open **Workspace backup and restore** to create a verified manual backup or review a backup before restoring it. Select **Verify current migration ledger** to check the active store against the versions and checksums shipped with DevWorks. See [Data roots, retention, backup, and restore](help:storage-lifecycle) for the restore and reactivation steps.

## Review operational retention

Open **Operational retention**. Select a record type, minimum age, and batch size, then preview. Review the cutoff, exact record IDs and revisions, and the reasons held records are kept. Confirm before the preview expires. You can cancel a queued removal and reopen the panel to see its outcome, including after restarting DevWorks.

Operational retention protects authored and referenced records. Each confirmation acts on the reviewed batch. If a candidate changes or becomes protected, request a new preview. Documents, artifacts, and published search views are outside these removal actions.

## Save the change

Change the values you want, on as many pages as you like, then select **Save changes** in the bar below the page. Open the arrow on a setting for its full description, its default, the value in effect, when a change takes effect, and its key. See [Settings](help:settings) for conflicts and uncertain saves, the [Complete settings reference](help:settings-reference) for every key, and [Permissions](help:permissions).
