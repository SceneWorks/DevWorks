use super::*;
use devworks_core::providers::{effort::NativeEffort, local};

#[derive(Clone)]
struct LocalFixture {
    runs: Arc<Mutex<Vec<Observed>>>,
    finish: ScriptFinish,
    qwen38: bool,
    cancel_at_sync: Arc<Mutex<Option<Cancellation>>>,
}

#[derive(Clone, Copy)]
enum ScriptFinish {
    Tool,
    Answer,
    Cancel,
    CancelAtSynchronization,
    Fail,
    ParallelCalls,
}

#[derive(Debug, PartialEq)]
struct Observed {
    effort: Option<NativeEffort>,
    images: usize,
    tool_result: bool,
    reasoning_replayed: bool,
    schema: bool,
}
impl LocalFixture {
    fn new(finish: ScriptFinish, qwen38: bool) -> Self {
        Self {
            runs: Arc::new(Mutex::new(Vec::new())),
            finish,
            qwen38,
            cancel_at_sync: Arc::new(Mutex::new(None)),
        }
    }
}
impl local::Runtime for LocalFixture {
    fn profile(&self, model: &Id) -> Result<local::Profile, StorageError> {
        Ok(local::Profile {
            snapshot: model.as_str().into(),
            context_tokens: 10000,
            efforts: vec![
                "Low".into(),
                if self.qwen38 {
                    "Medium".into()
                } else {
                    "High".into()
                },
                "XHigh".into(),
            ],
            images: true,
            tools: true,
            thinking: true,
            structured_output: true,
        })
    }

    fn load(
        &self,
        snapshot: &str,
        _: &Cancellation,
    ) -> Result<Box<dyn local::Loaded>, local::Fault> {
        assert_eq!(snapshot, "a".repeat(64));
        Ok(Box::new(self.clone()))
    }
}
impl local::Loaded for LocalFixture {
    fn generate(
        &self,
        request: &local::Request,
        cancellation: &Cancellation,
        event: &mut dyn FnMut(local::Delta),
    ) -> Result<local::Output, local::Fault> {
        let tool_result = request.messages.iter().any(|message| {
            matches!(message.role, local::Role::Tool) && !message.content.is_empty()
        });
        self.runs.lock().unwrap().push(Observed {
            effort: request.effort,
            images: request.messages.iter().flat_map(|message| &message.content)
                .filter(|content| matches!(content, local::Content::Image { bytes, .. } if bytes == b"fixture image"))
                .count(),
            tool_result,
            schema: request.schema.is_some(),
            reasoning_replayed: request.messages.iter().any(|message| message.thinking.as_deref() == Some("separate")),
        });
        let usage = local::Usage {
            prompt_tokens: Some(19),
            generated_tokens: Some(4),
            prefix_hit_tokens: Some(if tool_result { 5 } else { 0 }),
        };
        event(local::Delta::Reasoning("separate".into()));
        event(local::Delta::Text("visible".into()));
        let calls = || local::ToolCall {
            name: "get_session".into(),
            arguments: serde_json::from_value(json!({"sessionId":"session"})).unwrap(),
        };
        match self.finish {
            ScriptFinish::Cancel => {
                cancellation.cancel();
                event(local::Delta::Text("late".into()));
                Ok(local::Output {
                    finish: local::Finish::Cancelled,
                    tools: vec![calls()],
                    reasoning: None,
                    usage,
                })
            }
            ScriptFinish::Fail => {
                event(local::Delta::Usage(local::Usage {
                    generated_tokens: Some(4),
                    ..Default::default()
                }));
                Err(local::Fault {
                    code: "LocalSnapshotUnreadable",
                    detail: "Fixture read failure.".into(),
                })
            }
            ScriptFinish::ParallelCalls => Ok(local::Output {
                finish: local::Finish::Stop,
                tools: vec![calls(), calls()],
                reasoning: None,
                usage,
            }),
            ScriptFinish::CancelAtSynchronization => {
                *self.cancel_at_sync.lock().unwrap() = Some(cancellation.clone());
                Ok(local::Output {
                    finish: local::Finish::Stop,
                    tools: vec![calls()],
                    reasoning: None,
                    usage,
                })
            }
            ScriptFinish::Answer | ScriptFinish::Tool => Ok(local::Output {
                finish: local::Finish::Stop,
                tools: if tool_result || matches!(self.finish, ScriptFinish::Answer) {
                    Vec::new()
                } else {
                    vec![calls()]
                },
                reasoning: Some("separate".into()),
                usage,
            }),
        }
    }

    fn synchronize(&self) -> Result<(), local::Fault> {
        if let Some(cancellation) = self.cancel_at_sync.lock().unwrap().take() {
            cancellation.cancel();
        }
        Ok(())
    }
}

fn composition(f: &Fx) -> (devworks_engine::Composition, LocalFixture) {
    let local = LocalFixture::new(ScriptFinish::Tool, false);
    (tool_runtime_composition(f), local)
}

fn tool(f: &Fx) -> ToolSchema {
    f.driver
        .schemas()
        .builtin(
            "sessions.get",
            devworks_core::registry::Mode::Query,
            devworks_core::registry::SchemaRevision(1),
            "get_session",
        )
        .unwrap()
}

fn invocation(
    f: &Fx,
    request: InferenceRequest,
) -> devworks_engine::providers::driver::NativeInvocation {
    f.native_invocation(
        request,
        PricingContext {
            input_semantics: InputSemantics::Unknown,
            cache_read_possible: false,
            cache_write_possible: false,
            cache_write_ttl_ms: None,
        },
        vec!["Text".into()],
        None,
        None,
        false,
    )
}

fn observed(
    result: &devworks_engine::providers::driver::ProviderInvocation,
    f: &Fx,
) -> devworks_core::services::usage::meter::Quantities {
    let DriveOutcome::Settled(balance) = &result.accounting else {
        panic!("{:?}", result.accounting)
    };
    assert!(balance.local_quiescent);
    assert_eq!(
        balance.classification,
        devworks_core::ports::usage::CostClassification::LocalFree
    );
    assert_eq!(balance.priced_micro_usd, Some(0));
    assert_eq!(
        read(f.store.as_ref(), |s| s.usage().usage_observations(
            &balance.attempt_id,
            None,
            8
        ))
        .len(),
        1
    );
    devworks_core::services::usage::accounting::summary(balance)
        .unwrap()
        .meter
        .quantities
}

#[test]
fn embedded_generation_uses_the_owned_broker_and_replays_its_result() {
    runtime().block_on(async {
        let f = Fx::new("EmbeddedLocal", Script::sse(""), false);
        let (mut app, local) = composition(&f);
        app.config.providers = Some(
            ProviderComposition::new(f.http.clone()).with_local_runtime(Arc::new(local.clone())),
        );
        let app = devworks_engine::boot(app).await.unwrap();
        let request = f.generation(vec![tool(&f)]);
        let progress = app
            .produce_and_dispatch_native_turn(invocation(&f, request.clone()), None)
            .await
            .unwrap();
        assert_eq!(
            progress.provider.result.outcome,
            Some(AttemptEnd::ToolCallsReady)
        );
        assert_eq!(progress.tool_dispatches.len(), 1);
        assert!(progress.tool_dispatches[0].outcome.is_ok());
        assert_eq!(observed(&progress.provider, &f).cached_read_tokens, Some(0));
        let attempt = progress.provider.result.attempt_id.as_ref().unwrap();
        assert_eq!(
            progress.tool_dispatches[0].call.native_call_id,
            format!("{}-1", attempt.0.as_str())
        );
        let continuation = progress.continuation.unwrap();
        let replay = app
            .produce_and_dispatch_native_turn(invocation(&f, request.clone()), None)
            .await
            .unwrap();
        assert!(matches!(
            replay.provider.accounting,
            DriveOutcome::AlreadyDispatched
        ));
        assert!(replay.tool_dispatches.is_empty());

        let mut next = request;
        next.request_id = id("local-next-request");
        if let InferenceInput::Generation { context, .. } = &mut next.input {
            *context = continuation;
        }
        let mut planned = invocation(&f, next);
        planned.attempt.admission_key = id("local-next-admission");
        let result = app
            .produce_and_dispatch_native_turn(planned, None)
            .await
            .unwrap();
        assert_eq!(result.provider.result.outcome, Some(AttemptEnd::Completed));
        let meter = observed(&result.provider, &f);
        assert_eq!(meter.input_tokens, Some(19));
        assert_eq!(meter.output_tokens, Some(4));
        assert_eq!(meter.cached_read_tokens, Some(5));
        assert_eq!(meter.cache_write_tokens, None);
        assert_eq!(meter.reasoning_tokens, None);
        assert_eq!(
            local.runs.lock().unwrap().as_slice(),
            &[
                Observed {
                    effort: None,
                    images: 0,
                    tool_result: false,
                    reasoning_replayed: false,
                    schema: false
                },
                Observed {
                    effort: None,
                    images: 0,
                    tool_result: true,
                    reasoning_replayed: true,
                    schema: false
                },
            ]
        );
        assert!(f.http.lock().unwrap().requests.lock().unwrap().is_empty());
        app.shutdown().await;
    });
}

#[test]
fn embedded_generation_fences_tools_and_keeps_only_observed_usage_on_failure_or_cancel() {
    runtime().block_on(async {
        for (finish, expected, prefix) in [
            (ScriptFinish::Cancel, AttemptEnd::Cancelled, Some(0)),
            (
                ScriptFinish::CancelAtSynchronization,
                AttemptEnd::Cancelled,
                Some(0),
            ),
            (ScriptFinish::Fail, AttemptEnd::Failed, None),
            (ScriptFinish::ParallelCalls, AttemptEnd::Failed, Some(0)),
        ] {
            let mut f = Fx::new("EmbeddedLocal", Script::sse(""), false);
            let local = LocalFixture::new(finish, false);
            f.driver = NativeProviders::new(
                f.store.clone(),
                f.artifacts.clone(),
                f.connections.clone(),
                f.usage.clone(),
                f.driver.schemas().clone(),
                ProviderComposition::new(f.http.clone()).with_local_runtime(Arc::new(local)),
            );
            let result = f.produce(f.generation(vec![tool(&f)])).await.unwrap();
            assert_eq!(result.result.outcome, Some(expected));
            let meter = observed(&result, &f);
            assert_eq!(meter.output_tokens, Some(4));
            assert_eq!(meter.cached_read_tokens, prefix);
            assert!(
                !f.transcript()
                    .iter()
                    .any(|row| row.kind == "ToolCallRecorded")
            );
            assert!(
                !f.transcript()
                    .iter()
                    .any(|row| row.body.to_string().contains("late"))
            );
            assert!(f.http.lock().unwrap().requests.lock().unwrap().is_empty());
        }
    });
}

#[test]
fn embedded_generation_qualifies_effort_thinking_schema_and_authorized_image_material() {
    runtime().block_on(async {
        for (qwen38, requested, disable, expected) in [
            (false, "Medium", false, None),
            (true, "High", false, None),
            (false, "High", false, Some(NativeEffort::High)),
            (true, "Medium", false, Some(NativeEffort::Medium)),
            (false, "XHigh", true, Some(NativeEffort::None)),
        ] {
            let mut f = Fx::new("EmbeddedLocal", Script::sse(""), false);
            if qwen38 {
                let model = f.model.clone();
                write(f.store.as_ref(), move |tx| {
                    let mut current = tx.router().route_model(&model)?.unwrap();
                    current.efforts[1] = "Medium".into();
                    tx.router()
                        .put_route_model(&current, Some(current.revision))?;
                    Ok(())
                })
                .unwrap();
            }
            let local = Arc::new(LocalFixture::new(ScriptFinish::Answer, qwen38));
            f.driver = NativeProviders::new(
                f.store.clone(),
                f.artifacts.clone(),
                f.connections.clone(),
                f.usage.clone(),
                f.driver.schemas().clone(),
                ProviderComposition::new(f.http.clone()).with_local_runtime(local.clone()),
            );
            let mut request = f.generation(vec![]);
            request.options.effort = Some(EffortOption {
                value: id(requested),
                required: true,
            });
            request.options.output_schema =
                Some(devworks_core::providers::systemone::result_reference());
            let InferenceInput::Generation {
                context,
                requires_images,
                ..
            } = &mut request.input
            else {
                unreachable!()
            };
            let (bytes, _) = f
                .artifacts
                .read_exact(f.store.as_ref(), &f.context, context, 1024 * 1024)
                .unwrap();
            let mut material: ProviderContext = serde_json::from_slice(&bytes).unwrap();
            if disable {
                material.parameters.thinking =
                    Some(devworks_core::providers::context::Thinking::Disabled);
            }
            let staged = f
                .artifacts
                .stage_host_bytes(f.store.as_ref(), b"fixture image", json!({"fixture":true}))
                .unwrap()
                .unwrap();
            let file = staged.clone();
            let service = f.artifacts.clone();
            let image = write(f.store.as_ref(), move |tx| {
                service.commit_host_bytes(
                    tx,
                    &file,
                    "Fixture image",
                    "image/png",
                    json!({"fixture":true}),
                )
            })
            .unwrap();
            f.artifacts
                .settle_host_bytes(f.store.as_ref(), &staged, true);
            material.messages[0].content.push(ContentBlock::Image {
                artifact: version_ref(&image),
                detail: None,
                cache: None,
            });
            *context = f.bytes(&serde_json::to_vec(&material).unwrap());
            *requires_images = true;
            let result = f.produce(request).await;
            if let Some(effort) = expected {
                let result = result.unwrap();
                assert_eq!(result.result.outcome, Some(AttemptEnd::Completed));
                if disable {
                    assert!(!f.transcript().iter().any(|row| row.kind == "NativeItem"));
                }
                assert_eq!(
                    local.runs.lock().unwrap().as_slice(),
                    &[Observed {
                        effort: Some(effort),
                        images: 1,
                        tool_result: false,
                        reasoning_replayed: false,
                        schema: true,
                    }]
                );
            } else {
                assert!(matches!(result, Err(error) if error.to_string().contains("effort")));
                assert!(local.runs.lock().unwrap().is_empty());
            }
            assert!(f.http.lock().unwrap().requests.lock().unwrap().is_empty());
        }
    });
}
