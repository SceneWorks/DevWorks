//! A decision accompanying the provider's native calls. Arguments remain the immutable
//! arguments of each selected call. Tool outputs never supply a plan or its predicates.
use devworks_core::protocol::provider::{CompleteToolCall, ProviderBody};
use serde::{Deserialize, Serialize};

const PREFIX: &str = "DEVWORKS_GUARDED_V1";
pub(crate) const INSTRUCTIONS: &str = r#"To preplan dependent calls, emit the selected native tool calls with their final arguments in one response. Begin assistant text with DEVWORKS_GUARDED_V1 followed by JSON such as {"steps":[{"tool":"first_wire_name"},{"tool":"second_wire_name","when":{"kind":"completed","after":0}}]}. List every call in native ordinal order. Use 2 through 8 steps. Each step after the first needs one earlier zero-based dependency. Use completed for a successful synchronous receipt, operationSucceeded for a journaled process that exits successfully, or trailMatch for a Dreaming work-trail summary that contains the exact kind, id and expected_hash of the dependent full read. A skipped call returns control to you."#;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GuardPlan {
    pub steps: Vec<GuardStep>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GuardStep {
    pub tool: String,
    pub when: Option<GuardCondition>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum GuardCondition {
    Completed { after: usize },
    OperationSucceeded { after: usize },
    TrailMatch { after: usize },
}
impl GuardCondition {
    pub fn after(&self) -> usize {
        match *self {
            Self::Completed { after }
            | Self::OperationSucceeded { after }
            | Self::TrailMatch { after } => after,
        }
    }
}

impl GuardPlan {
    pub fn parse(text: &str) -> Option<Result<Self, &'static str>> {
        let rest = text.trim_start().strip_prefix(PREFIX)?;
        Some((|| {
            if rest.len() > 8192 {
                return Err("guarded_plan_too_large");
            }
            let value = devworks_core::framing::parse(rest.as_bytes())
                .map_err(|_| "invalid_guarded_plan")?;
            let plan: Self = serde_json::from_value(value).map_err(|_| "invalid_guarded_plan")?;
            if !(2..=8).contains(&plan.steps.len())
                || !plan.steps.iter().enumerate().all(|(i, s)| {
                    !s.tool.is_empty()
                        && s.tool.len() <= 128
                        && match &s.when {
                            Some(g) => g.after() < i,
                            None => i == 0,
                        }
                })
            {
                return Err("invalid_guarded_dependencies");
            }
            Ok(plan)
        })())
    }

    pub fn matches_tools<'a>(&self, names: impl IntoIterator<Item = &'a str>) -> bool {
        self.steps.iter().map(|s| s.tool.as_str()).eq(names)
    }
}

/// Only settled provider output is passed here. Persist its exact call identities and
/// immutable argument/schema references so replay cannot substitute a transcript entry.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum BoundPlan {
    Invalid,
    Valid {
        plan: GuardPlan,
        calls: Vec<CompleteToolCall>,
    },
}

impl BoundPlan {
    pub fn from_bodies<'a>(
        bodies: impl Iterator<Item = &'a ProviderBody> + Clone,
        wire: impl Fn(&CompleteToolCall) -> Option<String>,
    ) -> Option<Self> {
        let mut chunks = bodies.clone().filter_map(|b| match b {
            ProviderBody::TextDelta { text, .. } => Some(text.as_str()),
            _ => None,
        });
        let mut prefix = String::new();
        for chunk in chunks.by_ref() {
            let part = if prefix.is_empty() {
                chunk.trim_start()
            } else {
                chunk
            };
            if part.is_empty() {
                continue;
            }
            if prefix.len().saturating_add(part.len()) > 8256 {
                let begins = prefix
                    .chars()
                    .chain(part.chars())
                    .take(PREFIX.len())
                    .eq(PREFIX.chars());
                return begins.then_some(Self::Invalid);
            }
            prefix.push_str(part);
            if !(PREFIX.starts_with(&prefix) || prefix.starts_with(PREFIX)) {
                return None;
            }
        }
        let parsed = GuardPlan::parse(&prefix)?;
        let Ok(plan) = parsed else {
            return Some(Self::Invalid);
        };
        let mut calls = bodies
            .filter_map(|b| match b {
                ProviderBody::ToolCallComplete { tool_call } => Some(tool_call),
                _ => None,
            })
            .take(9)
            .collect::<Vec<_>>();
        calls.sort_by_key(|c| c.call.ordinal.get());
        let names = calls.iter().map(|c| wire(c)).collect::<Option<Vec<_>>>();
        if calls
            .windows(2)
            .any(|c| c[0].call.ordinal == c[1].call.ordinal)
            || !names.is_some_and(|n| plan.matches_tools(n.iter().map(String::as_str)))
        {
            return Some(Self::Invalid);
        }
        Some(Self::Valid {
            plan,
            calls: calls.into_iter().cloned().collect(),
        })
    }
    pub fn bound(
        &self,
        call: &CompleteToolCall,
    ) -> Option<(&GuardStep, Option<&CompleteToolCall>)> {
        let Self::Valid { plan, calls } = self else {
            return None;
        };
        let idx = calls.iter().position(|c| c == call)?;
        let step = plan.steps.get(idx)?;
        Some((step, step.when.as_ref().and_then(|g| calls.get(g.after()))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn guarded_plan_requires_backward_dependencies_and_exact_window() {
        for bad in [
            r#"{"steps":[{"tool":"build"},{"tool":"test","when":{"kind":"completed","after":1}}]}"#,
            r#"{"steps":[{"tool":"build"},{"tool":"test","when":{"kind":"textContains","after":0}}]}"#,
            r#"{"steps":[{"tool":"build"},{"tool":"test"}]}"#,
        ] {
            assert!(
                GuardPlan::parse(&format!("{PREFIX} {bad}"))
                    .unwrap()
                    .is_err()
            );
        }
        let good = GuardPlan::parse(&format!(r#"{PREFIX} {{"steps":[{{"tool":"build"}},{{"tool":"test","when":{{"kind":"operationSucceeded","after":0}}}}]}}"#)).unwrap().unwrap();
        assert!(good.matches_tools(["build", "test"]));
        assert!(!good.matches_tools(["test", "build"]));
    }
    #[test]
    fn guarded_bindings_pin_native_identity_schema_and_exact_arguments() {
        use serde_json::json;
        let reference = json!({"artifactId":"args","versionId":"v1","sha256":"a".repeat(64),"byteLength":"42","mediaType":"application/json"});
        let call = |index: i64| {
            serde_json::from_value::<CompleteToolCall>(json!({
            "call":{"attemptId":"a","ordinal":index.to_string(),"nativeCallId":format!("c{index}")},
            "capabilityId":"devworks/process.execute","inputSchema":{"schemaId":"devworks/process","revision":"1","sha256":"b".repeat(64)},
            "arguments":reference,"nativeItem":reference
        })).unwrap()
        };
        let one = call(2);
        let two = call(4);
        let bodies=[ProviderBody::TextDelta{block_index:devworks_core::protocol::Counter::new(0).unwrap(),text:r#"DEVWORKS_GUARDED_V1 {"steps":[{"tool":"compile"},{"tool":"test","when":{"kind":"operationSucceeded","after":0}}]}"#.into()},
            ProviderBody::ToolCallComplete{tool_call:two.clone()},ProviderBody::ToolCallComplete{tool_call:one.clone()}];
        let plan = BoundPlan::from_bodies(bodies.iter(), |c| {
            Some(if c == &one { "compile" } else { "test" }.into())
        })
        .unwrap();
        assert_eq!(plan.bound(&two).unwrap().1, Some(&one));
        let mut altered = two;
        altered.arguments.version_id = devworks_core::protocol::Id::new("v2").unwrap();
        assert!(plan.bound(&altered).is_none());
    }
}
