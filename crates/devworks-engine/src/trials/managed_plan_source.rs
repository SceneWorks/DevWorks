use super::*;
use devworks_core::protocol::{
    data::{DataScope, GraphPage, GraphQuery, GraphReadRequest, GraphResult, ViewSelection},
    records::CodeSourceSelection,
    results::{DomainQueryReply, OperationResult},
};
impl ManagedProfile {
    /// Read as the original native reviewer. Only authenticated published source spans can
    /// enter the disposable session, and the grade's reserved files remain private.
    pub async fn read_plan_source(
        &self,
        parent: Arc<crate::Runtime>,
        mut request: GraphReadRequest,
    ) -> Result<GraphPage, StorageError> {
        if parent.store().info().store_id != self.key.parent_store
            || request.current.is_some()
            || request.cursor.is_some()
        {
            return Err(StorageError::ScopeDenied);
        }
        self.revalidate().await?;
        let (viewer, allowed) = self.plan_source_authority().await?;
        let child_actor = self.actor.clone();
        let enabled = store::read(&self.opened.store, move |s| {
            crate::plan_review::source_enabled(s.work(), &child_actor)
        })
        .await?;
        if !enabled {
            return Err(StorageError::ScopeDenied);
        }
        let DataScope::Project { project_id } = &mut request.scope else {
            return Err(StorageError::ScopeDenied);
        };
        if project_id != &self.local.project && project_id != &self.key.project {
            return Err(StorageError::ScopeDenied);
        }
        *project_id = self.key.project.clone();
        let Some(ViewSelection::Exact { view_ids }) = &request.view else {
            return Err(StorageError::ScopeDenied);
        };
        if view_ids.is_empty() || view_ids.iter().any(|id| !allowed.contains(id)) {
            return Err(StorageError::ScopeDenied);
        }
        let GraphQuery::Source {
            selection: Some(selection),
            ..
        } = &request.query
        else {
            return Err(StorageError::ScopeDenied);
        };
        let case = self.request.case.private_snapshot();
        let hidden = &case.grade.private_resources;
        let declared = |repo: &Id, path: &str| {
            case.source_files
                .get(repo.as_str())
                .is_some_and(|paths| paths.contains(path))
        };
        if case.source_files.is_empty() {
            return Err(StorageError::ScopeDenied);
        }
        if let CodeSourceSelection::File {
            repository_id,
            path,
            ..
        } = selection
            && !declared(repository_id, &path.0)
        {
            return Err(StorageError::ScopeDenied);
        }
        if let CodeSourceSelection::File { path, .. } = selection
            && hidden.contains(&Resource::File(path.0.clone()))
        {
            return Err(StorageError::ScopeDenied);
        }
        let mut wire = serde_json::to_value(&request).map_err(|_| StorageError::ScopeDenied)?;
        wire["schemaRevision"] = json!(3);
        let page = tokio::task::spawn_blocking(move || {
            match parent.query(&viewer, "code.source", wire.to_string().as_bytes()) {
                Ok(DomainQueryReply::Result {
                    result: OperationResult::CodeSource { value },
                    ..
                }) => Ok(value),
                _ => Err(StorageError::ScopeDenied),
            }
        })
        .await
        .map_err(|_| StorageError::ViewUnavailable)??;
        let GraphResult::SourceText { value } = &page.result else {
            return Err(StorageError::ScopeDenied);
        };
        let location = &value.source;
        let repo = &location.snapshot.repository_id;
        let path = &location.unit_key.0;
        if !declared(repo, path)
            || case
                .files
                .get(path)
                .is_none_or(|text| sha256_hex(text.as_bytes()) != location.source_digest.as_str())
            || page.view.as_ref().is_none_or(|set| {
                set.views.is_empty()
                    || set.views.iter().any(|v| !allowed.contains(&v.view_id))
                    || !set.views.iter().any(|v| &v.snapshot.repository_id == repo)
            })
        {
            return Err(StorageError::ScopeDenied);
        }
        if hidden.contains(&Resource::File(value.source.unit_key.0.clone()))
            || hidden.contains(&Resource::File(value.source.path.0.clone()))
        {
            return Err(StorageError::ScopeDenied);
        }
        self.revalidate().await?;
        self.plan_source_authority().await?;
        Ok(page)
    }
}
