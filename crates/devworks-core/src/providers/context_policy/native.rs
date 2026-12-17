//! Apply the selected policy to a transient copy of the provider frame.
use super::*;
use crate::protocol::provider::ArtifactRef;
use crate::providers::{
    PreparedTool,
    capabilities::Capabilities,
    context::{CacheBreakpoint, ContentBlock, ProviderContext, ResultBlock},
    recording::ToolSourceDigests,
};

pub(crate) struct Projection {
    pub delivery: ContextDelivery,
    pub dream_views: std::collections::HashSet<crate::kernel::dreaming_history::DreamGraphView>,
    pub tool_source_digests: ToolSourceDigests,
}

fn cache_prefix(context: &mut ProviderContext, caps: &Capabilities, session: &str) -> bool {
    match StableCachePrefix::select(context, caps) {
        Some(StableCachePrefix::AnthropicBreakpoint) => {
            context.instructions.last_mut().expect("nonempty").cache =
                Some(CacheBreakpoint { ttl: None });
        }
        Some(StableCachePrefix::OpenAiPromptKey) => {
            let prefix: Vec<_> = context.instructions.iter().map(|i| &i.text).collect();
            context.parameters.prompt_cache_key =
                Some(sha256_hex(json!([session, prefix]).to_string().as_bytes()));
        }
        None => return false,
    }
    true
}

fn artifact_window(data: &Value) -> Option<String> {
    if data.pointer("/result/kind")?.as_str()? != "artifacts.read" {
        return None;
    }
    let page = data.pointer("/result/value")?;
    Some(format!(
        "{}/{}/{}/{}",
        page["artifact"]["artifactId"].as_str()?,
        page["artifact"]["versionId"].as_str()?,
        page["artifact"]["sha256"].as_str()?,
        page["firstByte"].as_str()?
    ))
}
/// Count only new reads in the latest exchange. Previous full results are revisited in
/// every continuation, but the corresponding physical read took place just once.
pub(crate) fn measure(context: &ProviderContext, tools: &[PreparedTool]) -> ContextDelivery {
    let mut stats = ContextDelivery::default();
    let mut calls = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for (index, msg) in context.messages.iter().enumerate() {
        let latest = index + 1 == context.messages.len();
        for block in &msg.content {
            match block {
                ContentBlock::ToolCall {
                    call_id,
                    wire_name,
                    arguments,
                } => {
                    calls.insert(call_id, (wire_name, arguments.sha256.as_str()));
                }
                ContentBlock::ToolResult {
                    call_id,
                    content,
                    is_error,
                    ..
                } => {
                    let bytes: usize = content
                        .iter()
                        .map(|r| {
                            if let ResultBlock::Text { text } = r {
                                text.len()
                            } else {
                                0
                            }
                        })
                        .sum();
                    stats.original_bytes += bytes;
                    let Some((name, digest)) = calls.remove(call_id) else {
                        continue;
                    };
                    let read = tools
                        .iter()
                        .find(|tool| &tool.wire_name == name)
                        .is_some_and(|tool| {
                            let cap = tool.capability_id.as_str();
                            cap.starts_with("devworks-query/")
                                || cap == "devworks/artifacts.read"
                                || cap == "devworks/sessions.transcript"
                                || cap.starts_with("dreaming/")
                                    && matches!(
                                        name.as_str(),
                                        "dream_read_prior"
                                            | "dream_read"
                                            | "dream_work_trail"
                                            | "dream_search_graph"
                                            | "dream_read_source"
                                            | "dream_review_queue"
                                            | "dream_similar"
                                            | "dream_lessons"
                                    )
                        });
                    if !read {
                        continue;
                    }
                    let window = content.iter().find_map(|part| {
                        let ResultBlock::Text { text } = part else {
                            return None;
                        };
                        if !text.contains("artifacts.read") {
                            return None;
                        }
                        artifact_window(&serde_json::from_str(text).ok()?)
                    });
                    let repeated =
                        !seen.insert((name, window.clone().unwrap_or_else(|| digest.to_owned())));
                    if latest {
                        let recovery = name == "dream_read_prior" || window.is_some() && repeated;
                        let delivered = if *is_error { 0 } else { bytes };
                        if recovery {
                            stats.recovery_reads += 1;
                            stats.recovery_bytes += delivered;
                        }
                        if recovery || repeated {
                            stats.refetch_reads += 1;
                            stats.refetch_bytes += delivered;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    stats.delivered_bytes = stats.original_bytes;
    stats
}

/// Only transform plain successful tool-result text. Native blocks, call/argument bindings,
/// image and permission-checked document handles, instructions and tool schemas stay intact.
pub(crate) fn apply(
    context: &mut ProviderContext,
    policy: &ContextPolicy,
    tools: &[PreparedTool],
    caps: &Capabilities,
    session: &str,
    dream_operation: Option<&crate::protocol::OperationId>,
    materials: &dyn crate::providers::materialize::Materials,
) -> Result<Projection, crate::providers::ProviderError> {
    let dreaming = dream_operation.is_some();
    let mut dream_observations = Vec::new();
    let mut result_number = 0usize;
    let mut artifact_observations = Vec::new();
    let measurements = measure(context, tools);
    let mut calls = BTreeMap::new();
    let mut observations = Vec::new();
    let mut positions = Vec::new();
    let mut skills = BTreeSet::new();
    let mut read_windows = BTreeSet::new();
    let artifact_reader = tools.iter().find(|t| {
        matches!(
            t.capability_id.as_str(),
            "devworks/artifacts.read" | "devworks-query/artifacts.read"
        )
    });
    let transcript_reader = tools.iter().find(|t| {
        matches!(
            t.capability_id.as_str(),
            "devworks/sessions.transcript" | "devworks-query/sessions.transcript"
        )
    });
    let dream_reader = dreaming && tools.iter().any(|t| t.wire_name == "dream_read_prior");
    for (m, message) in context.messages.iter().enumerate() {
        for (b, block) in message.content.iter().enumerate() {
            match block {
                ContentBlock::ToolCall {
                    call_id,
                    wire_name,
                    arguments,
                } => {
                    calls.insert(call_id, (wire_name, arguments.sha256.as_str()));
                }
                ContentBlock::ToolResult {
                    call_id,
                    content,
                    is_error,
                    operation_id,
                    ..
                } => {
                    let Some((name, args)) = calls.remove(call_id) else {
                        continue;
                    };
                    result_number += 1;
                    let selected = tools
                        .iter()
                        .find(|t| t.wire_name == *name)
                        .map(|t| t.capability_id.as_str());
                    for (p, part) in content.iter().enumerate() {
                        let ResultBlock::Text { text } = part else {
                            continue;
                        };
                        let data = serde_json::from_str::<Value>(text).unwrap_or(Value::Null);
                        let value = &data["result"]["value"];
                        if dreaming
                            && matches!(
                                name.as_str(),
                                "dream_read_source" | "dream_search_graph" | "dream_read_prior"
                            )
                            && data["replay_archive"] != true
                            && data["result"].get("error").is_none()
                        {
                            let receipt = data["action_index"]
                                .as_i64()
                                .zip(data["expected_hash"].as_str().map(str::to_owned));
                            dream_observations.push((observations.len(), receipt));
                        }
                        if matches!(
                            selected,
                            Some("devworks/skills.read" | "devworks-query/skills.read")
                        ) && let Some(id) = value["content"]["versionId"].as_str()
                        {
                            skills.insert(id.to_owned());
                        }
                        let read_artifact = matches!(
                            selected,
                            Some("devworks/artifacts.read" | "devworks-query/artifacts.read")
                        );
                        if data.pointer("/result/kind").and_then(Value::as_str)
                            == Some("artifacts.read")
                            && value["kind"] == "Text"
                        {
                            let reference: Option<ArtifactRef> =
                                serde_json::from_value(value["artifact"].clone()).ok();
                            artifact_observations.push((observations.len(), reference));
                        }
                        let skill = read_artifact
                            && value["artifact"]["versionId"]
                                .as_str()
                                .is_some_and(|v| skills.contains(v))
                            || dreaming
                                && name == "dream_read_source"
                                && data["result"]["source"]["source"]["unitKey"]
                                    .as_str()
                                    .is_some_and(|p| p.ends_with("SKILL.md"));
                        let recovery_read = dreaming && name == "dream_read_prior"
                            || read_artifact
                                && artifact_window(&data)
                                    .is_some_and(|window| !read_windows.insert(window))
                                && !policy.relevant_skill_sections;
                        let recovery = if dream_reader {
                            match (
                                data["action_index"].as_i64(),
                                data["expected_hash"].as_str(),
                            ) {
                                (Some(index), Some(hash))
                                    if data["tool"] == **name
                                        && crate::fingerprint::is_sha256_hex(hash) =>
                                {
                                    Some(
                                        json!({"tool":"dream_read_prior","arguments":{"action_index":index,"expected_hash":hash}}),
                                    )
                                }
                                _ => None,
                            }
                        } else if read_artifact
                            && value["kind"] == "Text"
                            && value["content"].is_string()
                            && let Some(reader) = artifact_reader
                        {
                            // Read through the source owner's current access checks. Preserve the
                            // envelope and byte window needed to reconstruct the historical reply.
                            let mut metadata = data.clone();
                            *metadata
                                .pointer_mut("/result/value/content")
                                .expect("text content") =
                                json!({"fromRecovery":"result.value.content"});
                            let artifact = &value["artifact"];
                            let mut arguments = json!({"query":{"kind":"Read","artifactId":artifact["artifactId"],
                                "versionId":artifact["versionId"]},"limit":1});
                            if value["firstByte"] != "0" {
                                arguments["cursor"] = value["firstByte"].clone();
                            }
                            Some(
                                json!({"tool":reader.wire_name,"arguments":arguments,"envelope":metadata}),
                            )
                        } else if operation_id.is_some()
                            && let (Some(reader), Some(transcript)) =
                                (artifact_reader, transcript_reader)
                        {
                            Some(
                                json!({"tool":transcript.wire_name,"arguments":{"sessionId":session,"limit":100},"operationId":operation_id,
                                "instruction":"Find the OperationUpdate at the selected revision, then read its exact artifact.",
                                "artifactTool":reader.wire_name}),
                            )
                        } else {
                            None
                        };
                        let resolved = if let (Some(op), Some(raw)) =
                            (operation_id, text.strip_prefix("Tool operation update: "))
                        {
                            serde_json::from_str::<Value>(raw).ok().filter(|d| {
                                d["state"] == "ObservedComplete"
                                    && d["operationId"] == op.0.as_str()
                                    // Receipt of an MCP reply completes transport even when the tool failed.
                                    && d["untrustedRemoteContent"]["isError"] != true
                            })
                                .map(|d|json!({"operationId":op,"revision":d["revision"],"state":"ObservedComplete"}))
                        } else if dreaming
                            && name == "dream_propose"
                            && data["result"]["proposal"].is_object()
                        {
                            Some(
                                json!({"tool":name,"action_index":data["action_index"],"proposal":data["result"]["proposal"]["id"]}),
                            )
                        } else {
                            None
                        };
                        let failed = *is_error
                            || data.get("error").is_some()
                            || data["result"].get("error").is_some()
                            || matches!(
                                data["kind"].as_str(),
                                Some(
                                    "Rejected" | "Refused" | "Failed" | "Error" | "OutcomeUnknown"
                                )
                            )
                            || matches!(
                                data.pointer("/receipt/decision/kind")
                                    .and_then(Value::as_str),
                                Some("Refused" | "Accepted")
                            )
                            || operation_id.is_some() && resolved.is_none();
                        let id = format!("tool response {result_number}, block {}", p + 1);
                        observations.push(ContextObservation {
                            id,
                            source: if read_artifact && value["artifact"].is_object() {
                                format!(
                                    "{name}/{}/{}/{}",
                                    value["artifact"],
                                    value["firstByte"],
                                    value["testedRepository"]
                                )
                            } else {
                                // Source digests and policy revisions invalidate an earlier base.
                                format!(
                                    "{name}/{args}/{p}/{}/{}/{}",
                                    data["stamp"]["policyRevision"],
                                    data["stamp"]["scopeRevision"],
                                    data["result"]["source"]["source"]["sourceDigest"]
                                )
                            },
                            text: text.clone(),
                            is_error: failed,
                            skill,
                            recovery,
                            resolved,
                            recovery_read,
                        });
                        positions.push((m, b, p));
                    }
                }
                _ => {}
            }
        }
    }
    let refs: Vec<_> = artifact_observations
        .iter()
        .filter_map(|(_, r)| r.clone())
        .collect();
    let mut withheld = BTreeSet::new();
    if !artifact_observations.is_empty() {
        let mut visible = materials.page_sources(&refs)?.into_iter();
        for (index, reference) in artifact_observations {
            if reference.is_none() || visible.next().flatten().is_none() {
                withheld.insert(index);
            }
        }
    }
    let mut views = Default::default();
    if let Some(operation) = dream_operation
        && !dream_observations.is_empty()
    {
        let receipts: Vec<_> = dream_observations
            .iter()
            .filter_map(|(_, r)| r.clone())
            .collect();
        let (visible, qualified) = materials.visible_dream_receipts(operation, &receipts)?;
        views = qualified;
        let mut visible = visible.into_iter();
        for (index, receipt) in dream_observations {
            if receipt.is_none() || visible.next() != Some(true) {
                withheld.insert(index);
            }
        }
    }
    let unavailable_results = withheld.len();
    for &index in &withheld {
        let r = &mut observations[index];
        r.text="Evidence is unavailable in the current scope or revision. Request a fresh authorized read.".to_owned();
        r.is_error = true;
        let (m, b, _) = positions[index];
        if let ContentBlock::ToolResult { is_error, .. } = &mut context.messages[m].content[b] {
            *is_error = true;
        }
    }
    let task = context
        .messages
        .iter()
        .rev()
        .filter(|m| matches!(m.role, crate::providers::context::MessageRole::User))
        .flat_map(|m| m.content.iter().rev())
        .find_map(|b| {
            if let ContentBlock::Text { text, .. } = b {
                Some(text.as_str())
            } else {
                None
            }
        })
        .unwrap_or_default();
    let mut delivery = render_observations_for_task(policy, task, &mut observations);
    let mut tool_source_digests = ToolSourceDigests::new();
    for (index, (r, (m, b, p))) in observations.into_iter().zip(positions).enumerate() {
        if let ContentBlock::ToolResult {
            content,
            operation_id,
            ..
        } = &mut context.messages[m].content[b]
        {
            // A projection of authorized evidence still derives from the exact brokered result.
            // An unavailable marker carries no source binding for the withheld content.
            if !withheld.contains(&index)
                && let ResultBlock::Text { text } = &content[p]
                && text != &r.text
                && (p == 0 || operation_id.is_some() && text.starts_with("Tool operation update: "))
            {
                tool_source_digests.insert((m, b, p), sha256_hex(text.as_bytes()));
            }
            content[p] = ResultBlock::Text { text: r.text };
        }
    }
    delivery.recovery_reads = measurements.recovery_reads;
    delivery.recovery_bytes = measurements.recovery_bytes;
    delivery.refetch_reads = measurements.refetch_reads;
    delivery.refetch_bytes = measurements.refetch_bytes;
    delivery.cache_prefix_selected =
        policy.stable_cache_prefixes && cache_prefix(context, caps, session);
    delivery.unavailable_results = unavailable_results;
    Ok(Projection {
        delivery,
        dream_views: views,
        tool_source_digests,
    })
}
