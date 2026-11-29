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
        provider::{ArtifactRef, CompleteToolCall, ToolCallKey, ToolOutcome, TranscriptBody},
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
        result: usize,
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
        // A replay after additional turns already has their context head.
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
            crate::tool_turn::publish_managed_turn(
                agent.trials,
                profile.clone(),
                row.clone(),
                tools,
            )
            .await?;
        }
        return Ok((text, tools));
    }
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
    let allowed = if tools {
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
                let arguments = devworks_core::framing::parse(arguments_raw.as_bytes())
                    .map_err(|_| StorageError::ScopeDenied)?;
                let frame = crate::tool_turn::frame(
                    &row.session,
                    &key,
                    devworks_core::registry::find("code.source")
                        .ok_or(StorageError::ScopeDenied)?,
                    devworks_core::registry::Mode::Query,
                    devworks_core::registry::SchemaRevision(
                        u32::try_from(input_schema.revision.get())
                            .map_err(|_| StorageError::ScopeDenied)?,
                    ),
                    arguments,
                )
                .map_err(|_| StorageError::ScopeDenied)?;
                let mut value: Value =
                    serde_json::from_slice(&frame).map_err(|_| StorageError::ScopeDenied)?;
                value
                    .as_object_mut()
                    .ok_or(StorageError::ScopeDenied)?
                    .remove("schemaRevision");
                let result = profile
                    .read_plan_source(
                        agent.parent.clone(),
                        serde_json::from_value(value).map_err(|_| StorageError::ScopeDenied)?,
                    )
                    .await?;
                let arguments = staging.add(arguments_raw.as_bytes(), "ProviderEvidence")?;
                let native = staging.add(
                    &serde_json::to_vec(native_item).map_err(|_| StorageError::ScopeDenied)?,
                    "ProviderEvidence",
                )?;
                let result = staging.add(
                    &serde_json::to_vec(&result).map_err(|_| StorageError::ScopeDenied)?,
                    "ToolResult",
                )?;
                parts.push(Part::Call {
                    key,
                    schema,
                    arguments,
                    native,
                    result,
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
    let committed=store::write(profile.store(),WriteOptions::observed(),move |tx|{
        if let Some(prior)=tx.configuration().current(&ConfigScope::Workspace,&tag)?{
            return if prior.body==json!({"result":key}){Ok(false)}else{Err(StorageError::ScopeDenied)}
        }
        let session=tx.sessions().session(&receipt.session)?.filter(|s|!s.closed() && s.agent_id==*p.actor().principal() && s.last_durable_sequence()==after && s.context_epoch==binding.context_epoch.get()).ok_or(StorageError::ScopeDenied)?;
        let pin=tx.router().session_pin(&session.id)?.ok_or(StorageError::ScopeDenied)?;
        if !matches!(receipt.effect,ManagedEffectRef::Conversation{ref pin_id,..} if pin_id==&pin.pin_id) || pin.model_id!=receipt.model || pin.connection_id!=receipt.connection{return Err(StorageError::ScopeDenied)}
        let artifacts=blobs.iter().map(|(blob,kind)|{
            let v=p.artifacts().commit_host_bytes_in_scope(tx,blob,HostArtifactPublication{
                title:kind,media_type:"application/json",provenance:json!({"kind":kind,"requestId":receipt.request,"attemptId":receipt.attempt,"sessionId":session.id,"nativeBinding":binding}),
                scope:ArtifactScope::Project(p.actor().project_id().cloned().ok_or(StorageError::ScopeDenied)?),owner:p.actor().principal().clone(),
            })?;Ok(version_ref(&v))
        }).collect::<Result<Vec<ArtifactRef>,StorageError>>()?;
        let mut bodies=vec![];let mut outcomes=vec![];
        for part in parts{
            match part{
                Part::Text(visible_text)=>bodies.push(TranscriptBody::AssistantAttempt{request_id:receipt.request.clone(),attempt_id:attempt.clone(),visible_text,interrupted:false}),
                Part::Native(i)=>bodies.push(TranscriptBody::NativeItem{binding:binding.clone(),artifact:artifacts[i].clone()}),
                Part::Call{key,schema,arguments,native,result}=>{
                    bodies.push(TranscriptBody::ToolCallRecorded{tool_call:CompleteToolCall{call:key.clone(),capability_id:schema.capability_id,input_schema:schema.input_schema,
                        arguments:artifacts[arguments].clone(),native_item:artifacts[native].clone()}});
                    outcomes.push(TranscriptBody::ToolDispatchStarted{call:key.clone()});
                    outcomes.push(TranscriptBody::ToolResponseRecorded{call:key,outcome:ToolOutcome::Completed{artifacts:vec![artifacts[result].clone()]}});
                }
            }
        }
        bodies.extend(outcomes);
        let batch=batch_of(&session.id,tx.new_id(IdKind::TranscriptBatch),session.context_epoch,session.next_sequence,bodies,||tx.new_id(IdKind::TranscriptEntry));
        match SessionWriter::append_in(tx,p.actor(),&SessionBatch::entries(batch))?{
            BatchOutcome::Accepted(_)=>{},_=>return Err(StorageError::ScopeDenied)
        }
        tx.configuration().append_revision(&ConfigScope::Workspace,&tag,1,1,json!({"result":key}))?;
        Ok(true)
    }).await?;
    staging.committed = committed;
    drop(staging);
    crate::tool_turn::publish_managed_turn(agent.trials, profile.clone(), row.clone(), tools)
        .await?;
    Ok((text, tools))
}
