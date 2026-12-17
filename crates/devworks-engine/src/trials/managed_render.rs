//! Bind a managed provider turn to its exact native context head, pin and tool window.
use super::*;
use devworks_core::protocol::{
    Counter, Revision,
    provider::{ArtifactRef, EndpointProfile, NativeBinding, ToolSchema},
    records::{EffortName, RouteIntent},
};

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedOutbound {
    pub context: ProviderContext,
    pub head: ArtifactRef,
    pub binding: NativeBinding,
    pub pin: Id,
    pub pin_revision: Revision,
    pub parent_account_revision: Revision,
    pub parent_model_revision: Revision,
    pub intent: RouteIntent,
    pub requested_effort: EffortName,
    pub effective_effort: EffortName,
    pub upstream_model: String,
    pub window: usize,
    pub tools: Vec<ToolSchema>,
    pub response_headroom: i64,
    pub required_capabilities: Vec<String>,
    pub requires_images: bool,
}

use devworks_core::settings::catalog::AgentRole;

fn parse<T: serde::de::DeserializeOwned>(value: &str) -> Result<T, StorageError> {
    serde_json::from_value(json!(value)).map_err(|_| StorageError::ScopeDenied)
}

fn task_key(profile: Digest, input: &Digest) -> String {
    format!("managed/outbound/{}/{}", profile.as_str(), input.as_str())
}

/// The native sandbox owner creates this from one immutable public TrialTurn.
pub(crate) struct ManagedSandboxInput<'a> {
    pub campaign: &'a Id,
    pub case_identity: &'a Digest,
    pub snapshot: &'a Digest,
    pub repetition: u16,
    pub turn: u8,
    pub prompt: &'a str,
}

impl ManagedProfile {
    pub(in crate::trials::native) async fn guarded_policy(
        self: &Arc<Self>,
    ) -> Result<bool, StorageError> {
        let p = self.clone();
        store::write(&self.owner.parent, WriteOptions::host_state(), move |tx| {
            let enabled = saved_managed_manifest(tx.evals(), p.key())?.is_some_and(|m| m.guarded());
            if enabled {
                p.authorize_effect(tx)?;
            }
            Ok(enabled)
        })
        .await
    }

    /// Check the same original authority and stage before using the exact routed request.
    pub fn authorize_outbound_task(
        &self,
        tx: &mut dyn WriteTransaction,
        expected: &Digest,
    ) -> Result<(), StorageError> {
        self.authorize_parent(tx)?;
        let profile = self.key.digest()?;
        let row = tx
            .evals()
            .eval_evidence(
                &self.key.project,
                &self.key.campaign,
                &task_key(profile.clone(), expected),
            )?
            .ok_or(StorageError::ScopeDenied)?;
        let source_stage = tx
            .evals()
            .eval_evidence(
                &self.key.project,
                &self.key.campaign,
                &format!("managed/source-request/{}", profile.as_str()),
            )?
            .is_some();
        if row["input"] != json!(expected)
            || row["sourceEnabled"] != source_stage
            || row["initialTask"] != json!(self.agent_input())
        {
            return Err(StorageError::ScopeDenied);
        }
        let actor = self.actor();
        let session = actor.session_id().ok_or(StorageError::ScopeDenied)?;
        devworks_core::ports::storage::read_snapshot(
            &**self.store(),
            &devworks_core::ports::storage::ReadOptions::default(),
            |s| {
                let head = s
                    .sessions()
                    .provider_context_head(session)?
                    .ok_or(StorageError::ScopeDenied)?;
                let session_row = s
                    .sessions()
                    .session(session)?
                    .ok_or(StorageError::ScopeDenied)?;
                let pin = s
                    .router()
                    .session_pin(session)?
                    .ok_or(StorageError::ScopeDenied)?;
                let owner = actor.assignment_id().ok_or(StorageError::ScopeDenied)?;
                let root = actor.root_id().ok_or(StorageError::ScopeDenied)?;
                let control = devworks_core::services::runs::control_of(s.runs(), root)?;
                let activation = actor.activation().ok_or(StorageError::ScopeDenied)?;
                if head.artifact != row["head"]
                    || head.binding != row["binding"]
                    || head.context_epoch != session_row.context_epoch
                    || head.observed_sequence != session_row.last_durable_sequence()
                    || control.desired != devworks_core::ports::storage::DesiredExecution::Enabled
                    || s.authority()
                        .principal(actor.principal())?
                        .is_none_or(|role| {
                            !role.active
                                || role.kind != PrincipalKind::Agent
                                || role.project_id.as_ref() != actor.project_id()
                                || role.role.is_none_or(|role| {
                                    role.as_str() != self.agent().role_id.as_str()
                                })
                        })
                    || s.runs().assignment(owner)?.is_none_or(|assignment| {
                        assignment.state != devworks_core::ports::storage::AssignmentState::Active
                            || assignment.root_id != *root
                            || assignment.session_id != *session
                            || assignment.execution_id.as_ref() != Some(activation.0)
                    })
                    || session_row.closed()
                    || session_row.agent_id != *actor.principal()
                    || row["pin"] != json!(pin.pin_id)
                    || row["pinRevision"] != json!(pin.revision.to_string())
                    || s.runs().activation(activation.0)?.is_none_or(|a| {
                        a.owner_epoch != activation.1
                            || a.root_id != *root
                            || a.generation != control.generation
                            || Some(&a.boot_id) != s.stamp().boot_id.as_ref()
                            || a.lease_until_ms
                                .is_none_or(|lease| lease <= s.stamp().now_ms)
                            || a.phase != devworks_core::ports::storage::ActivationPhase::Running
                    })
                {
                    return Err(StorageError::ScopeDenied);
                }
                Ok(())
            },
        )
    }

    /// Render the child request using the current native pin and SessionWriter head.
    /// The bridge never needs caller-supplied tool names, role text or output limits.
    pub async fn outbound_task(
        self: &Arc<Self>,
        window: usize,
    ) -> Result<(ManagedOutbound, Digest), StorageError> {
        self.outbound_task_with(window, None).await
    }

    pub(crate) async fn outbound_sandbox_task(
        self: &Arc<Self>,
        input: ManagedSandboxInput<'_>,
    ) -> Result<(ManagedOutbound, Digest), StorageError> {
        let key = self.key();
        if input.campaign != &key.campaign
            || input.case_identity != &key.case_identity
            || input.snapshot != &key.snapshot
            || input.repetition != key.repetition
            || !(1..=crate::trials::MAX_TURNS).contains(&input.turn)
            || input.prompt.len() > 512 * 1024
        {
            return Err(StorageError::ScopeDenied);
        }
        self.outbound_task_with(0, Some((input.turn, input.prompt.to_owned())))
            .await
    }

    async fn outbound_task_with(
        self: &Arc<Self>,
        window: usize,
        scenario: Option<(u8, String)>,
    ) -> Result<(ManagedOutbound, Digest), StorageError> {
        self.revalidate().await?;
        let profile = self.clone();
        let source_enabled = if self.agent().role_id.as_str() == AgentRole::PlanReviewer.as_str() {
            let actor = self.actor().clone();
            store::read(self.store(), move |s| {
                crate::plan_review::source_enabled(s.work(), &actor)
            })
            .await?
        } else {
            false
        };
        if source_enabled {
            // This publishes or recovers the actual native source continuation.
            self.plan_source_context().await?;
        }
        let precursor = self.agent_context().await?;
        let guarded = self.agent().role_id.as_str() == AgentRole::PlanReviewer.as_str()
            && self.guarded_policy().await?;
        let outbound = tokio::task::spawn_blocking(move || {
            routed_head(
                &profile,
                precursor,
                source_enabled,
                window,
                scenario,
                guarded,
            )
        })
        .await
        .map_err(|_| StorageError::ViewUnavailable)??;
        let input = digest(&outbound);
        let stored_digest = input.clone();
        let retained = outbound.clone();
        let profile = self.clone();
        store::write(&self.owner.parent, WriteOptions::host_state(), move |tx| {
            profile.authorize_parent(tx)?;
            let key = profile.key.digest()?;
            let tag = task_key(key.clone(), &stored_digest);
            let source_requested = tx
                .evals()
                .eval_evidence(
                    &profile.key.project,
                    &profile.key.campaign,
                    &format!("managed/source-request/{}", key.as_str()),
                )?
                .is_some();
            if source_requested != source_enabled {
                return Err(StorageError::ScopeDenied);
            }
            seal_render(
                tx,
                &profile.key.project,
                &profile.key.campaign,
                &retained.context,
            )?;
            let record = json!({
                "input": stored_digest,
                "context": digest(&retained.context),
                "head": retained.head,
                "binding": retained.binding,
                "pin": retained.pin,
                "pinRevision": retained.pin_revision,
                "parentAccountRevision": retained.parent_account_revision,
                "parentModelRevision": retained.parent_model_revision,
                "producer": profile.assignment_producer(),
                "source": profile.source_digest(),
                "intent": retained.intent,
                "requestedEffort": retained.requested_effort,
                "effectiveEffort": retained.effective_effort,
                "upstreamModel": retained.upstream_model,
                "toolWindow": retained.window,
                "tools": retained.tools,
                "responseHeadroom": retained.response_headroom,
                "requiredCapabilities": retained.required_capabilities,
                "requiresImages": retained.requires_images,
                "sourceEnabled": source_enabled,
                "initialTask": profile.agent_input()
            });
            match tx
                .evals()
                .eval_evidence(&profile.key.project, &profile.key.campaign, &tag)?
            {
                Some(prior) if prior != record => Err(StorageError::ScopeDenied),
                Some(_) => Ok(()),
                None => put(tx, &profile.key.project, &profile.key.campaign, tag, record),
            }
        })
        .await?;
        Ok((outbound, input))
    }
}

fn routed_head(
    profile: &ManagedProfile,
    mut precursor: ProviderContext,
    source_enabled: bool,
    window: usize,
    scenario: Option<(u8, String)>,
    guarded: bool,
) -> Result<ManagedOutbound, StorageError> {
    use crate::{agent_turns, tool_turn};
    use devworks_core::ports::storage::{ReadOptions, read_snapshot};
    let store = &**profile.store();
    let artifacts = profile.artifacts();
    let actor = profile.actor();
    let session = actor.session_id().ok_or(StorageError::ScopeDenied)?;
    let (pin, binding, response_headroom, upstream_model, account_revision, model_revision, model) =
        read_snapshot(store, &ReadOptions::default(), |s| {
            let pin = s
                .router()
                .session_pin(session)?
                .ok_or(StorageError::ScopeDenied)?;
            let session_row = s
                .sessions()
                .session(session)?
                .ok_or(StorageError::ScopeDenied)?;
            let connection = s
                .router()
                .connection(&pin.connection_id)?
                .ok_or(StorageError::ScopeDenied)?;
            let model = s
                .router()
                .route_model(&pin.model_id)?
                .ok_or(StorageError::ScopeDenied)?;
            let account = profile
                .selection()
                .connection_generation(&pin.connection_id)
                .ok_or(StorageError::ScopeDenied)?;
            let endpoint = pin
                .endpoint_profile
                .as_deref()
                .ok_or(StorageError::ScopeDenied)?;
            let upstream = pin
                .upstream_model_id
                .clone()
                .ok_or(StorageError::ScopeDenied)?;
            if endpoint != account.profile
                || endpoint != connection.profile
                || connection.credential_ref.is_some()
                || connection.account_digest.is_some()
                || connection.enabled
                || !profile.selection().matches_local_model(&model)
                || model.upstream_model_id != upstream
                || session_row.closed()
                || session_row.agent_id != *actor.principal()
            {
                return Err(StorageError::ScopeDenied);
            }
            let binding = NativeBinding {
                connection_id: pin.connection_id.clone(),
                model_id: pin.model_id.clone(),
                account_revision: Revision::new(connection.account_revision)
                    .map_err(|_| StorageError::ScopeDenied)?,
                endpoint_profile: parse::<EndpointProfile>(endpoint)?,
                context_epoch: Counter::new(session_row.context_epoch)
                    .map_err(|_| StorageError::ScopeDenied)?,
            };
            Ok((
                pin,
                binding,
                agent_turns::output_headroom(model.context_tokens),
                upstream,
                account.account,
                profile
                    .selection()
                    .model_revision(&model.id)
                    .ok_or(StorageError::ScopeDenied)?,
                model,
            ))
        })?;
    let is_plan = profile.agent().role_id.as_str() == AgentRole::PlanReviewer.as_str();
    let is_code = profile.agent().role_id.as_str() == AgentRole::CodeReviewer.as_str()
        && read_snapshot(store, &ReadOptions::default(), |s| {
            devworks_core::services::reviews::bound_local_review(s, actor)
        })?
        .is_some();
    let available = if is_plan {
        crate::providers::schemas::managed_plan_tools(store, actor)?
    } else {
        Vec::new()
    };
    let tools = agent_turns::tool_window(&available, window)?.to_vec();
    let scenario = if is_plan || is_code {
        None
    } else {
        Some(scenario.ok_or(StorageError::ScopeDenied)?)
    };
    let bound_scenario = scenario.is_some();
    let existing = tool_turn::recover_context_head(store, artifacts, actor, session)?;
    let already_published = existing.is_some();
    if guarded {
        precursor
            .instructions
            .push(devworks_core::providers::context::TextBlock {
                text: crate::guarded_tools::INSTRUCTIONS.into(),
                cache: None,
            });
    }
    agent_turns::prepare_first_generation(
        &mut precursor,
        &binding.endpoint_profile,
        response_headroom,
        available.len(),
    );
    let head = if let Some((head, current, _)) = existing {
        if current != binding {
            return Err(StorageError::ScopeDenied);
        }
        head
    } else {
        if source_enabled || binding.context_epoch.get() != 0 {
            return Err(StorageError::ScopeDenied);
        }
        tool_turn::publish_initial_context(store, artifacts, actor, session, &binding, &precursor)?
    };
    let head = if let Some((turn, prompt)) = scenario {
        // Publish the ordinary native root before appending user input. Its initial cursor is
        // zero. The native update builder then consumes the exact durable SessionWriter fact.
        let body = write_sandbox_fact(profile, turn, &prompt)?;
        if !already_published {
            tool_turn::append_context_fact(&mut precursor, store, artifacts, actor, session, body)?;
        }
        agent_turns::recover_generation_context(store, artifacts, actor)?.0
    } else {
        head
    };
    let (bytes, _) = artifacts
        .read_exact(store, actor, &head, 8 * 1024 * 1024)
        .map_err(|_| StorageError::ScopeDenied)?;
    let context: ProviderContext =
        serde_json::from_slice(&bytes).map_err(|_| StorageError::ScopeDenied)?;
    if !source_enabled
        && (!bound_scenario || !already_published)
        && digest(&context) != digest(&precursor)
    {
        return Err(StorageError::ScopeDenied);
    }
    let expected = (binding.endpoint_profile != EndpointProfile::CodexSubscriptionResponses)
        .then_some(response_headroom as u32);
    if context.parameters.max_output_tokens != expected {
        return Err(StorageError::ScopeDenied);
    }
    let requires_images = agent_turns::context_has_images(&context);
    if (!tools.is_empty() && !model.tools) || (requires_images && !model.image_input) {
        return Err(StorageError::ScopeDenied);
    }
    let required_capabilities = agent_turns::generation_requirements(
        pin.required_capabilities,
        !tools.is_empty(),
        requires_images,
    );
    Ok(ManagedOutbound {
        context,
        head,
        binding,
        pin: pin.pin_id,
        pin_revision: Revision::new(pin.revision).map_err(|_| StorageError::ScopeDenied)?,
        parent_account_revision: Revision::new(account_revision)
            .map_err(|_| StorageError::ScopeDenied)?,
        parent_model_revision: Revision::new(model_revision)
            .map_err(|_| StorageError::ScopeDenied)?,
        intent: serde_json::from_str(&pin.intent).map_err(|_| StorageError::ScopeDenied)?,
        requested_effort: parse(&pin.requested_effort)?,
        effective_effort: parse(&pin.effective_effort)?,
        upstream_model,
        window,
        tools,
        response_headroom,
        required_capabilities,
        requires_images,
    })
}

fn write_sandbox_fact(
    profile: &ManagedProfile,
    turn: u8,
    prompt: &str,
) -> Result<devworks_core::protocol::provider::TranscriptBody, StorageError> {
    use devworks_core::{
        ports::{
            IdKind,
            storage::{WriteOptions, run_write},
        },
        protocol::provider::{TranscriptBody, UserContent},
        services::sessions::{
            transcript::{BatchOutcome, SessionBatch, SessionWriter},
            turn::batch_of,
        },
    };
    let actor = profile.actor();
    let store = &**profile.store();
    let host = crate::plan_review::review_host(store, actor)
        .with_session(actor.session_id().ok_or(StorageError::ScopeDenied)?.clone());
    let profile_id = profile.key.digest()?;
    let name = format!("eval.managed.sandbox.{}.{turn}", profile_id.as_str());
    let body = TranscriptBody::UserMessage {
        content: crate::trials::native::evidence_chunks(prompt)
            .into_iter()
            .map(|text| UserContent::Text {
                text: text.to_owned(),
            })
            .collect(),
    };
    let body_to_write = body.clone();
    run_write(store, WriteOptions::host_state(), move |tx| {
        let scope = ConfigScope::Workspace;
        let expected = json!(body_to_write);
        if let Some(previous) = tx.configuration().current(&scope, &name)? {
            return if previous.body == expected {
                Ok(())
            } else {
                Err(StorageError::ScopeDenied)
            };
        }
        let session = tx
            .sessions()
            .session(host.session_id().ok_or(StorageError::ScopeDenied)?)?
            .filter(|session| !session.closed())
            .ok_or(StorageError::ScopeDenied)?;
        let batch = batch_of(
            &session.id,
            tx.new_id(IdKind::TranscriptBatch),
            session.context_epoch,
            session.next_sequence,
            vec![body_to_write],
            || tx.new_id(IdKind::TranscriptEntry),
        );
        match SessionWriter::append_in(tx, &host, &SessionBatch::entries(batch))? {
            BatchOutcome::Accepted(_) | BatchOutcome::Replayed(_) => {}
            BatchOutcome::Refused(_) => return Err(StorageError::ScopeDenied),
        }
        tx.configuration()
            .append_revision(&scope, &name, 1, 1, expected)?;
        Ok(())
    })?;
    Ok(body)
}
