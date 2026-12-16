//! Resolve retained Dreaming action bodies and their exact graph views.
use crate::ports::storage::{DreamRunRow, DreamingRead, StorageError};
use crate::protocol::Id;

pub fn prior_action(
    repo: &dyn DreamingRead,
    run: &DreamRunRow,
    index: i64,
) -> Result<crate::ports::storage::DreamActionRow, StorageError> {
    let mut next: Option<Id> = Some(run.id.clone());
    while let Some(id) = next {
        let row = repo
            .dream_run(&id)?
            .filter(|row| row.scope == run.scope)
            .ok_or(StorageError::ViewUnavailable)?;
        if let Some(action) = repo
            .dream_actions(&id, index.checked_add(1), 1)?
            .into_iter()
            .find(|action| action.position == index)
        {
            return Ok(action);
        }
        next = row.continued_from;
    }
    Err(StorageError::ViewUnavailable)
}

/// Project, repository and published view that authorized a retained graph result.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DreamGraphView {
    pub project: crate::protocol::ProjectId,
    pub repository: Id,
    pub view: Id,
}

impl DreamGraphView {
    pub(crate) fn member(
        &self,
        read: &dyn crate::ports::storage::ProjectRead,
    ) -> Result<bool, StorageError> {
        Ok(read
            .repository_projects(&self.repository)?
            .contains(&self.project)
            && read
                .repository(&self.repository)?
                .is_some_and(|r| r.lifecycle == "Active"))
    }
    pub(crate) fn published(
        &self,
        read: &dyn crate::ports::storage::IndexRead,
    ) -> Result<bool, StorageError> {
        Ok(read
            .published(&self.repository)?
            .is_some_and(|p| p.view_id == self.view))
    }
}
pub fn graph_views_current(
    tx: &mut dyn crate::ports::storage::WriteTransaction,
    views: &std::collections::HashSet<DreamGraphView>,
) -> Result<bool, StorageError> {
    for view in views {
        if !view.member(tx.projects())? || !view.published(tx.indexing())? {
            return Ok(false);
        }
    }
    Ok(true)
}
/// A historical fragment can refer to another fragment. Follow the immutable action
/// chain to the original result before authorizing its bytes.
pub fn receipt_graph_views(
    repo: &dyn DreamingRead,
    row: &DreamRunRow,
    receipt: &crate::ports::storage::DreamActionRow,
) -> Result<std::collections::HashSet<DreamGraphView>, StorageError> {
    let mut owned;
    let mut current = receipt;
    let mut seen = std::collections::BTreeSet::new();
    while current.action["tool"] == "dream_read_prior"
        && current.action["result"].get("error").is_none()
    {
        let index = current.action["arguments"]["action_index"]
            .as_i64()
            .ok_or(StorageError::ViewUnavailable)?;
        if !seen.insert(index) {
            return Err(StorageError::ViewUnavailable);
        }
        owned = prior_action(repo, row, index)?;
        current = &owned;
    }
    let mut views = std::collections::HashSet::new();
    let data = &current.action["result"];
    if data.get("error").is_some() {
        return Ok(views);
    }
    let mut add =
        |repository: &serde_json::Value, view: &serde_json::Value| -> Result<(), StorageError> {
            views.insert(DreamGraphView {
                project: row
                    .scope
                    .project()
                    .cloned()
                    .ok_or(StorageError::ScopeDenied)?,
                repository: serde_json::from_value(repository.clone())
                    .map_err(|_| StorageError::ViewUnavailable)?,
                view: serde_json::from_value(view.clone())
                    .map_err(|_| StorageError::ViewUnavailable)?,
            });
            Ok(())
        };
    match current.action["tool"].as_str() {
        Some("dream_read_source") => add(
            &data["view"]["snapshot"]["repositoryId"],
            &data["view"]["viewId"],
        )?,
        Some("dream_search_graph") => {
            for node in data["items"]
                .as_array()
                .ok_or(StorageError::ViewUnavailable)?
            {
                add(&node["repositoryId"], &node["viewId"])?;
            }
        }
        _ => {}
    }
    Ok(views)
}
