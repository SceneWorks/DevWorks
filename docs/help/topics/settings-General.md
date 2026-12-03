# Repositories settings: folders, indexing and containers

The **Repositories** page says where code lives on this computer, what is indexed, and what runs it.

## Location

**Clone new repositories into** is the base folder for new clones. Its default is `~/DevWorks/Repositories`. Changing it never moves a repository you already have. A project can use its own folder; set it in **All projects**. The row says when the folder does not exist or is not mounted. Register or inspect a repository to change its managed association, not its files.

## Indexing

Open **Indexing sources** to choose the structural languages, the semantic packs, the exclusions and the largest file to read. An empty language list reads every language with a grammar. Exclusions are globs over repository paths, `repository:<name>` or `group:<directory>`, one on each line. **Find repositories** looks under the base folder and each project's own. **Indexing runs** opens progress, failures and diagnostics; see [Indexing](help:indexing).

**After writing repository documentation** chooses what DevWorks asks for once documentation is written: stage, commit, or commit and push. Commits and pushes still get their normal review.

## Containers

**Container runtime** names Docker, Podman or Apple. **Runtime health** says whether the chosen runtime can be used right now, and what each one supports. DevWorks never switches to another runtime by itself. See [Container runtime preferences](help:settings-Containers).

## Save the change

Change the values you want, on as many pages as you like, then select **Save changes** in the bar below the page. Open the arrow on a setting for its full description, its default, the value in effect, when a change takes effect, and its key. See [Settings](help:settings) for conflicts and uncertain saves, the [Complete settings reference](help:settings-reference) for every key, and [Permissions](help:permissions).
