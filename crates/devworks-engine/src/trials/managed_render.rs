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
    pub intent: RouteIntent,
    pub requested_effort: EffortName,
    pub effective_effort: EffortName,
    pub upstream_model: String,
    pub window: usize,
    pub tools: Vec<ToolSchema>,
    pub response_headroom: i64,
    pub requires_images: bool,
}

use devworks_core::settings::catalog::AgentRole;

fn parse<T: serde::de::DeserializeOwned>(value: &str) -> Result<T, StorageError> {
    serde_json::from_value(json!(value)).map_err(|_| StorageError::ScopeDenied)
}

fn task_key(profile: Digest, input: &Digest) -> String {
    format!("managed/outbound/{}/{}", profile.as_str(), input.as_str())
}

impl ManagedProfile {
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
        Ok(())
    }

    /// Render the child request using the current native pin and SessionWriter head.
    /// The bridge never needs caller-supplied tool names, role text or output limits.
    pub async fn outbound_task(
        self: &Arc<Self>,
        window: usize,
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
        let outbound = tokio::task::spawn_blocking(move || {
            routed_head(&profile, precursor, source_enabled, window)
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
                "intent": retained.intent,
                "requestedEffort": retained.requested_effort,
                "effectiveEffort": retained.effective_effort,
                "upstreamModel": retained.upstream_model,
                "toolWindow": retained.window,
                "tools": retained.tools,
                "responseHeadroom": retained.response_headroom,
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
) -> Result<ManagedOutbound, StorageError> {
    use crate::{agent_turns, tool_turn};
    use devworks_core::ports::storage::{ReadOptions, read_snapshot};
    let store = &**profile.store();
    let artifacts = profile.artifacts();
    let actor = profile.actor();
    let session = actor.session_id().ok_or(StorageError::ScopeDenied)?;
    let (pin, binding, response_headroom, upstream_model) =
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
            if account.account != connection.account_revision
                || endpoint != account.profile
                || endpoint != connection.profile
                || profile.selection().model_revision(&pin.model_id) != Some(model.revision)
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
            ))
        })?;
    let available = if profile.agent().role_id.as_str() == AgentRole::PlanReviewer.as_str() {
        crate::providers::schemas::managed_plan_tools(store, actor)?
    } else {
        Vec::new()
    };
    let tools = agent_turns::tool_window(&available, window)?.to_vec();
    let head = if let Some((head, current, _)) =
        tool_turn::recover_context_head(store, artifacts, actor, session)?
    {
        if current != binding {
            return Err(StorageError::ScopeDenied);
        }
        head
    } else {
        if source_enabled || binding.context_epoch.get() != 0 {
            return Err(StorageError::ScopeDenied);
        }
        agent_turns::prepare_first_generation(
            &mut precursor,
            &binding.endpoint_profile,
            response_headroom,
            available.len(),
        );
        tool_turn::publish_initial_context(store, artifacts, actor, session, &binding, &precursor)?
    };
    let (bytes, _) = artifacts
        .read_exact(store, actor, &head, 8 * 1024 * 1024)
        .map_err(|_| StorageError::ScopeDenied)?;
    let context: ProviderContext =
        serde_json::from_slice(&bytes).map_err(|_| StorageError::ScopeDenied)?;
    if !source_enabled {
        agent_turns::prepare_first_generation(
            &mut precursor,
            &binding.endpoint_profile,
            response_headroom,
            available.len(),
        );
        if digest(&context) != digest(&precursor) {
            return Err(StorageError::ScopeDenied);
        }
    }
    let expected = (binding.endpoint_profile != EndpointProfile::CodexSubscriptionResponses)
        .then_some(response_headroom as u32);
    if context.parameters.max_output_tokens != expected {
        return Err(StorageError::ScopeDenied);
    }
    let requires_images = agent_turns::context_has_images(&context);
    Ok(ManagedOutbound {
        context,
        head,
        binding,
        pin: pin.pin_id,
        pin_revision: Revision::new(pin.revision).map_err(|_| StorageError::ScopeDenied)?,
        intent: serde_json::from_str(&pin.intent).map_err(|_| StorageError::ScopeDenied)?,
        requested_effort: parse(&pin.requested_effort)?,
        effective_effort: parse(&pin.effective_effort)?,
        upstream_model,
        window,
        tools,
        response_headroom,
        requires_images,
    })
}
