//! A delegated runtime receives the native child assignment and reports through its parent inbox.
use super::*;
use crate::runs::LaunchEnd;
use devworks_core::ports::storage::{
    ActivationPhase, ActivationPurpose, AssignmentPurpose, AssignmentState, DesiredExecution,
    ReadOptions, StoredGitWorktree, StoredWork, read_snapshot,
};
use devworks_core::protocol::records::AgentRecord;
use devworks_core::providers::context::ContentBlock;
use devworks_core::services::runs::{Target, substrate::DispatchRequest};
use devworks_core::services::work::model::WorkBrief;
use std::fmt::Write as _;

pub(super) fn current(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    admission: &Admission,
) -> Result<(), StorageError> {
    let (activation_id, epoch) = ctx.activation().ok_or(StorageError::ScopeDenied)?;
    let root = ctx.root_id().ok_or(StorageError::ScopeDenied)?;
    let assignment = tx
        .runs()
        .assignment(ctx.assignment_id().ok_or(StorageError::ScopeDenied)?)?
        .ok_or(StorageError::ScopeDenied)?;
    let active = tx
        .runs()
        .activation(activation_id)?
        .ok_or(StorageError::ScopeDenied)?;
    let control = devworks_core::services::runs::control_of(tx.runs(), root)?;
    if active.phase != ActivationPhase::Running
        || active.owner_epoch != epoch
        || active.root_id != *root
        || tx.store().boot_id.as_ref() != Some(&active.boot_id)
        || active
            .lease_until_ms
            .is_none_or(|until| until <= tx.now_ms())
        || control.desired != DesiredExecution::Enabled
        || control.generation != admission.generation
        || control.stop_epoch != admission.stop_epoch
        || control.instruction_revision != admission.instruction_revision
        || assignment.purpose != AssignmentPurpose::Child
        || assignment.parent_id.is_none()
        || assignment.root_id != *root
        || assignment.state != AssignmentState::Active
        || Some(assignment.generation) != admission.assignment_generation
        || ctx.session_id() != Some(&assignment.session_id)
        || assignment.execution_id.as_ref() != Some(activation_id)
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(())
}

/// Witness only the items that may be sent to the hosted runtime. A card edit or ownership
/// change during prompt rendering must be handled before any project text leaves DevWorks.
struct WorkCard {
    id: Id,
    revision: i64,
    scope_revision: i64,
    checkout: StoredGitWorktree,
}

impl WorkCard {
    fn read(
        store: &dyn ApplicationStore,
        ctx: &InvocationContext,
    ) -> Result<(Self, String), StorageError> {
        read_snapshot(store, &ReadOptions::default(), |snapshot| {
            let binding = ctx.worktree().ok_or(StorageError::ScopeDenied)?;
            let checkout = snapshot
                .git()
                .git_worktree(binding.id())?
                .filter(|tree| Self::owns_checkout(ctx, tree))
                .ok_or(StorageError::ScopeDenied)?;
            let assignment = snapshot
                .runs()
                .assignment(ctx.assignment_id().ok_or(StorageError::ScopeDenied)?)?
                .filter(|assignment| assignment.work_id.0 == checkout.work_id)
                .ok_or(StorageError::ScopeDenied)?;
            let work = snapshot
                .work()
                .work(&assignment.work_id.0)?
                .filter(|work| Self::card_in_scope(ctx, work))
                .ok_or(StorageError::ScopeDenied)?;
            let brief = WorkBrief::of(&work)?;
            let mut text = format!(
                "Assigned work card {}\n\nTitle\n{}\n\nDescription\n{}",
                work.id.as_str(),
                work.title,
                brief.description
            );
            if !brief.goals.is_empty() {
                text.push_str("\n\nGoals");
                for goal in brief.goals {
                    write!(text, "\n- {goal}").expect("writing to String");
                }
            }
            if !brief.acceptance.is_empty() {
                text.push_str("\n\nAcceptance criteria");
                for criterion in brief.acceptance {
                    write!(text, "\n- {}. {}", criterion.id.as_str(), criterion.text.0)
                        .expect("writing to String");
                }
            }
            Ok((
                Self {
                    id: work.id,
                    revision: work.revision,
                    scope_revision: work.scope_revision,
                    checkout,
                },
                text,
            ))
        })
    }

    fn owns_checkout(ctx: &InvocationContext, tree: &StoredGitWorktree) -> bool {
        ctx.worktree().is_some_and(|binding| {
            binding.id() == &tree.id
                && binding.work_id() == &tree.work_id
                && binding.repository_id() == &tree.repository_id
                && binding.ownership_revision() == tree.ownership_revision
        }) && &tree.owner == ctx.principal()
            && tree.owner_assignment_id.as_ref() == ctx.assignment_id()
            && tree.owner_root_id.as_ref() == ctx.root_id()
            && !tree.removed
            && tree.pending_operation_id.is_none()
            && tree.location.is_some()
    }

    fn card_in_scope(ctx: &InvocationContext, work: &StoredWork) -> bool {
        Some(&work.project_id) == ctx.project_id()
            && !work.is_feature()
            && ctx.root_id().is_some_and(|root| {
                root.0 == work.id || work.parent_feature_id.as_ref() == Some(&root.0)
            })
    }

    fn still_current(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
    ) -> Result<bool, StorageError> {
        let unchanged = tx.work().work(&self.id)?.is_some_and(|work| {
            Self::card_in_scope(ctx, &work)
                && work.revision == self.revision
                && work.scope_revision == self.scope_revision
        });
        Ok(unchanged
            && tx.git().git_worktree(&self.checkout.id)?.as_ref() == Some(&self.checkout)
            && tx
                .work()
                .work_repositories(&self.id)?
                .contains(&self.checkout.repository_id)
            && tx
                .projects()
                .repository_projects(&self.checkout.repository_id)?
                .iter()
                .any(|project| Some(project) == ctx.project_id()))
    }
}

pub(crate) async fn child(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    agent: &AgentRecord,
    stop: watch::Receiver<bool>,
) -> Result<Option<LaunchEnd>, StorageError> {
    let session = ctx.session_id().ok_or(StorageError::ScopeDenied)?.clone();
    let root = agent.root_id.clone();
    let assignment = agent.assignment_id.clone();
    let scope = store::read(engine.store(), move |read| {
        let Some(selection) = read.sessions().hosted_agent(&session)? else {
            return Ok(None);
        };
        let control = devworks_core::services::runs::control_of(read.runs(), &root)?;
        let current = read
            .runs()
            .assignment(&assignment)?
            .ok_or(StorageError::ScopeDenied)?;
        Ok(Some((selection, control, current.revision)))
    })
    .await?;
    let Some((selection, prompt_control, assignment_revision)) = scope else {
        return Ok(None);
    };
    let Some(connector) = engine.hosted_agents.clone() else {
        return refuse_child(
            engine,
            ctx,
            "Hosted agent is unavailable for this assignment.".into(),
        )
        .await;
    };
    let bound;
    let antigravity = matches!(selection, HostedAgentSelection::Antigravity { .. });
    let ctx = if antigravity {
        use super::checkout::CheckoutFailure;
        let project = ctx.project_id().ok_or(StorageError::ScopeDenied)?;
        if require_offer(
            Some(connector.as_ref()),
            project,
            HostedAgentPurpose::Delegation,
            &selection,
        )
        .is_err()
        {
            return refuse_child(
                engine,
                ctx,
                "Antigravity no longer offers the selected model and thinking level.".into(),
            )
            .await;
        }
        bound = match super::checkout::provision(engine, ctx, stop.clone()).await {
            Ok(bound) => bound,
            Err(CheckoutFailure::Refused(detail)) => {
                return refuse_child(engine, ctx, detail).await;
            }
            Err(CheckoutFailure::Stopped) => {
                return Ok(Some(LaunchEnd::Finished {
                    outcome: ActivationOutcome::Interrupted,
                    detail: Some("Antigravity checkout stopped.".into()),
                }));
            }
            Err(CheckoutFailure::Unresolved(detail)) => {
                return Ok(Some(LaunchEnd::Failed(
                    ActivationFailure::ReconciliationRequired(detail),
                )));
            }
        };
        &bound
    } else {
        ctx
    };
    let (prompt, work_card) = {
        let app = engine.store().clone();
        let (ctx, agent) = (ctx.clone(), agent.clone());
        store::blocking(move || {
            let input = crate::agent_turns::initial_context(&*app, &ctx, &agent)?;
            let mut text = input
                .instructions
                .into_iter()
                .map(|i| i.text)
                .collect::<Vec<_>>();
            let work_card = if antigravity {
                let (witness, card) = WorkCard::read(&*app, &ctx)?;
                text.push(card);
                Some(witness)
            } else {
                None
            };
            for message in input.messages {
                for content in message.content {
                    let ContentBlock::Text { text: value, .. } = content else {
                        return Err(invalid(
                            "Hosted assignment cannot send this attachment type.",
                        ));
                    };
                    text.push(value);
                }
            }
            Ok::<_, StorageError>((text.join("\n\n"), work_card))
        })
        .await?
    };
    let (execution, owner_epoch) = ctx.activation().ok_or(StorageError::ScopeDenied)?;
    let request = DispatchRequest {
        root: agent.root_id.clone(),
        execution_id: execution.clone(),
        owner_epoch,
        target: Target::Assignment(agent.assignment_id.clone()),
        purpose: ActivationPurpose::Implementation,
    };
    let controls = engine.runs().service().clone();
    let context = ctx.clone();
    let (owner, prepared) = store::write(engine.store(), WriteOptions::host_state(), move |tx| {
        let admission = controls
            .begin_dispatch(tx, &request)?
            .map_err(|f| invalid(&format!("Hosted assignment dispatch fenced: {f:?}")))?;
        // The assignment's instructions are frozen. The card and redirects are read for the
        // prompt. Recheck each before it can be sent to the hosted runtime.
        let work_card_current = match work_card {
            Some(card) => card.still_current(tx, &context)?,
            None => true,
        };
        if admission.instruction_revision != prompt_control.instruction_revision
            || admission.generation != prompt_control.generation
            || admission.stop_epoch != prompt_control.stop_epoch
            || !work_card_current
            || tx
                .runs()
                .assignment(context.assignment_id().ok_or(StorageError::ScopeDenied)?)?
                .is_none_or(|assignment| assignment.revision != assignment_revision)
        {
            return Err(invalid("Hosted assignment inputs changed before dispatch."));
        }
        // A replacement activation cannot repeat an earlier effect under a fresh logical key.
        let turn = context
            .assignment_id()
            .ok_or(StorageError::ScopeDenied)?
            .0
            .clone();
        let owner = Owner {
            ctx: context,
            turn,
            admission: Some(admission),
        };
        let prepared = begin(
            tx,
            &owner,
            connector.as_ref(),
            HostedAgentPurpose::Delegation,
        )?;
        Ok((owner, prepared))
    })
    .await?;
    let end = drive(engine, owner, prepared, prompt.into(), stop).await;
    Ok(Some(child_launch_end(end)))
}
