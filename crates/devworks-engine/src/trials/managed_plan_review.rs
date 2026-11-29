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
    pub async fn enable_plan_sources(self: &Arc<Self>) -> Result<(), StorageError> {
        self.revalidate().await?;
        let (_, views) = self.plan_source_authority().await?;
        let ctx = self.actor.clone();
        let reader = ctx.clone();
        store::read(self.store(), move |s| {
            if crate::plan_review::source_enabled(s.work(), &reader)?
                || devworks_core::services::work::plan_review::report_in(s.sessions(), &reader)?
                    .needs_source
            {
                Ok(())
            } else {
                Err(StorageError::ScopeDenied)
            }
        })
        .await?;
        let profile = self.clone();
        store::write(&self.owner.parent, WriteOptions::host_state(), move |tx| {
            profile.authorize_parent(tx)?;
            let current = FrozenAssignment::capture_in(
                tx,
                &profile.request.person,
                &profile.request.assignment,
            )?;
            let redirect = current.source_redirect.ok_or(StorageError::ScopeDenied)?;
            let tag = format!("managed/source-request/{}", profile.key.digest()?.as_str());
            let binding = json!([profile.key.digest()?, redirect]);
            match tx
                .evals()
                .eval_evidence(&profile.key.project, &profile.key.campaign, &tag)?
            {
                Some(previous) if previous != binding => Err(StorageError::ScopeDenied),
                Some(_) => Ok(()),
                None => put(
                    tx,
                    &profile.key.project,
                    &profile.key.campaign,
                    tag,
                    binding,
                ),
            }
        })
        .await?;
        let host = crate::plan_review::review_host(&*self.opened.store, &ctx);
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

    /// Material used by the parent bridge for the actual current stage of this assignment.
    pub async fn current_task_context(
        self: &Arc<Self>,
    ) -> Result<(ProviderContext, Digest), StorageError> {
        self.revalidate().await?;
        let actor = self.actor.clone();
        let phase = if matches!(
            self.original_assignment.independent_review,
            Some(IndependentReview::Plan { .. })
        ) {
            store::read(self.store(), move |s| {
                crate::plan_review::source_enabled(s.work(), &actor)
            })
            .await?
        } else {
            false
        };
        let context = if phase {
            self.plan_source_context().await?
        } else {
            self.agent_context().await?
        };
        let current = digest(&context);
        Ok((context, current))
    }

    /// Check this digest in the parent transaction that claims or releases a specific
    /// provider send. A requested continuation closes the first task stage even during recovery.
    pub fn authorize_task_context(
        &self,
        tx: &mut dyn WriteTransaction,
        expected: &Digest,
    ) -> Result<(), StorageError> {
        self.authorize_parent(tx)?;
        let id = self.key.digest()?;
        if tx
            .evals()
            .eval_evidence(
                &self.key.project,
                &self.key.campaign,
                &format!("managed/source-request/{}", id.as_str()),
            )?
            .is_none()
        {
            if expected == self.agent_input() {
                return Ok(());
            }
        } else if let Some(record) = tx.evals().eval_evidence(
            &self.key.project,
            &self.key.campaign,
            &format!("managed/source-redirect/{}", id.as_str()),
        )? && record["task"] == json!(expected)
        {
            return Ok(());
        }
        Err(StorageError::ScopeDenied)
    }
    /// Render the first source-enabled turn from the same session's native assistant
    /// report and host redirect. Callers retain its existing managed Auto decision and pin.
    pub async fn plan_source_context(self: &Arc<Self>) -> Result<ProviderContext, StorageError> {
        use devworks_core::{
            protocol::provider::{TranscriptBody, UserContent},
            providers::context::{ContentBlock, Message, MessageRole},
        };
        self.revalidate().await?;
        let (_, views) = self.plan_source_authority().await?;
        let expected = devworks_core::services::work::plan_review::source_redirect(&views);
        let ctx = self.actor.clone();
        let host = self.store().info().host_actor;
        let transcript=store::read(self.store(),move|s|{
            if !crate::plan_review::source_enabled(s.work(),&ctx)?{return Err(StorageError::ScopeDenied);}
            let session=s.sessions().session(ctx.session_id().ok_or(StorageError::ScopeDenied)?)?.ok_or(StorageError::ScopeDenied)?;
            let mut last=None;
            let mut result=None;
            let mut after=0;
            loop{
                let rows=s.sessions().entries(&session.id,after,100)?;
                let more=rows.len()==100;
                for row in rows{
                    after=row.sequence;
                    if row.context_epoch!=session.context_epoch{continue;}
                    let body:TranscriptBody=serde_json::from_value(row.body).map_err(|_|StorageError::ScopeDenied)?;
                    match body {
                        TranscriptBody::AssistantAttempt{visible_text,interrupted:false,..} if row.actor==*ctx.principal() && result.is_none()=>{last=Some((row.entry_id,visible_text));},
                        TranscriptBody::UserMessage{ref content} if row.actor==host && matches!(content.as_slice(),[UserContent::Text{text}] if *text==expected) && result.is_none()=>{
                            let (id,text)=last.take().ok_or(StorageError::ScopeDenied)?;
                            result=Some((id,text,row.entry_id,body));
                        }
                        TranscriptBody::NativeItem{..}=>{},
                        _=>return Err(StorageError::ScopeDenied),
                    }
                }
                if !more{break;}
            }
            result.ok_or(StorageError::ScopeDenied)
        }).await?;
        let mut context = self.agent_context().await?;
        let (report, text, redirect, body) = transcript;
        context.messages.push(Message {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::Text { text, cache: None }],
        });
        crate::tool_turn::append_context_fact(
            &mut context,
            &**self.store(),
            self.artifacts(),
            self.actor(),
            self.actor().session_id().ok_or(StorageError::ScopeDenied)?,
            body,
        )?;
        context.validate().map_err(|_| StorageError::ScopeDenied)?;
        let profile = self.clone();
        let retained = context.clone();
        store::write(&self.owner.parent, WriteOptions::host_state(), move |tx| {
            profile.authorize_parent(tx)?;
            let current = FrozenAssignment::capture_in(
                tx,
                &profile.request.person,
                &profile.request.assignment,
            )?;
            if current.source_redirect.is_none() {
                return Err(StorageError::ScopeDenied);
            }
            let key = format!("managed/source-redirect/{}", profile.key.digest()?.as_str());
            let record=json!({"source":current.digest()?,"sourceRedirect":current.source_redirect,"views":views,
                "reportEntry":report,"redirectEntry":redirect,"task":digest(&retained),"classifier":profile.classifier_input(),"initialTask":profile.agent_input()});
            seal_render(tx, &profile.key.project, &profile.key.campaign, &retained)?;
            match tx
                .evals()
                .eval_evidence(&profile.key.project, &profile.key.campaign, &key)?
            {
                Some(existing) if existing != record => Err(StorageError::ScopeDenied),
                Some(_) => Ok(()),
                None => put(tx, &profile.key.project, &profile.key.campaign, key, record),
            }
        })
        .await?;
        Ok(context)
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
