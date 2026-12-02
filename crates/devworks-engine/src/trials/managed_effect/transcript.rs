//! Verify the ordered result the private native transcript actually consumed.
use super::*;
use crate::providers::managed_turn::ManagedFrame;
use devworks_core::fingerprint::sha256_hex;
use devworks_core::protocol::provider::TranscriptBody;
use std::collections::BTreeSet;

pub(super) fn attributed_native(
    source: &Value,
    host: &devworks_core::protocol::ActorId,
    request: &Id,
    attempt: &Id,
    session: &Id,
    binding: &devworks_core::protocol::provider::NativeBinding,
) -> bool {
    let d = &source["derived"];
    source["producedBy"] == json!(host)
        && source["principalKind"] == "Host"
        && devworks_core::kernel::derivation::DerivedKind::ProviderNativeContinuation.is_in(source)
        && d["requestId"] == json!(request)
        && d["attemptId"] == json!(attempt)
        && d["sessionId"] == json!(session)
        && d["nativeBinding"] == json!(binding)
}
pub(super) struct Delivery {
    expected: Vec<Value>,
    actual: Vec<Value>,
    required: BTreeSet<(String, i64)>,
    called: BTreeSet<(String, i64)>,
    settled: BTreeSet<(String, i64)>,
    observed: bool,
}
fn text(frames: &mut Vec<Value>, piece: &str) {
    if piece.is_empty() {
        return;
    }
    if let Some(Value::String(prior)) = frames.last_mut() {
        prior.push_str(piece);
    } else {
        frames.push(json!(piece));
    }
}
fn bytes(value: &Value) -> Result<String, StorageError> {
    Ok(sha256_hex(
        &serde_json::to_vec(value).map_err(|_| StorageError::ScopeDenied)?,
    ))
}
impl Delivery {
    pub(super) fn new(response: &ManagedResponse) -> Result<Self, StorageError> {
        let mut expected = vec![];
        let mut required = BTreeSet::new();
        match response {
            ManagedResponse::Text { text: piece } => text(&mut expected, piece),
            ManagedResponse::Turn { turn } => {
                for f in &turn.frames {
                    match f {
                        ManagedFrame::Text { text: piece, .. } => text(&mut expected, piece),
                        ManagedFrame::NativeContinuation { item } => {
                            expected.push(json!({"native":bytes(item)?}))
                        }
                        ManagedFrame::ToolCall {
                            native_call_id,
                            ordinal,
                            capability_id,
                            input_schema,
                            arguments_raw,
                            native_item,
                        } => {
                            let ordinal =
                                i64::try_from(*ordinal).map_err(|_| StorageError::ScopeDenied)?;
                            if !required.insert((native_call_id.clone(), ordinal)) {
                                return Err(StorageError::ScopeDenied);
                            }
                            expected.push(json!({"call":native_call_id,"ordinal":ordinal,"capability":capability_id,"schema":input_schema,"arguments":sha256_hex(arguments_raw.as_bytes()),"native":bytes(native_item)?}));
                        }
                    }
                }
            }
            _ => return Err(StorageError::ScopeDenied),
        }
        Ok(Self {
            expected,
            actual: vec![],
            required,
            called: BTreeSet::new(),
            settled: BTreeSet::new(),
            observed: false,
        })
    }
    pub(super) fn observe(
        &mut self,
        body: &TranscriptBody,
        request: &Id,
        attempt: &Id,
        native_ok: bool,
    ) -> Result<bool, StorageError> {
        match body {
            TranscriptBody::AssistantAttempt {
                request_id,
                attempt_id,
                visible_text,
                interrupted,
            } => {
                if request_id != request || &attempt_id.0 != attempt || *interrupted {
                    return Ok(false);
                }
                self.observed = true;
                text(&mut self.actual, visible_text);
            }
            TranscriptBody::NativeItem { artifact, .. } => {
                if !native_ok {
                    return Ok(false);
                }
                self.observed = true;
                self.actual.push(json!({"native":artifact.sha256}));
            }
            TranscriptBody::ToolCallRecorded { tool_call: c } => {
                if &c.call.attempt_id.0 != attempt
                    || !self
                        .called
                        .insert((c.call.native_call_id.clone(), c.call.ordinal.get()))
                {
                    return Ok(false);
                }
                self.observed = true;
                self.actual.push(json!({"call":c.call.native_call_id,"ordinal":c.call.ordinal.get(),"capability":c.capability_id,"schema":c.input_schema,"arguments":c.arguments.sha256,"native":c.native_item.sha256}));
            }
            TranscriptBody::ToolResponseRecorded { call, .. } if &call.attempt_id.0 == attempt => {
                let key = (call.native_call_id.clone(), call.ordinal.get());
                if !self.required.contains(&key) || !self.called.contains(&key) {
                    return Ok(false);
                }
                self.settled.insert(key);
            }
            _ => {}
        }
        Ok(self.actual.len() <= self.expected.len())
    }
    pub(super) fn complete(&self) -> bool {
        self.observed && self.expected == self.actual && self.required == self.settled
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::managed_turn::ManagedTurn;
    use devworks_core::protocol::{
        AttemptId, Counter,
        provider::{ArtifactRef, CompleteToolCall, NativeBinding, ToolCallKey, ToolOutcome},
    };
    fn id(name: &str) -> Id {
        Id::new(name.to_owned()).unwrap()
    }
    fn artifact(sha: &str) -> ArtifactRef {
        decoded(json!({"artifactId":"native","versionId":"version","sha256":sha,"byteLength":"2","mediaType":"application/json"})).unwrap()
    }
    fn pair() -> (ManagedFrame, TranscriptBody, TranscriptBody) {
        let schema: devworks_core::protocol::provider::SchemaRef =
            decoded(json!({"schemaId":"sample/input","revision":"1","sha256":"b".repeat(64)}))
                .unwrap();
        let capability: devworks_core::protocol::provider::QualifiedId =
            decoded(json!("sample/read")).unwrap();
        let native = json!({"id":"call"});
        let key = ToolCallKey {
            attempt_id: AttemptId(id("attempt")),
            native_call_id: "call".into(),
            ordinal: Counter::new(0).unwrap(),
        };
        let frame = ManagedFrame::ToolCall {
            native_call_id: "call".into(),
            ordinal: 0,
            capability_id: capability.clone(),
            input_schema: schema.clone(),
            arguments_raw: "{}".into(),
            native_item: native.clone(),
        };
        let body = TranscriptBody::ToolCallRecorded {
            tool_call: CompleteToolCall {
                call: key.clone(),
                capability_id: capability,
                input_schema: schema,
                arguments: artifact(&sha256_hex(b"{}")),
                native_item: artifact(&bytes(&native).unwrap()),
            },
        };
        (
            frame,
            body,
            TranscriptBody::ToolResponseRecorded {
                call: key,
                outcome: ToolOutcome::Completed { artifacts: vec![] },
            },
        )
    }
    fn text_frame(value: &str) -> ManagedFrame {
        ManagedFrame::Text {
            block_index: Counter::new(0).unwrap(),
            text: value.into(),
        }
    }
    fn text_body(value: &str) -> TranscriptBody {
        TranscriptBody::AssistantAttempt {
            request_id: id("request"),
            attempt_id: AttemptId(id("attempt")),
            visible_text: value.into(),
            interrupted: false,
        }
    }
    fn proof(frames: Vec<ManagedFrame>) -> Delivery {
        Delivery::new(&ManagedResponse::Turn {
            turn: ManagedTurn { frames },
        })
        .unwrap()
    }
    #[test]
    fn tool_only_and_interleaved_native_text_require_the_complete_ordered_settled_turn() {
        for with_text in [false, true] {
            let (frame, call, result) = pair();
            let mut frames = vec![frame];
            if with_text {
                frames.insert(0, text_frame("before"));
                frames.push(text_frame("after"));
            }
            let mut p = proof(frames);
            let r = id("request");
            let a = id("attempt");
            if with_text {
                assert!(p.observe(&text_body("before"), &r, &a, false).unwrap());
            }
            assert!(p.observe(&call, &r, &a, false).unwrap());
            assert!(!p.complete());
            if with_text {
                assert!(p.observe(&text_body("after"), &r, &a, false).unwrap());
            }
            assert!(!p.complete());
            assert!(p.observe(&result, &r, &a, false).unwrap());
            assert!(p.complete());
        }
    }
    #[test]
    fn an_identical_native_digest_from_a_different_turn_cannot_complete_the_current_partial_turn() {
        let item = json!({"reasoning":"retained"});
        let binding:NativeBinding=decoded(json!({"connectionId":"connection","modelId":"model","contextEpoch":"1","accountRevision":"1","endpointProfile":"CompatibleChat"})).unwrap();
        let host = devworks_core::protocol::ActorId(id("host"));
        let mut source = json!({"producedBy":host,"principalKind":"Host","derived":{"kind":"ProviderNativeContinuation","requestId":"request","attemptId":"old","sessionId":"session","nativeBinding":binding}});
        assert!(!attributed_native(
            &source,
            &host,
            &id("request"),
            &id("attempt"),
            &id("session"),
            &binding
        ));
        source["derived"]["attemptId"] = json!("attempt");
        assert!(attributed_native(
            &source,
            &host,
            &id("request"),
            &id("attempt"),
            &id("session"),
            &binding
        ));
        let mut unrelated = binding.clone();
        unrelated.connection_id = id("other");
        assert!(!attributed_native(
            &source,
            &host,
            &id("request"),
            &id("attempt"),
            &id("session"),
            &unrelated
        ));
        let native = TranscriptBody::NativeItem {
            binding,
            artifact: artifact(&bytes(&item).unwrap()),
        };
        let mut p = proof(vec![
            text_frame("start"),
            ManagedFrame::NativeContinuation { item },
        ]);
        assert!(
            p.observe(&text_body("start"), &id("request"), &id("attempt"), false)
                .unwrap()
        );
        assert!(
            !p.observe(&native, &id("request"), &id("attempt"), false)
                .unwrap()
        );
        assert!(!p.complete());
        assert!(
            p.observe(&native, &id("request"), &id("attempt"), true)
                .unwrap()
        );
        assert!(p.complete());
    }
}
