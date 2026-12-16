//! Local trial projections. The run owns every original response and the frozen access
//! boundary. Recovery reads those bytes and never dispatches the original action.
use super::*;
use devworks_core::providers::context_policy::{
    ContextDelivery, ContextObservation, ContextPolicy, render_observations_for_task,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrialContextDelivery {
    #[serde(flatten)]
    pub delivery: ContextDelivery,
    pub prompt_bytes: usize,
    /// Present on a recovery attempt. A refusal returns zero original bytes.
    pub recovery_action_bytes: Option<usize>,
}

pub(super) struct TrialContext {
    prefix: String,
    task: String,
    policy: ContextPolicy,
}

fn historical_read(policy: ContextPolicy) -> bool {
    policy.retrievable_references
        || policy.compaction_timing
        || policy.resolved_operation_summaries
        || policy.relevant_skill_sections
}

// An Applied receipt can invalidate earlier workspace, queue, or service state.
// Reading a file only allocates an immutable process output page.
fn state_changed(step: &TrialStep) -> bool {
    if step.action.get("guarded").is_some() {
        return true;
    }
    step.action.get("operation").is_some()
        && step.observation.pointer("/receipt/decision/kind") == Some(&json!("Applied"))
        && !(step.action["operation"] == "process.execute"
            && step.action.pointer("/arguments/spec/executableRef") == Some(&json!("read-file")))
}

fn admitted(step: &TrialStep) -> bool {
    let Some(operation) = step.action.get("operation").and_then(Value::as_str) else {
        return false;
    };
    // Keep check and review findings verbatim, including failing checks in successful replies.
    !matches!(operation, "github.checks" | "github.reviews")
        && (step.observation["kind"] == "Result"
            || matches!(
                step.observation
                    .pointer("/receipt/decision/kind")
                    .and_then(Value::as_str),
                Some("Applied" | "NoChange")
            ))
}

fn recipe(step: &TrialStep, text: &str) -> Value {
    json!({"recover":{"turn":step.turn,"requestId":step.request_id,"sha256":sha256_hex(text.as_bytes())}})
}

fn visible(step: &TrialStep, private: &BTreeSet<Resource>) -> bool {
    step.resolved.iter().all(|r| !private.contains(r))
}

impl TrialContext {
    pub(super) fn new(mut scenario: Value, policy: ContextPolicy) -> Self {
        let task = scenario["task"].as_str().unwrap_or_default().to_owned();
        if historical_read(policy) {
            scenario["recovery"] = json!(
                "Copy a readExact action verbatim to read that exact earlier sandbox observation. It never repeats an operation. Result IDs are turn ordinals. After a stale reference, inspect the current state."
            );
        }
        let prefix = format!(r#"{{"scenario":{scenario},"transcript":["#);
        Self {
            prefix,
            task,
            policy,
        }
    }

    pub(super) fn recover(
        &self,
        action: &Value,
        steps: &[TrialStep],
        private: &BTreeSet<Resource>,
    ) -> Option<Step> {
        if !historical_read(self.policy) || action.get("recover").is_none() {
            return None;
        }
        let original = action["recover"]["turn"]
            .as_u64()
            .and_then(|turn| u8::try_from(turn).ok())
            .and_then(|turn| steps.binary_search_by_key(&turn, |step| step.turn).ok())
            .and_then(|index| {
                let step = steps.get(index)?;
                (visible(step, private)
                    && admitted(step)
                    && !steps[index + 1..].iter().any(state_changed)
                    && *action == recipe(step, &step.observation.to_string()))
                .then_some(step)
            });
        Some(Step {
            observation: original.map_or_else(
                || json!({"error":"stale or unavailable trial observation; read current state"}),
                |s| s.observation.clone(),
            ),
            resolved: original.map(|s| s.resolved.clone()).unwrap_or_default(),
            answer: None,
            fatal: None,
            completed: false,
        })
    }

    pub(super) fn prompt(
        &self,
        steps: &[TrialStep],
        private: &BTreeSet<Resource>,
        cancel: &Cancellation,
    ) -> Result<(String, TrialContextDelivery), &'static str> {
        let mut observations = Vec::with_capacity(steps.len());
        let changed = steps.iter().rposition(state_changed);
        let refresh = steps.last().is_some_and(|s| {
            s.action.get("recover").is_some() && s.observation.get("error").is_some()
        });
        let unavailable = json!({"error":"prior observation unavailable"});

        for (index, step) in steps.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err("cancelled");
            }
            let allowed = visible(step, private);
            let projected;
            let original = if allowed && step.action.get("guarded").is_some() {
                projected = super::public_observation(step.observation.clone());
                &projected
            } else if allowed {
                &step.observation
            } else {
                &unavailable
            };
            let text = original.to_string();
            // Never choose a delta base or a recoverable marker from an earlier state.
            let eligible =
                !refresh && allowed && admitted(step) && changed.is_none_or(|i| index >= i);
            let recoverable = eligible && historical_read(self.policy);
            // Applied/NoChange alone does not prove completion of a background job.
            let result = original.pointer("/receipt/decision/result/value");
            let resolved = result
                .filter(|v| {
                    step.action["operation"] == "process.execute"
                        && v["state"] == "ObservedComplete"
                        && v["exitCode"] == 0
                })
                .map(|v| {
                    json!({"operation":"process.execute","processId":v["id"],
                    "state":v["state"],"exitCode":v["exitCode"],"truncated":v["truncated"]})
                });
            observations.push(ContextObservation {
                id: step.turn.to_string(),
                source: sha256_hex(step.action.to_string().as_bytes()),
                recovery: recoverable.then(|| recipe(step, &text)),
                recovery_read: step
                    .context_delivery
                    .as_ref()
                    .is_some_and(|d| d.recovery_action_bytes.is_some_and(|n| n > 0)),
                skill: step.action["operation"] == "artifacts.read"
                    && step
                        .resolved
                        .iter()
                        .any(|r| matches!(r, Resource::Skill(_))),
                is_error: !eligible,
                resolved,
                text,
            });
        }
        let delivery = render_observations_for_task(&self.policy, &self.task, &mut observations);
        let mut prompt = self.prefix.clone();
        for (index, (entry, step)) in observations.into_iter().zip(steps).enumerate() {
            if cancel.is_cancelled() {
                return Err("cancelled");
            }
            // Both the pristine observation and the shared renderer’s marker are encoded
            // JSON values. Insert those bytes once, preserving the original value type.
            let row = format!(
                r#"{{"id":"{}","action":{},"observation":{}}}"#,
                step.turn, step.action, entry.text
            );
            if prompt.len().saturating_add(row.len() + 3) > 512 * 1024 {
                return Err("trial context limit");
            }
            if index > 0 {
                prompt.push(',');
            }
            prompt.push_str(&row);
        }
        prompt.push_str("]}");
        if prompt.len() > 512 * 1024 {
            return Err("trial context limit");
        }
        if cancel.is_cancelled() {
            return Err("cancelled");
        }
        let stats = TrialContextDelivery {
            delivery,
            prompt_bytes: prompt.len(),
            recovery_action_bytes: None,
        };
        Ok((prompt, stats))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(policy: ContextPolicy) -> TrialContext {
        TrialContext::new(tools::scenario("Inspect the task", &[], &[], true), policy)
    }

    fn read(turn: u8) -> TrialStep {
        TrialStep {
            request_id: Id::new(format!("request-{turn}")).unwrap(),
            turn,
            action: json!({"operation":"tasks.get","arguments":{"workId":"task"}}),
            observation: json!({"kind":"Result","result":{"value":{"description":"abc ".repeat(1000)}}}),
            resolved: vec![Resource::Tool("tasks.get".into())],
            inference: None,
            context_delivery: None,
        }
    }

    fn prompt(ctx: &TrialContext, steps: &[TrialStep]) -> (Value, TrialContextDelivery) {
        let (prompt, stats) = ctx
            .prompt(steps, &BTreeSet::new(), &Cancellation::new())
            .unwrap();
        assert_eq!(stats.prompt_bytes, prompt.len());
        (serde_json::from_str(&prompt).unwrap(), stats)
    }

    #[test]
    fn guarded_recovery_uses_durable_turn_after_two_actions() {
        let ctx = context(ContextPolicy {
            retrievable_references: true,
            ..Default::default()
        });
        let mut bundle = read(1);
        bundle.action = json!({"guarded":"two actions"});
        bundle.observation =
            json!({"guardedResults":[{"resolved":["internal"]},{"preplanned":true}]});
        for turn in [2, 3] {
            // Only historical reads get a recovery reference. Keep the latest read intact.
            let history = vec![bundle.clone(), read(turn), read(turn + 1)];
            let (rendered, _) = prompt(&ctx, &history);
            assert!(!rendered.to_string().contains("internal"));
            let action = &rendered["transcript"][1]["observation"]["readExact"];
            assert_eq!(
                ctx.recover(action, &history, &BTreeSet::new())
                    .unwrap()
                    .observation,
                history[1].observation
            );
        }
    }
    #[test]
    fn read_exact_is_bound_to_turn_run_digest_and_current_access() {
        let ctx = context(ContextPolicy {
            retrievable_references: true,
            ..Default::default()
        });
        let mut history = vec![read(1), read(2)];
        let (rendered, stats) = prompt(&ctx, &history);
        assert!(stats.delivery.references > 0);
        let action = &rendered["transcript"][0]["observation"]["readExact"];
        assert_eq!(
            ctx.recover(action, &history, &BTreeSet::new())
                .unwrap()
                .observation,
            history[0].observation
        );
        for key in ["sha256", "requestId", "turn"] {
            let mut forged = action.clone();
            forged["recover"][key] = json!("other");
            assert!(
                ctx.recover(&forged, &history, &BTreeSet::new())
                    .unwrap()
                    .observation["error"]
                    .is_string()
            );
        }
        let revoked = BTreeSet::from([Resource::Tool("tasks.get".into())]);
        assert!(ctx.recover(action, &history, &revoked).unwrap().observation["error"].is_string());
        assert!(
            !ctx.prompt(&history, &revoked, &Cancellation::new())
                .unwrap()
                .0
                .contains("abc ")
        );
        history[1].action = json!({"operation":"tasks.move","arguments":{}});
        history[1].observation = json!({"receipt":{"decision":{"kind":"Applied"}}});
        assert!(
            ctx.recover(action, &history, &BTreeSet::new())
                .unwrap()
                .observation["error"]
                .is_string()
        );
        assert_eq!(
            prompt(&ctx, &history).0["transcript"][0]["observation"],
            history[0].observation
        );
    }

    #[test]
    fn independent_policies_render_actual_sandbox_observations() {
        let mut steps = vec![read(1), read(2)];
        steps[1].observation["queryId"] = json!("second");
        let delta = context(ContextPolicy {
            deltas: true,
            ..Default::default()
        });
        let (rendered, stats) = prompt(&delta, &steps);
        assert_eq!(stats.delivery.deltas, 1);
        assert_eq!(
            rendered["transcript"][0]["observation"],
            steps[0].observation
        );
        assert_eq!(rendered["transcript"][1]["observation"]["baseResult"], "1");
        let compact = context(ContextPolicy {
            compaction_timing: true,
            ..Default::default()
        });
        steps[0].observation["result"]["value"]["description"] = json!("read ".repeat(10000));
        let (rendered, stats) = prompt(&compact, &steps);
        assert_eq!(stats.delivery.compacted_results, 1);
        assert_eq!(
            ctx_read(
                &compact,
                &rendered["transcript"][0]["observation"]["readExact"],
                &steps
            ),
            steps[0].observation
        );

        let summary = context(ContextPolicy {
            resolved_operation_summaries: true,
            ..Default::default()
        });
        steps[0].action = json!({"operation":"process.execute","arguments":{"spec":{"executableRef":"read-file"}}});
        steps[0].observation = json!({"receipt":{"commandId":"cmd","decision":{"kind":"Applied","result":{"value":{
            "id":"process-1","state":"ObservedComplete","exitCode":0,"truncated":false
        }}},"provenance":"r".repeat(1000)}});
        let (rendered, stats) = prompt(&summary, &steps);
        assert_eq!(stats.delivery.operation_summaries, 1);
        assert_eq!(
            rendered["transcript"][0]["observation"]["resolved"]["processId"],
            "process-1"
        );
        steps[0].observation["receipt"]["decision"]["result"]["value"]["state"] = json!("Running");
        assert_eq!(prompt(&summary, &steps).1.delivery.operation_summaries, 0);

        let skill = context(ContextPolicy {
            relevant_skill_sections: true,
            ..Default::default()
        });
        for step in &mut steps {
            step.action =
                json!({"operation":"artifacts.read","arguments":{"query":{"versionId":"v1"}}});
            step.resolved.push(Resource::Skill("skill".into()));
            step.observation = json!({"kind":"Result","queryId":step.request_id,"result":{"value":{"content":format!("Guide\n# Required\n{}\n# Example\n{}","Always verify. ".repeat(120),"example ".repeat(90))}}});
        }
        let (rendered, stats) = prompt(&skill, &steps);
        assert_eq!(stats.delivery.section_selections, 1);
        assert_eq!(
            rendered["transcript"][0]["observation"],
            steps[0].observation
        );
        steps[1].action["arguments"]["query"]["versionId"] = json!("v2");
        assert_eq!(prompt(&skill, &steps).1.delivery.section_selections, 0);
    }

    fn ctx_read(ctx: &TrialContext, action: &Value, steps: &[TrialStep]) -> Value {
        ctx.recover(action, steps, &BTreeSet::new())
            .unwrap()
            .observation
    }

    #[tokio::test]
    async fn cache_only_preserves_the_complete_baseline_prompt_across_turns() {
        use crate::trials::build::{Conversation, public_case};
        let case = public_case().unwrap();
        let make = |policy| {
            Conversation::new(
                worker::PublicScenario::from_case(case.private_snapshot()),
                None,
                policy,
                false,
            )
        };
        let mut baseline = make(Default::default());
        let mut candidate = make(ContextPolicy {
            stable_cache_prefixes: true,
            ..Default::default()
        });
        let mut history = Vec::new();
        for turn in 1..=3 {
            let cancel = Cancellation::new();
            let private = BTreeSet::new();
            let (original, _) = baseline
                .prompt(turn, &history, &private, &cancel)
                .await
                .unwrap();
            let (actual, stats) = candidate
                .prompt(turn, &history, &private, &cancel)
                .await
                .unwrap();
            assert_eq!(original, actual);
            assert!(stats.unwrap().delivery.policy.stable_cache_prefixes);
            let step = read(turn);
            baseline.observe(step.action.clone(), step.observation.clone());
            candidate.observe(step.action.clone(), step.observation.clone());
            history.push(step);
        }
    }

    #[test]
    fn errors_and_descriptions_stay_whole() {
        let ctx = context(ContextPolicy {
            stable_cache_prefixes: true,
            compaction_timing: true,
            deltas: true,
            ..Default::default()
        });
        let mut steps = vec![read(1), read(2), read(3)];
        steps[0].observation = json!({"kind":"Rejected","fault":{"detail":"reason".repeat(10000)}});
        steps[1].action = json!({"describe":"tasks.get"});
        steps[1].observation = json!({"schema":{"description":"mandatory ".repeat(6000)}});
        let (raw, stats) = ctx
            .prompt(&steps, &BTreeSet::new(), &Cancellation::new())
            .unwrap();
        assert!(!stats.delivery.cache_prefix_selected);
        assert!(raw.starts_with(r#"{"scenario":"#));
        let rendered: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            rendered["scenario"]["instructions"],
            tools::scenario("", &[], &[], true)["instructions"]
        );
        assert_eq!(
            rendered["transcript"][0]["observation"],
            steps[0].observation
        );
        assert_eq!(
            rendered["transcript"][1]["observation"],
            steps[1].observation
        );
        steps[0].observation = json!({"error":"x".repeat(512*1024)});
        assert_eq!(
            ctx.prompt(&steps, &BTreeSet::new(), &Cancellation::new())
                .unwrap_err(),
            "trial context limit"
        );
        let cancel = Cancellation::new();
        cancel.cancel();
        assert_eq!(
            ctx.prompt(&[], &BTreeSet::new(), &cancel).unwrap_err(),
            "cancelled"
        );
    }
}
