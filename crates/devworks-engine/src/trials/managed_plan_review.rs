//! A trial reviewer can request only the live source reviewer's exact published views.
use super::*;
use devworks_core::protocol::{
    data::{DataScope, GraphPage, GraphQuery, GraphReadRequest, GraphResult, ViewSelection},
    records::CodeSourceSelection,
    results::{DomainQueryReply, OperationResult},
};

impl ManagedProfile {
    async fn plan_source_authority(&self) -> Result<(InvocationContext, Vec<Id>), StorageError> {
        let (person, assignment, ids, parent) = (
            self.request.person.clone(),
            self.request.assignment.clone(),
            self.owner.ids.clone(),
            self.owner.parent.clone(),
        );
        let frozen = self.original_assignment.clone();
        store::read(&self.owner.parent, move |s| {
            let current = FrozenAssignment::capture(s, &person, &assignment)?;
            if !current.current_for(&frozen)? || current.source_redirect.is_none() {
                return Err(StorageError::ScopeDenied);
            }
            let Some(IndependentReview::Plan { attempt, .. }) = &current.independent_review else {
                return Err(StorageError::ScopeDenied);
            };
            if !attempt.source_phase || attempt.source_views.is_empty() {
                return Err(StorageError::ScopeDenied);
            }
            let (agent, session, activation, epoch) = current.agent(s)?;
            Ok((
                AgentLauncher::turn_context(
                    &*parent,
                    &*ids,
                    session,
                    agent.assignment_id,
                    activation,
                    epoch,
                ),
                attempt.source_views.clone(),
            ))
        })
        .await
    }

    /// Advance the existing child session only after its own native report requests source
    /// and the original review's independent source permission has been authenticated.
    pub async fn enable_plan_sources(&self) -> Result<(), StorageError> {
        self.revalidate().await?;
        let (_, views) = self.plan_source_authority().await?;
        let ctx = self.actor.clone();
        let host = AgentLauncher::host_context(&*self.opened.store, &*self.opened.ids);
        store::write(&self.opened.store, WriteOptions::host_state(), move |tx| {
            let (review, _) = devworks_core::services::work::plan_review::target_for_assignment(
                tx.work(),
                &ctx.root_id().ok_or(StorageError::ScopeDenied)?.0,
                ctx.assignment_id().ok_or(StorageError::ScopeDenied)?,
            )?
            .ok_or(StorageError::ScopeDenied)?;
            if review.source_views != views || review.actor != *ctx.principal() {
                return Err(StorageError::ScopeDenied);
            }
            if !review.source_phase {
                devworks_core::services::work::plan_review::enable_sources_in(tx, &host, &ctx)?;
            }
            Ok(())
        })
        .await?;
        self.plan_source_authority().await?;
        self.revalidate().await
    }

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
        let hidden = &self.request.case.private_snapshot().grade.private_resources;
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
