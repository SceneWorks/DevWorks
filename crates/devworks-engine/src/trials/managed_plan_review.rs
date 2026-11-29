//! A trial reviewer can request only the live source reviewer's exact published views.
use super::*;
impl ManagedProfile {
    pub(super) async fn plan_source_authority(
        &self,
    ) -> Result<(InvocationContext, Vec<Id>), StorageError> {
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

    /// Settle the native Work review from the child's own final SessionWriter report.
    /// The original Work and published views stay live in their owner transaction while
    /// the disposable store records its independent result.
    pub async fn settle_plan_review(self: &Arc<Self>) -> Result<(), StorageError> {
        use devworks_core::services::work::plan_review;
        self.revalidate().await?;
        let child = self.actor.clone();
        let reader = child.clone();
        let (report, has_source) = store::read(self.store(), move |s| {
            Ok((
                plan_review::report_in(s.sessions(), &reader)?,
                crate::plan_review::source_enabled(s.work(), &reader)?,
            ))
        })
        .await?;
        if report.needs_source {
            return Err(StorageError::ScopeDenied);
        }
        let source = if has_source {
            Some(self.plan_source_authority().await?.0)
        } else {
            None
        };
        let profile = self.clone();
        store::write(&self.owner.parent, WriteOptions::host_state(), move |tx| {
            profile.authorize_parent(tx)?;
            let host = crate::plan_review::review_host(&**profile.store(), &child);
            let publish = |sources| {
                crate::plan_review::publish_report_in(
                    &**profile.store(),
                    profile.artifacts(),
                    &child,
                    &host,
                    report,
                    sources,
                )
            };
            if let Some(source) = source {
                plan_review::with_projected_sources(tx, &source, &child, |sources| {
                    publish(Some(sources))
                })
            } else {
                publish(None)
            }
        })
        .await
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
            &format!(
                "managed/source-redirect/{}/{}",
                id.as_str(),
                expected.as_str()
            ),
        )? && record["task"] == json!(expected)
        {
            return Ok(());
        }
        Err(StorageError::ScopeDenied)
    }
    /// Render the first source-enabled turn from the same session's native assistant
    /// report and host redirect. Callers retain its existing managed Auto decision and pin.
    pub async fn plan_source_context(self: &Arc<Self>) -> Result<ProviderContext, StorageError> {
        use devworks_core::protocol::provider::{TranscriptBody, UserContent};
        self.revalidate().await?;
        let (_, views) = self.plan_source_authority().await?;
        let expected = devworks_core::services::work::plan_review::source_redirect(&views);
        let ctx = self.actor.clone();
        let host = self.store().info().host_actor;
        let (report, redirect, redirect_sequence) = store::read(self.store(), move |s| {
            if !crate::plan_review::source_enabled(s.work(), &ctx)? {
                return Err(StorageError::ScopeDenied);
            }
            let session = s.sessions()
                .session(ctx.session_id().ok_or(StorageError::ScopeDenied)?)?
                .ok_or(StorageError::ScopeDenied)?;
            let mut report = None;
            let mut after = 0;
            while after < session.last_durable_sequence() {
                if after >= 10_000 {
                    return Err(StorageError::ScopeDenied);
                }
                let rows = s.sessions().entries(&session.id, after, 100)?;
                if rows.is_empty() {
                    return Err(StorageError::ScopeDenied);
                }
                for row in rows {
                    after = row.sequence;
                    if row.context_epoch != session.context_epoch {
                        continue;
                    }
                    let body: TranscriptBody = serde_json::from_value(row.body)
                        .map_err(|_| StorageError::ScopeDenied)?;
                    match body {
                        TranscriptBody::AssistantAttempt { interrupted: false, visible_text, .. }
                            if row.actor == *ctx.principal() =>
                        {
                            report = serde_json::from_str::<
                                devworks_core::services::work::plan_review::Report
                            >(&visible_text)
                            .ok()
                            .filter(|report| report.needs_source)
                            .map(|_| row.entry_id);
                        }
                        TranscriptBody::UserMessage { content }
                            if row.actor == host
                                && matches!(content.as_slice(), [UserContent::Text { text }] if *text == expected) =>
                        {
                            return Ok((
                                report.ok_or(StorageError::ScopeDenied)?,
                                row.entry_id,
                                row.sequence,
                            ));
                        }
                        _ => {}
                    }
                }
            }
            Err(StorageError::ScopeDenied)
        })
        .await?;
        let child = self.store().clone();
        let artifacts = self.artifacts().clone();
        let actor = self.actor.clone();
        let (context, head, native, sequence) = tokio::task::spawn_blocking(move || {
            let (head, binding, sequence) =
                crate::agent_turns::recover_generation_context(&*child, &artifacts, &actor)?;
            if sequence < redirect_sequence {
                return Err(StorageError::ScopeDenied);
            }
            let (bytes, _) = artifacts
                .read_exact(&*child, &actor, &head, 8 * 1024 * 1024)
                .map_err(|_| StorageError::ScopeDenied)?;
            let context: ProviderContext =
                serde_json::from_slice(&bytes).map_err(|_| StorageError::ScopeDenied)?;
            Ok((context, head, binding, sequence))
        })
        .await
        .map_err(|_| StorageError::ViewUnavailable)??;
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
            let key = format!(
                "managed/source-redirect/{}/{}",
                profile.key.digest()?.as_str(),
                digest(&retained).as_str(),
            );
            let record=json!({"source":current.digest()?,"sourceRedirect":current.source_redirect,"views":views,
                "reportEntry":report,"redirectEntry":redirect,"head":head,"native":native,"sequence":sequence,
                "task":digest(&retained),"classifier":profile.classifier_input(),"initialTask":profile.agent_input()});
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
}
