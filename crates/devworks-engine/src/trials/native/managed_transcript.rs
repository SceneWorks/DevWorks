//! Attach the parent's settled frames to their originating private session, exactly once.
use super::*;
use crate::providers::managed_turn::ManagedFrame;
use devworks_core::{
    ports::{
        IdKind,
        storage::{ArtifactScope, ConfigScope},
    },
    protocol::{
        AttemptId, Counter,
        provider::{CompleteToolCall, ToolCallKey, ToolOutcome, TranscriptBody},
    },
    services::{
        artifacts::{StagedFile, host::HostArtifactPublication, version_ref},
        sessions::{
            transcript::{BatchOutcome, SessionBatch, SessionWriter},
            turn::batch_of,
        },
    },
};

enum Part {
    Text(String),
    Native(usize),
    Call {
        key: ToolCallKey,
        schema: devworks_core::protocol::provider::ToolSchema,
        arguments: usize,
        native: usize,
    },
}
struct Staging<'a> {
    profile: &'a ManagedProfile,
    blobs: Vec<(StagedFile, &'static str)>,
    committed: bool,
}
impl Staging<'_> {
    fn add(&mut self, bytes: &[u8], kind: &'static str) -> Result<usize, StorageError> {
        let stage = self
            .profile
            .artifacts()
            .stage_host_bytes(self.profile.store().as_ref(), bytes, json!({"kind":kind}))?
            .map_err(|_| StorageError::ViewUnavailable)?;
        self.blobs.push((stage, kind));
        Ok(self.blobs.len() - 1)
    }
}
impl Drop for Staging<'_> {
    fn drop(&mut self) {
        for (stage, _) in &self.blobs {
            self.profile.artifacts().settle_host_bytes(
                self.profile.store().as_ref(),
                stage,
                self.committed,
            )
        }
    }
}
fn output(row: &ManagedResult) -> Result<(String, bool), StorageError> {
    match &row.response {
        ManagedResponse::Text { text } => Ok((text.clone(), false)),
        ManagedResponse::Turn { turn } => {
            let mut text = String::new();
            let mut tools = false;
            for f in &turn.frames {
                match f {
                    ManagedFrame::Text { text: t, .. } => text.push_str(t),
                    ManagedFrame::ToolCall { .. } => tools = true,
                    _ => {}
                }
            }
            Ok((text, tools))
        }
        _ => Err(StorageError::ScopeDenied),
    }
}
pub(super) async fn consume(
    agent: &ManagedAgent<'_>,
    row: &ManagedResult,
    cancel: &Cancellation,
) -> Result<(String, bool), StorageError> {
    let profile = &agent.profile;
    let (text, tools) = output(row)?;
    let tag = format!("eval.managed.delivery.{}", row.request.as_str());
    let key = digest(row);
    let mark = read_snapshot(profile.store().as_ref(), &ReadOptions::default(), |s| {
        s.configuration().current(&ConfigScope::Workspace, &tag)
    })?;
    if let Some(mark) = mark {
        if mark.body != json!({"result":key}) {
            return Err(StorageError::ScopeDenied);
        }
    } else {
        attach_frames(agent, row, tag, key.clone()).await?;
    }
    let frames = match &row.response {
        ManagedResponse::Turn { turn } => turn.frames.as_slice(),
        _ => &[],
    };
    let mut calls = frames
        .iter()
        .filter_map(|f| match f {
            ManagedFrame::ToolCall {
                native_call_id,
                ordinal,
                ..
            } => Some((native_call_id, *ordinal)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let guard = crate::guarded_tools::GuardPlan::parse(&text);
    let guarded = guard.is_some();
    let plan = if let Some(parsed) = guard {
        calls.sort_by_key(|(_, ordinal)| *ordinal);
        bind_source_plan(parsed, profile.guarded_policy().await?, &calls)
    } else {
        None
    };
    let mut completed = Vec::new();
    let mut refused = false;
    let mut stopped = false;
    for (i, (native_call_id, ordinal)) in calls.into_iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(StorageError::Cancelled);
        }
        let call = ToolCallKey {
            attempt_id: AttemptId(row.attempt.clone()),
            native_call_id: native_call_id.clone(),
            ordinal: Counter::new(i64::try_from(ordinal).map_err(|_| StorageError::ScopeDenied)?)
                .map_err(|_| StorageError::ScopeDenied)?,
        };
        let allowed = !guarded
            || (!stopped
                && plan.as_ref().is_some_and(|plan| {
                    crate::trials::permits_sync_guard(plan.steps[i].when.as_ref(), &completed)
                }));
        if guarded && (i == 0 || allowed) {
            agent
                .trials
                .settled_managed_turn(profile.clone(), row)
                .await?;
        }
        let result =
            settle_source(agent, row, call, guarded.then_some(&key), allowed, cancel).await?;
        completed.push(result);
        refused |= allowed && !result;
        stopped |= !result;
    }
    let cursor = row
        .transcript
        .as_ref()
        .ok_or(StorageError::ScopeDenied)?
        .after_sequence;
    let head = read_snapshot(profile.store().as_ref(), &ReadOptions::default(), |s| {
        s.sessions().provider_context_head(&row.session)
    })?
    .ok_or(StorageError::ScopeDenied)?;
    if head.observed_sequence <= cursor {
        crate::tool_turn::publish_managed_turn(agent.trials, profile.clone(), row.clone(), tools)
            .await?;
    }
    if refused {
        return Err(StorageError::ScopeDenied);
    }
    Ok((text, tools))
}
// Every call admitted by attach_frames is the native code.source query schema. Its
// ordinal identifies the call within the original immutable provider response.
fn bind_source_plan(
    parsed: Result<crate::guarded_tools::GuardPlan, &'static str>,
    enabled: bool,
    calls: &[(&String, u64)],
) -> Option<crate::guarded_tools::GuardPlan> {
    if !enabled || calls.windows(2).any(|p| p[0].1 >= p[1].1) {
        return None;
    }
    parsed
        .ok()
        .filter(|p| p.matches_tools(calls.iter().map(|_| "code_source_query")))
}

async fn attach_frames(
    agent: &ManagedAgent<'_>,
    row: &ManagedResult,
    tag: String,
    key: Digest,
) -> Result<(), StorageError> {
    let profile = &agent.profile;
    let t = row.transcript.as_ref().ok_or(StorageError::ScopeDenied)?;
    let mut staging = Staging {
        profile,
        blobs: vec![],
        committed: false,
    };
    let mut parts = vec![];
    let frames = match &row.response {
        ManagedResponse::Text { text } => {
            parts.push(Part::Text(text.clone()));
            &[][..]
        }
        ManagedResponse::Turn { turn } => &turn.frames[..],
        _ => return Err(StorageError::ScopeDenied),
    };
    let allowed = if frames
        .iter()
        .any(|f| matches!(f, ManagedFrame::ToolCall { .. }))
    {
        crate::providers::schemas::managed_plan_tools(profile.store().as_ref(), profile.actor())?
    } else {
        vec![]
    };
    let attempt = AttemptId(row.attempt.clone());
    for frame in frames {
        match frame {
            ManagedFrame::Text { text, .. } => {
                if let Some(Part::Text(previous)) = parts.last_mut() {
                    previous.push_str(text)
                } else {
                    parts.push(Part::Text(text.clone()))
                }
            }
            ManagedFrame::NativeContinuation { item } => parts.push(Part::Native(staging.add(
                &serde_json::to_vec(item).map_err(|_| StorageError::ScopeDenied)?,
                "ProviderNativeContinuation",
            )?)),
            ManagedFrame::ToolCall {
                native_call_id,
                ordinal,
                capability_id,
                input_schema,
                arguments_raw,
                native_item,
            } => {
                let schema = allowed
                    .iter()
                    .find(|s| {
                        &s.capability_id == capability_id
                            && json!(&s.input_schema) == json!(input_schema)
                            && s.wire_name == "code_source_query"
                    })
                    .ok_or(StorageError::ScopeDenied)?
                    .clone();
                let key = ToolCallKey {
                    attempt_id: attempt.clone(),
                    native_call_id: native_call_id.clone(),
                    ordinal: Counter::new(
                        i64::try_from(*ordinal).map_err(|_| StorageError::ScopeDenied)?,
                    )
                    .map_err(|_| StorageError::ScopeDenied)?,
                };
                let arguments = staging.add(arguments_raw.as_bytes(), "ProviderEvidence")?;
                let native = staging.add(
                    &serde_json::to_vec(native_item).map_err(|_| StorageError::ScopeDenied)?,
                    "ProviderEvidence",
                )?;
                parts.push(Part::Call {
                    key,
                    schema,
                    arguments,
                    native,
                });
            }
        }
    }
    if parts.is_empty() {
        return Err(StorageError::ScopeDenied);
    }
    let p = profile.clone();
    let receipt = row.clone();
    agent
        .trials
        .settled_managed_turn(p.clone(), &receipt)
        .await?;
    let blobs = staging.blobs.clone();
    let binding = t.binding.clone();
    let after = t.after_sequence;
    let attach = move |tx: &mut dyn WriteTransaction| {
        if let Some(prior) = tx.configuration().current(&ConfigScope::Workspace, &tag)? {
            return if prior.body == json!({"result":key}) {
                Ok(false)
            } else {
                Err(StorageError::ScopeDenied)
            };
        }
        let session = tx
            .sessions()
            .session(&receipt.session)?
            .filter(|s| {
                !s.closed()
                    && s.agent_id == *p.actor().principal()
                    && s.last_durable_sequence() == after
                    && s.context_epoch == binding.context_epoch.get()
            })
            .ok_or(StorageError::ScopeDenied)?;
        let pin = tx
            .router()
            .session_pin(&session.id)?
            .ok_or(StorageError::ScopeDenied)?;
        if !matches!(receipt.effect,ManagedEffectRef::Conversation{ref pin_id,..} if pin_id==&pin.pin_id)
            || pin.model_id != receipt.model
            || pin.connection_id != receipt.connection
        {
            return Err(StorageError::ScopeDenied);
        }
        let project = p
            .actor()
            .project_id()
            .cloned()
            .ok_or(StorageError::ScopeDenied)?;
        let mut artifacts = Vec::with_capacity(blobs.len());
        for (blob, kind) in blobs {
            let publication = HostArtifactPublication {
                title: kind,
                media_type: "application/json",
                provenance: json!({
                    "kind": kind,
                    "requestId": receipt.request,
                    "attemptId": receipt.attempt,
                    "sessionId": session.id,
                    "nativeBinding": binding,
                }),
                scope: ArtifactScope::Project(project.clone()),
                owner: p.actor().principal().clone(),
            };
            let version = p
                .artifacts()
                .commit_host_bytes_in_scope(tx, &blob, publication)?;
            artifacts.push(version_ref(&version));
        }
        let mut bodies = vec![];
        for part in parts {
            bodies.push(match part {
                Part::Text(visible_text) => TranscriptBody::AssistantAttempt {
                    request_id: receipt.request.clone(),
                    attempt_id: attempt.clone(),
                    visible_text,
                    interrupted: false,
                },
                Part::Native(i) => TranscriptBody::NativeItem {
                    binding: binding.clone(),
                    artifact: artifacts[i].clone(),
                },
                Part::Call {
                    key,
                    schema,
                    arguments,
                    native,
                } => TranscriptBody::ToolCallRecorded {
                    tool_call: CompleteToolCall {
                        call: key,
                        capability_id: schema.capability_id,
                        input_schema: schema.input_schema,
                        arguments: artifacts[arguments].clone(),
                        native_item: artifacts[native].clone(),
                    },
                },
            });
        }
        append(tx, &p, &session, bodies)?;
        tx.configuration().append_revision(
            &ConfigScope::Workspace,
            &tag,
            1,
            1,
            json!({"result":key}),
        )?;
        Ok(true)
    };
    staging.committed = store::write(profile.store(), WriteOptions::observed(), attach).await?;
    Ok(())
}

fn append(
    tx: &mut dyn WriteTransaction,
    p: &ManagedProfile,
    session: &devworks_core::ports::storage::StoredSession,
    bodies: Vec<TranscriptBody>,
) -> Result<(), StorageError> {
    let batch = batch_of(
        &session.id,
        tx.new_id(IdKind::TranscriptBatch),
        session.context_epoch,
        session.next_sequence,
        bodies,
        || tx.new_id(IdKind::TranscriptEntry),
    );
    match SessionWriter::append_in(tx, p.actor(), &SessionBatch::entries(batch))? {
        BatchOutcome::Accepted(_) => Ok(()),
        _ => Err(StorageError::ScopeDenied),
    }
}

async fn settle_source(
    agent: &ManagedAgent<'_>,
    receipt: &ManagedResult,
    call: ToolCallKey,
    decision: Option<&Digest>,
    allowed: bool,
    cancel: &Cancellation,
) -> Result<bool, StorageError> {
    enum Pending {
        Settled(bool),
        Read(Box<CompleteToolCall>),
    }
    let p = agent.profile.clone();
    let session = receipt.session.clone();
    let check = call.clone();
    let tag = decision.map(|decision| {
        let witness = digest(&(decision, &call, allowed));
        format!("eval.managed.guard.{}", witness.as_str())
    });
    let checked_tag = tag.clone();
    let stopping = cancel.clone();
    let pending = store::write(agent.profile.store(), WriteOptions::observed(), move |tx| {
        let s = tx
            .sessions()
            .session(&session)?
            .filter(|s| !s.closed() && s.agent_id == *p.actor().principal())
            .ok_or(StorageError::ScopeDenied)?;
        let row = tx
            .sessions()
            .tool_call(&session, &check.attempt_id.0, &check.native_call_id)?
            .filter(|r| r.ordinal == check.ordinal.get())
            .ok_or(StorageError::ScopeDenied)?;
        if let Some(outcome) = row.outcome {
            if let Some(tag) = &checked_tag
                && tx
                    .configuration()
                    .current(&ConfigScope::Workspace, tag)?
                    .is_none_or(|mark| {
                        mark.body != json!({"outcome":outcome,"sequence":row.response_sequence})
                    })
            {
                return Err(StorageError::ScopeDenied);
            }
            return Ok(Pending::Settled(outcome == "Completed"));
        }
        if stopping.is_cancelled() {
            return Err(StorageError::Cancelled);
        }
        if !allowed {
            append(
                tx,
                &p,
                &s,
                vec![TranscriptBody::ToolResponseRecorded {
                    call: check,
                    outcome: ToolOutcome::CancelledBeforeDispatch,
                }],
            )?;
            tx.configuration().append_revision(
                &ConfigScope::Workspace,
                checked_tag.as_deref().ok_or(StorageError::ScopeDenied)?,
                1,
                1,
                json!({"outcome":"CancelledBeforeDispatch","sequence":s.next_sequence}),
            )?;
            return Ok(Pending::Settled(false));
        }
        let entry = tx
            .sessions()
            .entries(&session, row.call_sequence - 1, 1)?
            .pop()
            .ok_or(StorageError::ScopeDenied)?;
        let TranscriptBody::ToolCallRecorded { tool_call } =
            serde_json::from_value(entry.body).map_err(|_| StorageError::ScopeDenied)?
        else {
            return Err(StorageError::ScopeDenied);
        };
        if !devworks_core::services::sessions::transcript::tool_dispatch_started(
            tx.sessions(),
            &session,
            &check,
            row.call_sequence,
            s.last_durable_sequence(),
        )? {
            append(
                tx,
                &p,
                &s,
                vec![TranscriptBody::ToolDispatchStarted { call: check }],
            )?;
        }
        Ok(Pending::Read(Box::new(tool_call)))
    })
    .await?;
    let recorded = match pending {
        Pending::Settled(complete) => return Ok(complete),
        Pending::Read(r) => r,
    };
    let p = &agent.profile;
    if cancel.is_cancelled() {
        return Err(StorageError::Cancelled);
    }
    let result = read_source(agent, receipt, &recorded).await;
    let mut stage = Staging {
        profile: p,
        blobs: vec![],
        committed: false,
    };
    let outcome = match result {
        Ok(page) => Some(stage.add(
            &serde_json::to_vec(&page).map_err(|_| StorageError::ScopeDenied)?,
            "ToolResult",
        )?),
        Err(StorageError::Cancelled) => return Err(StorageError::Cancelled),
        Err(StorageError::ScopeDenied | StorageError::InvalidRecord(_)) => None,
        Err(e) => return Err(e),
    };
    // Recheck the parent publication and original source fence before copying any page into
    // the private transcript. A definitive refusal records only its bounded reason code.
    agent
        .trials
        .settled_managed_turn(p.clone(), receipt)
        .await?;
    let session = receipt.session.clone();
    let p = p.clone();
    let result_blob = stage.blobs.first().cloned();
    let settle = move |tx: &mut dyn WriteTransaction| {
        let s = tx
            .sessions()
            .session(&session)?
            .filter(|s| !s.closed() && s.agent_id == *p.actor().principal())
            .ok_or(StorageError::ScopeDenied)?;
        let previous = tx
            .sessions()
            .tool_call(&session, &call.attempt_id.0, &call.native_call_id)?
            .filter(|r| r.ordinal == call.ordinal.get())
            .ok_or(StorageError::ScopeDenied)?;
        if let Some(outcome) = previous.outcome {
            if let Some(tag) = &tag
                && tx
                    .configuration()
                    .current(&ConfigScope::Workspace, tag)?
                    .is_none_or(|mark| {
                        mark.body
                            != json!({"outcome":outcome,"sequence":previous.response_sequence})
                    })
            {
                return Err(StorageError::ScopeDenied);
            }
            return Ok((false, outcome == "Completed"));
        }
        let completed = outcome.is_some();
        let outcome = if let Some((blob, kind)) = result_blob {
            let publication = HostArtifactPublication {
                title: "Authorized review source",
                media_type: "application/json",
                provenance: json!({
                    "kind": kind,
                    "sessionId": session,
                    "attemptId": call.attempt_id,
                    "call": call,
                }),
                scope: ArtifactScope::Project(
                    p.actor()
                        .project_id()
                        .cloned()
                        .ok_or(StorageError::ScopeDenied)?,
                ),
                owner: p.actor().principal().clone(),
            };
            let version = p
                .artifacts()
                .commit_host_bytes_in_scope(tx, &blob, publication)?;
            ToolOutcome::Completed {
                artifacts: vec![version_ref(&version)],
            }
        } else {
            ToolOutcome::Failed {
                code: Id::new("source_refused").expect("static refusal code"),
            }
        };
        append(
            tx,
            &p,
            &s,
            vec![TranscriptBody::ToolResponseRecorded { call, outcome }],
        )?;
        if let Some(tag) = &tag {
            tx.configuration().append_revision(&ConfigScope::Workspace, tag, 1, 1,
                json!({"outcome":if completed { "Completed" } else { "Failed" },"sequence":s.next_sequence}))?;
        }
        Ok((true, completed))
    };
    let (written, completed) =
        store::write(agent.profile.store(), WriteOptions::observed(), settle).await?;
    stage.committed = written;
    Ok(completed)
}

async fn read_source(
    agent: &ManagedAgent<'_>,
    receipt: &ManagedResult,
    recorded: &CompleteToolCall,
) -> Result<devworks_core::protocol::data::GraphPage, StorageError> {
    let p = &agent.profile;
    let allowed = crate::providers::schemas::managed_plan_tools(p.store().as_ref(), p.actor())?;
    if !allowed.iter().any(|s| {
        s.capability_id == recorded.capability_id
            && s.wire_name == "code_source_query"
            && json!(s.input_schema) == json!(recorded.input_schema)
    }) {
        return Err(StorageError::ScopeDenied);
    }
    let (raw, _) = p
        .artifacts()
        .read_exact(
            p.store().as_ref(),
            p.actor(),
            &recorded.arguments,
            1024 * 1024,
        )
        .map_err(|_| StorageError::ScopeDenied)?;
    let args = devworks_core::framing::parse(&raw).map_err(|_| StorageError::ScopeDenied)?;
    let frame = crate::tool_turn::frame(
        &receipt.session,
        &recorded.call,
        devworks_core::registry::find("code.source").ok_or(StorageError::ScopeDenied)?,
        devworks_core::registry::Mode::Query,
        devworks_core::registry::SchemaRevision(
            u32::try_from(recorded.input_schema.revision.get())
                .map_err(|_| StorageError::ScopeDenied)?,
        ),
        args,
    )
    .map_err(|_| StorageError::ScopeDenied)?;
    let mut value: Value = serde_json::from_slice(&frame).map_err(|_| StorageError::ScopeDenied)?;
    value
        .as_object_mut()
        .ok_or(StorageError::ScopeDenied)?
        .remove("schemaRevision");
    p.read_plan_source(
        agent.parent.clone(),
        serde_json::from_value(value).map_err(|_| StorageError::ScopeDenied)?,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn guarded_managed_reads_bind_the_exact_sorted_call_window() {
        let text = r#"DEVWORKS_GUARDED_V1 {"steps":[{"tool":"code_source_query"},{"tool":"code_source_query","when":{"kind":"completed","after":0}}]}"#;
        let parsed = || crate::guarded_tools::GuardPlan::parse(text).unwrap();
        let first = String::from("first-native-id");
        let second = String::from("second-native-id");
        let calls = [(&first, 4), (&second, 7)];
        let plan = bind_source_plan(parsed(), true, &calls).unwrap();
        assert!(!crate::trials::permits_sync_guard(
            plan.steps[1].when.as_ref(),
            &[]
        ));
        assert!(!crate::trials::permits_sync_guard(
            plan.steps[1].when.as_ref(),
            &[false]
        ));
        assert!(crate::trials::permits_sync_guard(
            plan.steps[1].when.as_ref(),
            &[true]
        ));
        assert!(bind_source_plan(parsed(), false, &calls).is_none());
        assert!(bind_source_plan(parsed(), true, &calls[..1]).is_none());
        assert!(bind_source_plan(parsed(), true, &[(&first, 4), (&second, 4)]).is_none());
        let wrong = text.replace("code_source_query", "other");
        assert!(
            bind_source_plan(
                crate::guarded_tools::GuardPlan::parse(&wrong).unwrap(),
                true,
                &calls
            )
            .is_none()
        );
    }
}
