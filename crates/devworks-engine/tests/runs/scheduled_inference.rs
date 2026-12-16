//! Scheduled inference jobs through the native pipeline (DW-172): a job run is an agent turn of
//! the job's own principal, routed through the router to a scripted provider transport, its tool
//! calls submitted through the gateway under that principal, its transcript, usage and outcome
//! recorded. No model inference: every provider response is scripted.
use super::*;
#[path = "suite_runs.rs"]
pub(crate) mod suite_runs;
use devworks_core::protocol::provider::TranscriptBody;
use std::sync::atomic::AtomicBool;

struct JobEntropy;
impl devworks_core::ports::http::Entropy for JobEntropy {
    fn fill(&self, bytes: &mut [u8]) {
        bytes.fill(13);
    }
}

/// The real host authority over the one store: tool calls are admitted as the desktop admits
/// them.
struct JobAuthority {
    store: Arc<dyn ApplicationStore>,
    clock: Arc<dyn devworks_core::ports::Clock>,
}
impl devworks_core::ports::AuthorityPort for JobAuthority {
    fn authorize(
        &self,
        ctx: &InvocationContext,
        request: &devworks_core::ports::AuthorityRequest<'_>,
    ) -> Result<devworks_core::ports::Authorization, devworks_core::ports::AuthorityDenial> {
        HostAuthority {
            store: &*self.store,
            clock: &*self.clock,
            protected_branches: &[],
        }
        .authorize(ctx, request)
    }
}

/// How the scripted transport answers its `n`th request.
enum Answer {
    Text(&'static str),
    Paid(&'static str),
    PaidWithheldEnd(&'static str, Arc<AtomicBool>),
    Refuse,
    PaidAfter(&'static str, Arc<AtomicBool>),
    Tool {
        name: &'static str,
        arguments: &'static str,
    },
    /// Holds the stream open until the request's cancellation (or 20 s).
    Block,
    /// Waits to connect until the request's cancellation (or 20 s): the request is never sent.
    BlockUnsent,
}

struct JobWire {
    requests: Mutex<Vec<Value>>,
    script: Vec<Answer>,
}
impl JobWire {
    fn new(script: Vec<Answer>) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            script,
        })
    }
    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

struct BlockedStream {
    head: ResponseHead,
}

struct WithheldEnd {
    stream: AgentStream,
    release: Option<Arc<AtomicBool>>,
}

impl HttpStream for WithheldEnd {
    fn closer(&self) -> Arc<dyn StreamCloser> {
        self.stream.closer()
    }

    fn head(&self) -> &ResponseHead {
        self.stream.head()
    }

    fn read(&mut self, buffer: &mut [u8], cancel: &Cancellation) -> Result<usize, TransportError> {
        if self.stream.body.is_none()
            && let Some(release) = self.release.take()
        {
            wait_for_release(&release, cancel)?;
            self.stream.body = Some(b"data: [DONE]\n\n".to_vec());
        }
        self.stream.read(buffer, cancel)
    }

    fn close(&mut self) -> Result<(), TransportError> {
        self.stream.close()
    }
}

fn cancelled(phase: devworks_core::ports::provider_http::SendPhase) -> TransportError {
    TransportError {
        phase,
        kind: devworks_core::ports::provider_http::TransportFailure::Cancelled,
    }
}

fn wait_for_release(ready: &AtomicBool, cancel: &Cancellation) -> Result<(), TransportError> {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !ready.load(Ordering::SeqCst) {
        if cancel.is_cancelled() || std::time::Instant::now() >= deadline {
            return Err(cancelled(
                devworks_core::ports::provider_http::SendPhase::AfterSend,
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

fn wait_cancelled(cancel: &Cancellation) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !cancel.is_cancelled() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
}
impl HttpStream for BlockedStream {
    fn closer(&self) -> Arc<dyn StreamCloser> {
        Arc::new(AgentClose)
    }
    fn head(&self) -> &ResponseHead {
        &self.head
    }
    fn read(&mut self, _: &mut [u8], cancel: &Cancellation) -> Result<usize, TransportError> {
        wait_cancelled(cancel);
        Err(cancelled(
            devworks_core::ports::provider_http::SendPhase::AfterSend,
        ))
    }
    fn close(&mut self) -> Result<(), TransportError> {
        Ok(())
    }
}

impl StreamingHttp for JobWire {
    fn open(
        &self,
        request: &HttpRequest,
        _: &StreamLimits,
        cancel: &Cancellation,
    ) -> Result<Box<dyn HttpStream>, TransportError> {
        let payload: Value = serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
        let index = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(payload);
            requests.len() - 1
        };
        let head = ResponseHead {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
        };
        let (delta, finish) = match self.script.get(index).unwrap_or(&Answer::Text("extra")) {
            Answer::Text(text) | Answer::Paid(text) | Answer::PaidWithheldEnd(text, _) => {
                (json!({"content": text}), "stop")
            }
            Answer::PaidAfter(text, ready) => {
                wait_for_release(ready, cancel)?;
                (json!({"content": text}), "stop")
            }
            Answer::Tool { name, arguments } => (
                json!({"tool_calls":[{"index":0,"id":"job-call-1","type":"function",
                    "function":{"name":name,"arguments":arguments}}]}),
                "tool_calls",
            ),
            Answer::Refuse => {
                return Ok(Box::new(AgentStream {
                    head: ResponseHead {
                        status: 400,
                        headers: vec![("content-type".into(), "application/json".into())],
                    },
                    body: Some(br#"{"error":{"message":"fixture refused the request"}}"#.to_vec()),
                }));
            }
            Answer::Block => return Ok(Box::new(BlockedStream { head })),
            Answer::BlockUnsent => {
                wait_cancelled(cancel);
                return Err(cancelled(
                    devworks_core::ports::provider_http::SendPhase::NotSent,
                ));
            }
        };
        let mut frame = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
        if matches!(
            self.script.get(index),
            Some(Answer::Paid(_) | Answer::PaidAfter(..) | Answer::PaidWithheldEnd(..))
        ) {
            frame["usage"] =
                json!({"prompt_tokens":100,"completion_tokens":128,"total_tokens":228});
        }
        if let Some(Answer::PaidWithheldEnd(_, release)) = self.script.get(index) {
            return Ok(Box::new(WithheldEnd {
                stream: AgentStream {
                    head,
                    body: Some(format!("data: {frame}\n\n").into_bytes()),
                },
                release: Some(release.clone()),
            }));
        }
        Ok(Box::new(AgentStream {
            head,
            body: Some(format!("data: {frame}\n\ndata: [DONE]\n\n").into_bytes()),
        }))
    }
}

/// A runtime over the real host authority with provider connections, the router and `wire` as
/// the provider transport (a test seeds a local route, or none).
fn job_ports(f: &Fx, wire: Arc<dyn StreamingHttp>) -> Composition {
    let mut ports = composition_with(
        f,
        None,
        Arc::new(FakePower::default()),
        Arc::new(JobAuthority {
            store: f.store.clone(),
            clock: f.h.clock(),
        }),
        Arc::new(FakeHost::default()),
    );
    ports.application = devworks_engine::ApplicationComposition {
        connections: Some(devworks_engine::ConnectionPorts {
            http: Arc::new(devworks_core::ports::http::NoNetwork),
            secrets: Arc::new(devworks_core::ports::secrets::SessionSecrets::new()),
            entropy: Arc::new(JobEntropy),
            endpoints: None,
        }),
        router: Some(Default::default()),
        ..Default::default()
    };
    ports.config.providers =
        Some(devworks_engine::providers::driver::ProviderComposition::new(wire));
    ports
}

const PROMPT: &str = "File an issue for the failing nightly check, then report done.";

/// Saves `PROMPT` as a live project artifact owned by the user and returns its reference; gives
/// the project a Ready status.
fn seed_job_prompt(f: &Fx) -> Value {
    f.tx(|_, tx| {
        tx.work()
            .insert_status(&devworks_core::ports::storage::StoredStatus {
                id: id("job-ready"),
                project_id: ProjectId(id("project-a")),
                name: "Ready".into(),
                semantic: "Ready".into(),
                sort_order: 1,
                revision: 1,
            })
    });
    seed_prompt_in(f, "job-prompt", Some("project-a"))
}

/// Saves `PROMPT` as the user's live artifact `artifact` in `project` (`None`: the workspace),
/// its blob written where the artifact store keeps it, and returns its reference.
fn seed_prompt_in(f: &Fx, artifact: &'static str, project: Option<&'static str>) -> Value {
    seed_text_in(f, artifact, project, PROMPT, false)
}

pub(super) fn seed_text_in(
    f: &Fx,
    artifact: &str,
    project: Option<&'static str>,
    text: &str,
    instruction: bool,
) -> Value {
    let digest = devworks_core::fingerprint::sha256_hex(text.as_bytes());
    let size = text.len();
    let relative = format!("artifacts/sha256/{}/{digest}.fixture", &digest[..2]);
    let path = f.h.root.join(&relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, text).unwrap();
    let blob = digest.clone();
    let version = format!("{artifact}-v1");
    let version_id = version.clone();
    let artifact_id = id(artifact);
    f.tx(move |_, tx| {
        let scope = project.map_or(ArtifactScope::Workspace, |p| {
            ArtifactScope::Project(ProjectId(id(p)))
        });
        tx.artifacts()
            .put_blob(&blob, size as i64, "fixture", &relative)?;
        tx.artifacts().insert_artifact(&StoredArtifact {
            id: artifact_id.clone(),
            origin_project_id: scope.project().cloned(),
            origin_work_id: None,
            title: "Job prompt".into(),
            revision: 1,
            scope,
            owner: Some(ActorId(id(if instruction { "host" } else { "user-a" }))),
            retention: ArtifactRetention::Explicit,
            scope_revision: 1,
            reference_revision: 1,
            current_version_id: None,
            state: ArtifactState::Live,
            created_at_ms: T0,
            provenance: if instruction {
                json!({"derived":{"kind":"Instruction"},"principalKind":"Host","producedBy":"host"})
            } else {
                json!({})
            },
        })?;
        tx.artifacts().insert_version(&StoredVersion {
            id: id(&version_id),
            artifact_id,
            version_no: 1,
            blob_digest: blob,
            byte_count: size as i64,
            blob_generation: "fixture".into(),
            media_type: "text/markdown".into(),
            created_at_ms: T0,
            deleted_at_ms: None,
            source: json!({}),
        })
    });
    json!({"artifactId":artifact,"versionId":version,"sha256":digest,
        "byteLength":size.to_string(),"mediaType":"text/markdown"})
}

pub(super) fn job_command(
    f: &Fx,
    app: &devworks_engine::Runtime,
    op: &str,
    key: &str,
    revision: u32,
    mut body: Value,
) -> Value {
    body["kind"] = json!(op);
    let frame = json!({"mode":"Command","protocol":PROTOCOL,"requestKey":key,
        "schemaRevision":revision,"body":body});
    applied(
        &app.command(&f.user, op, frame.to_string().as_bytes())
            .unwrap(),
    )
}

/// Creates a manual project job over the saved prompt and runs it now; returns the run.
fn run_job(f: &Fx, app: &devworks_engine::Runtime, prompt: Value, route: Value) -> Id {
    run_job_in(
        f,
        app,
        prompt,
        route,
        json!({"kind":"Project","projectId":"project-a"}),
    )
}

/// [`run_job`] for a job of `scope`.
fn run_job_in(
    f: &Fx,
    app: &devworks_engine::Runtime,
    prompt: Value,
    route: Value,
    scope: Value,
) -> Id {
    let definition = json!({"kind":"Inference","prompt":prompt,"route":route,"effort":"Default"});
    run_definition(f, app, definition, scope)
}

/// Creates a manual job of `definition` in `scope` and runs it now; returns the run.
fn run_definition(f: &Fx, app: &devworks_engine::Runtime, definition: Value, scope: Value) -> Id {
    let job = job_command(
        f,
        app,
        "jobs.create",
        "job-create",
        3,
        json!({"scope":scope,"title":"Job scan",
            "schedule":{"kind":"Manual"},"definition":definition,"enabled":true}),
    );
    let run = job_command(
        f,
        app,
        "jobs.run_now",
        "job-run-now",
        2,
        json!({"jobId":job["id"],"expectedRevision":"1"}),
    );
    id(run["id"].as_str().unwrap())
}

fn job_run(f: &Fx, run: &Id) -> StoredJobRun {
    let run = run.clone();
    read(&*f.store, move |r| r.jobs().job_run(&run)).unwrap()
}

/// Ticks the scheduler until `run` satisfies `done` (a command already woke its loop).
async fn wait_run(
    f: &Fx,
    app: &devworks_engine::Runtime,
    run: &Id,
    done: impl Fn(&StoredJobRun) -> bool,
) -> StoredJobRun {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let current = job_run(f, run);
        if done(&current) {
            return current;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the scheduled run stalled: {current:?}"
        );
        let _ = app.scheduler().tick().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn terminal(run: &StoredJobRun) -> bool {
    !matches!(run.status.as_str(), "Queued" | "Running" | "Holding")
}

#[test]
fn a_scheduled_inference_run_completes_as_its_agent_with_a_tool_call_through_the_gateway() {
    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    let prompt = seed_job_prompt(&f);
    let wire = JobWire::new(vec![
        Answer::Tool {
            name: "issues_create_command",
            arguments: r#"{"projectId":"project-a","title":"Nightly check fails","description":"Found by the scheduled scan.","repositoryIds":[],"statusId":"job-ready","priority":1}"#,
        },
        Answer::Text("Scheduled work done"),
    ]);
    runtime().block_on(async {
        let app = boot(job_ports(&f, wire.clone())).await.unwrap();
        let run = run_job(
            &f,
            &app,
            prompt,
            json!({"kind":"Model","modelId":"watch-model"}),
        );
        let finished = within(
            "a scheduled inference run",
            wait_run(&f, &app, &run, terminal),
        )
        .await;
        let requests = wire.requests();
        assert_eq!(finished.status, "Succeeded", "{finished:?}; {requests:?}");
        let agent = finished.agent_actor.clone().expect("the run's agent");
        let session = finished
            .session_id
            .clone()
            .expect("the run's linked session");
        // The saved prompt is the first user content the provider saw.
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert!(requests[0].to_string().contains(PROMPT), "{}", requests[0]);
        // Once: the prompt notice is not replayed into the context it opened.
        assert_eq!(
            requests[0].to_string().matches(PROMPT).count(),
            1,
            "{}",
            requests[0]
        );
        let offered: Vec<String> = requests[0]["tools"]
            .as_array()
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|t| t["function"]["name"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        // JOB-07: the coordinator's configured tools, including next work and starting runs.
        for tool in [
            "issues_create_command",
            "next_work_claim_project_queue_command",
            "runs_start_command",
        ] {
            assert!(
                offered.iter().any(|name| name == tool),
                "{tool}: {offered:?}"
            );
        }
        // The transcript: the prompt notice, the tool turn, its result and the final answer.
        let (stored, entries) = {
            let session = session.clone();
            read(&*f.store, move |r| {
                Ok((
                    r.sessions().session(&session)?.unwrap(),
                    r.sessions().entries(&session, 0, 50)?,
                ))
            })
        };
        assert_eq!(stored.agent_id, agent);
        assert_eq!(stored.project_id, Some(ProjectId(id("project-a"))));
        assert!(stored.root_id.is_none());
        let kinds: Vec<&str> = entries.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(kinds.first(), Some(&"HostNotice"), "{kinds:?}");
        assert!(kinds.contains(&"ToolCallRecorded"), "{kinds:?}");
        assert!(kinds.contains(&"ToolResponseRecorded"), "{kinds:?}");
        assert!(
            entries
                .iter()
                .any(|e| e.kind == "AssistantAttempt"
                    && e.body["visibleText"] == "Scheduled work done"),
            "{entries:?}"
        );
        // Usage: every inference attempt is the agent's, in the run's session, for the run.
        let mut attempts: Vec<Id> = entries
            .iter()
            .filter_map(|e| {
                match serde_json::from_value::<TranscriptBody>(e.body.clone()).ok()? {
                    TranscriptBody::AssistantAttempt { attempt_id, .. } => Some(attempt_id.0),
                    TranscriptBody::ToolCallRecorded { tool_call } => {
                        Some(tool_call.call.attempt_id.0)
                    }
                    _ => None,
                }
            })
            .collect();
        attempts.dedup();
        assert_eq!(attempts.len(), 2, "{entries:?}");
        for attempt in attempts {
            let usage = read(&*f.store, move |r| r.usage().inference_attempt(&attempt))
                .expect("a recorded inference attempt");
            assert_eq!(usage.actor_id, agent);
            assert_eq!(usage.session_id.as_ref(), Some(&session));
            assert_eq!(usage.job_run_id.as_ref(), Some(&run));
            assert_eq!(usage.project_id, Some(ProjectId(id("project-a"))));
        }
        // The tool call was admitted through the gateway as the agent and its result recorded.
        let response = entries
            .iter()
            .find(|e| e.kind == "ToolResponseRecorded")
            .unwrap();
        assert_eq!(response.actor, agent, "{response:?}");
        assert_eq!(
            response.body["outcome"]["kind"], "Completed",
            "{response:?}"
        );
        let history = read(&*f.store, |r| {
            Ok(r.history().page(&EventFilter::All, 0, 500)?.events)
        });
        // The gateway decided the command as the agent, and its effect is the agent's.
        assert!(
            history.iter().any(|e| e.actor == agent
                && e.kind == "CommandDecided"
                && e.payload["operation"] == "issues.create"
                && e.payload["decision"] == "Applied"),
            "the agent's command decision is in history: {history:?}"
        );
        let created = history
            .iter()
            .find(|e| e.actor == agent && e.kind == "WorkCreated")
            .unwrap_or_else(|| panic!("the agent's issue is in history: {history:?}"));
        assert_eq!(created.payload["title"], "Nightly check fails");
        assert_eq!(created.payload["principalKind"], "Agent");
        assert_eq!(created.project_id, Some(ProjectId(id("project-a"))));
        let work = id(created.payload["workId"].as_str().unwrap());
        assert!(read(&*f.store, move |r| r.work().work(&work)).is_some());
        app.shutdown().await;
    });
}

#[test]
fn cancelling_a_scheduled_inference_run_stops_its_agent_turn() {
    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    let prompt = seed_job_prompt(&f);
    let wire = JobWire::new(vec![Answer::Block]);
    runtime().block_on(async {
        let app = boot(job_ports(&f, wire.clone())).await.unwrap();
        let run = run_job(
            &f,
            &app,
            prompt,
            json!({"kind":"Model","modelId":"watch-model"}),
        );
        within("the provider request is sent", async {
            while wire.requests().is_empty() {
                let _ = app.scheduler().tick().await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        let current = job_run(&f, &run);
        let frame = json!({"mode":"Command","protocol":PROTOCOL,"requestKey":"job-cancel",
            "schemaRevision":2,"body":{"kind":"jobs.cancel","jobId":current.job_id,"runId":run,
            "expectedRevision":current.revision.to_string()}});
        // A dispatched run's cancellation is accepted; the scheduler stops its agent.
        assert!(matches!(
            decision(
                &app.command(&f.user, "jobs.cancel", frame.to_string().as_bytes())
                    .unwrap()
            ),
            DomainDecision::Accepted { .. }
        ));
        let finished = within(
            "a cancelled scheduled run",
            wait_run(&f, &app, &run, terminal),
        )
        .await;
        assert_eq!(finished.status, "Cancelled", "{finished:?}");
        assert_eq!(wire.requests().len(), 1);
        // The agent's turn stopped: its one provider attempt settled, nothing was left open.
        let session = finished.session_id.clone().expect("the run's session");
        let settled = read(&*f.store, move |r| {
            Ok(r.history()
                .page(&EventFilter::All, 0, 500)?
                .events
                .into_iter()
                .filter(|e| e.kind == "ProviderResultRecorded")
                .map(|e| e.payload["outcome"].clone())
                .collect::<Vec<_>>())
        });
        assert_eq!(settled.len(), 1, "{session:?}: {settled:?}");
        let report = app.shutdown().await;
        assert!(report.unclosed_inference_attempts.is_empty(), "{report:?}");
    });
}

#[test]
fn a_scheduled_inference_run_without_a_route_fails_with_the_routers_reason() {
    let _native_case = native_runtime_case();
    let f = Fx::new();
    let prompt = seed_job_prompt(&f);
    let wire = JobWire::new(vec![Answer::Text("never")]);
    // No connection or model is configured: the saved tier has nothing to route to.
    runtime().block_on(async {
        let app = boot(job_ports(&f, wire.clone())).await.unwrap();
        let run = run_job(&f, &app, prompt, json!({"kind":"Tier","tier":"High"}));
        let finished = within(
            "an unroutable scheduled run",
            wait_run(&f, &app, &run, terminal),
        )
        .await;
        assert_eq!(finished.status, "Failed", "{finished:?}");
        let reason = finished.reason.clone().unwrap();
        assert!(reason.contains("agent route"), "{reason}");
        assert!(reason.contains("Nothing was sent to a model"), "{reason}");
        assert!(
            !reason.contains(devworks_core::services::jobs::runner::NO_PIPELINE),
            "{reason}"
        );
        assert!(wire.requests().is_empty());
        app.shutdown().await;
    });
}

#[test]
fn a_scheduled_inference_run_interrupted_by_shutdown_resumes_its_session_after_restart() {
    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    let prompt = seed_job_prompt(&f);
    let rt = runtime();
    let first = JobWire::new(vec![Answer::BlockUnsent]);
    let (run, session) = rt.block_on(async {
        let app = boot(job_ports(&f, first.clone())).await.unwrap();
        let run = run_job(
            &f,
            &app,
            prompt,
            json!({"kind":"Model","modelId":"watch-model"}),
        );
        within("the first provider request is opening", async {
            while first.requests().is_empty() {
                let _ = app.scheduler().tick().await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        // Shutdown pauses the agent's turn; the run is recorded interrupted, not ended.
        app.shutdown().await;
        let paused = job_run(&f, &run);
        assert!(!terminal(&paused), "{paused:?}");
        (run, paused.session_id.expect("the run's session"))
    });
    drop(rt);
    let f = reopen(f);
    let second = JobWire::new(vec![Answer::Text("Resumed and done")]);
    runtime().block_on(async {
        let app = boot(job_ports(&f, second.clone())).await.unwrap();
        let finished = within(
            "the resumed scheduled run",
            wait_run(&f, &app, &run, terminal),
        )
        .await;
        assert_eq!(finished.status, "Succeeded", "{finished:?}");
        assert_eq!(finished.resumptions, 1, "{finished:?}");
        assert_eq!(finished.session_id.as_ref(), Some(&session));
        let entries = {
            let session = session.clone();
            read(&*f.store, move |r| r.sessions().entries(&session, 0, 50))
        };
        // The one prompt notice, the interruption reconciled, then the resumed answer.
        assert_eq!(
            entries.iter().filter(|e| e.kind == "HostNotice").count(),
            1,
            "{entries:?}"
        );
        assert!(
            entries.iter().any(
                |e| e.kind == "AssistantAttempt" && e.body["visibleText"] == "Resumed and done"
            ),
            "{entries:?}"
        );
        assert_eq!(second.requests().len(), 1);
        assert!(second.requests()[0].to_string().contains(PROMPT));
        app.shutdown().await;
    });
}

/// A query whose handler refuses every request with a wait that clears later until it is opened;
/// then it refuses for good, so the call is answered and the turn goes on. A query has no
/// receipt, so each re-drive of the held call reaches the handler.
struct Capacity {
    open: Arc<AtomicBool>,
    calls: Arc<AtomicUsize>,
}
impl devworks_core::ports::QueryHandler for Capacity {
    fn query(
        &self,
        _: &InvocationContext,
        _: &devworks_core::gateway::AdmittedQuery,
        _: &dyn devworks_core::ports::storage::ReadSnapshot,
    ) -> Result<devworks_core::ports::QueryAnswer, devworks_core::protocol::DomainFault> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let (code, retry) = if self.open.load(Ordering::SeqCst) {
            (
                DomainErrorCode::NotFound,
                devworks_core::protocol::RetryAdvice::Never,
            )
        } else {
            (
                DomainErrorCode::CapacityWait,
                devworks_core::protocol::RetryAdvice::AfterBlockerClears,
            )
        };
        Err(
            devworks_core::services::kernel::Refusal::new(code, "fixture_capacity", None)
                .retry(retry)
                .fault(devworks_core::protocol::CorrelationId(id(
                    "job-capacity-fault",
                ))),
        )
    }
}

#[test]
fn a_scheduled_run_holds_while_its_tool_call_waits_and_resumes_when_it_clears() {
    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    let prompt = seed_job_prompt(&f);
    let wake_prompt = seed_prompt_in(&f, "wake-prompt", None);
    let wire = JobWire::new(vec![
        Answer::Tool {
            name: "sessions_get_query",
            arguments: r#"{"sessionId":"session-a"}"#,
        },
        Answer::Text("Done after the hold"),
    ]);
    let (open, calls) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicUsize::new(0)),
    );
    let ports = capacity_ports(
        &f,
        wire.clone(),
        Capacity {
            open: open.clone(),
            calls: calls.clone(),
        },
    );
    runtime().block_on(async {
        let app = boot(ports).await.unwrap();
        let run = run_job(
            &f,
            &app,
            prompt,
            json!({"kind":"Model","modelId":"watch-model"}),
        );
        let holding = within(
            "the run holds on its waiting tool call",
            wait_run(&f, &app, &run, |r| r.status == "Holding" || terminal(r)),
        )
        .await;
        assert_eq!(holding.status, "Holding", "{holding:?}");
        assert!(
            holding
                .hold
                .as_deref()
                .unwrap()
                .contains("waiting on a hold"),
            "{holding:?}"
        );
        assert_eq!(wire.requests().len(), 1, "no model request while it holds");
        // The hold clears; a committed state change wakes the waiting call.
        open.store(true, Ordering::SeqCst);
        job_command(
            &f,
            &app,
            "jobs.create",
            "job-wake",
            3,
            json!({"scope":{"kind":"Workspace"},"title":"Wake","schedule":{"kind":"Manual"},
                "definition":{"kind":"Inference","prompt":wake_prompt,
                    "route":{"kind":"Model","modelId":"watch-model"},"effort":"Default"},
                "enabled":false}),
        );
        let finished = within("the resumed run", wait_run(&f, &app, &run, terminal)).await;
        assert_eq!(finished.status, "Succeeded", "{finished:?}");
        assert!(finished.hold.is_none(), "{finished:?}");
        assert!(calls.load(Ordering::SeqCst) >= 2);
        assert_eq!(wire.requests().len(), 2);
        app.shutdown().await;
    });
}

#[test]
fn an_app_level_scheduled_run_completes_attributed_to_its_run_without_a_project() {
    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    let prompt = seed_prompt_in(&f, "app-prompt", None);
    let wire = JobWire::new(vec![Answer::Text("Workspace scan done")]);
    runtime().block_on(async {
        let app = boot(job_ports(&f, wire.clone())).await.unwrap();
        let run = run_job_in(
            &f,
            &app,
            prompt,
            json!({"kind":"Model","modelId":"watch-model"}),
            json!({"kind":"Workspace"}),
        );
        let finished = within("an app-level run", wait_run(&f, &app, &run, terminal)).await;
        assert_eq!(finished.status, "Succeeded", "{finished:?}");
        assert!(finished.project_id.is_none());
        let session = finished.session_id.clone().unwrap();
        let (stored, entries) = {
            let session = session.clone();
            read(&*f.store, move |r| {
                Ok((
                    r.sessions().session(&session)?.unwrap(),
                    r.sessions().entries(&session, 0, 50)?,
                ))
            })
        };
        assert!(stored.project_id.is_none() && stored.root_id.is_none());
        let attempt = entries
            .iter()
            .find_map(
                |e| match serde_json::from_value::<TranscriptBody>(e.body.clone()).ok()? {
                    TranscriptBody::AssistantAttempt { attempt_id, .. } => Some(attempt_id.0),
                    _ => None,
                },
            )
            .expect("the answer's attempt");
        let usage = read(&*f.store, move |r| r.usage().inference_attempt(&attempt)).unwrap();
        assert_eq!(usage.job_run_id.as_ref(), Some(&run));
        assert_eq!(usage.session_id.as_ref(), Some(&session));
        assert!(usage.project_id.is_none() && usage.work_id.is_none());
        // The request's `Attribution::Job` itself is not stored; the usage asserted above
        // records the same ownership: the run, its session, and no project or work.
        app.shutdown().await;
    });
}

/// [`job_ports`] with `sessions.get` answered by `capacity`.
fn capacity_ports(f: &Fx, wire: Arc<dyn StreamingHttp>, capacity: Capacity) -> Composition {
    let mut ports = job_ports(f, wire);
    let mut scripted = UseCases::new();
    scripted.register("sessions.get", Some(Arc::new(capacity)), None);
    ports.test_overrides = devworks_engine::TestOverrides::new(scripted);
    ports
}

/// Reopens the store of `f` after its runtime shut down.
fn reopen(f: Fx) -> Fx {
    let (h, old_store) = f.into_parts();
    drop(old_store);
    h.wait_released();
    let store = h.open();
    Fx::over(h, store)
}

#[test]
fn a_run_resumed_while_holding_reports_resumed_when_its_wait_clears() {
    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    let prompt = seed_job_prompt(&f);
    let open = Arc::new(AtomicBool::new(false));
    let first = JobWire::new(vec![Answer::Tool {
        name: "sessions_get_query",
        arguments: r#"{"sessionId":"session-a"}"#,
    }]);
    let rt = runtime();
    let run = rt.block_on(async {
        let ports = capacity_ports(
            &f,
            first.clone(),
            Capacity {
                open: open.clone(),
                calls: Arc::new(AtomicUsize::new(0)),
            },
        );
        let app = boot(ports).await.unwrap();
        let run = run_job(
            &f,
            &app,
            prompt,
            json!({"kind":"Model","modelId":"watch-model"}),
        );
        let holding = within(
            "the run holds on its waiting tool call",
            wait_run(&f, &app, &run, |r| r.status == "Holding" || terminal(r)),
        )
        .await;
        assert_eq!(holding.status, "Holding", "{holding:?}");
        app.shutdown().await;
        let paused = job_run(&f, &run);
        assert_eq!(paused.status, "Holding", "{paused:?}");
        assert!(paused.hold.is_some());
        run
    });
    drop(rt);
    let f = reopen(f);
    // The wait cleared while the app was closed.
    open.store(true, Ordering::SeqCst);
    let second = JobWire::new(vec![Answer::Text("Resumed after the hold")]);
    runtime().block_on(async {
        let ports = capacity_ports(
            &f,
            second.clone(),
            Capacity {
                open: open.clone(),
                calls: Arc::new(AtomicUsize::new(0)),
            },
        );
        let app = boot(ports).await.unwrap();
        let finished = within("the resumed held run", wait_run(&f, &app, &run, terminal)).await;
        assert_eq!(finished.status, "Succeeded", "{finished:?}");
        assert_eq!(finished.resumptions, 1, "{finished:?}");
        // Succeeding from Holding keeps its hold; only a reported release clears it.
        assert!(finished.hold.is_none(), "{finished:?}");
        assert_eq!(second.requests().len(), 1);
        app.shutdown().await;
    });
}

#[test]
fn a_run_started_while_scheduled_inference_stops_resumes_at_the_next_boot() {
    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    let prompt = seed_job_prompt(&f);
    let first = JobWire::new(vec![Answer::Text("never sent")]);
    let rt = runtime();
    let run = rt.block_on(async {
        let app = boot(job_ports(&f, first.clone())).await.unwrap();
        // Shutdown's first step stops the pipeline while the scheduler may still start a run.
        app.stop_scheduled_inference();
        let run = run_job(
            &f,
            &app,
            prompt,
            json!({"kind":"Model","modelId":"watch-model"}),
        );
        let taken = within(
            "the run is taken without a turn",
            wait_run(&f, &app, &run, |r| r.status != "Queued"),
        )
        .await;
        assert_eq!(taken.status, "Running", "not failed at shutdown: {taken:?}");
        assert!(taken.reason.is_none(), "{taken:?}");
        app.shutdown().await;
        assert!(first.requests().is_empty());
        run
    });
    drop(rt);
    let f = reopen(f);
    let second = JobWire::new(vec![Answer::Text("Ran after restart")]);
    runtime().block_on(async {
        let app = boot(job_ports(&f, second.clone())).await.unwrap();
        let finished = within("the resumed run", wait_run(&f, &app, &run, terminal)).await;
        assert_eq!(finished.status, "Succeeded", "{finished:?}");
        assert_eq!(finished.resumptions, 1, "{finished:?}");
        assert_eq!(second.requests().len(), 1);
        app.shutdown().await;
    });
}

/// A workspace job whose task targets a project runs in that project: its session, agent and
/// usage are the project's, though the run's own scope is the workspace.
#[test]
fn a_workspace_job_targeting_a_project_completes_in_that_project() {
    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    let prompt = seed_job_prompt(&f);
    let wire = JobWire::new(vec![Answer::Text("Project scan done")]);
    runtime().block_on(async {
        let app = boot(job_ports(&f, wire.clone())).await.unwrap();
        let run = run_definition(
            &f,
            &app,
            json!({"kind":"Inference","prompt":prompt,
                "route":{"kind":"Model","modelId":"watch-model"},"effort":"Default",
                "projectId":"project-a"}),
            json!({"kind":"Workspace"}),
        );
        let finished = within(
            "a workspace job targeting a project",
            wait_run(&f, &app, &run, terminal),
        )
        .await;
        assert_eq!(
            finished.status,
            "Succeeded",
            "{finished:?}; {:?}",
            wire.requests()
        );
        assert!(finished.project_id.is_none(), "{finished:?}");
        assert_eq!(wire.requests().len(), 1);
        let session = finished.session_id.clone().unwrap();
        let stored = read(&*f.store, move |r| r.sessions().session(&session)).unwrap();
        assert_eq!(stored.project_id, Some(ProjectId(id("project-a"))));
        app.shutdown().await;
    });
}

/// Refuses every write that records an inference handoff while `held`.
struct HoldHandoff {
    inner: Arc<dyn ApplicationStore>,
    held: Arc<AtomicBool>,
    refused: Arc<AtomicUsize>,
}
impl ApplicationStore for HoldHandoff {
    fn info(&self) -> StoreInfo {
        self.inner.info()
    }
    fn submit_write(&self, o: WriteOptions, job: Box<dyn WriteJob>) -> Result<(), StorageError> {
        self.inner.submit_write(
            o,
            Box::new(HandoffJob {
                inner: job,
                held: self.held.clone(),
                refused: self.refused.clone(),
            }),
        )
    }
    fn read(
        &self,
        o: &ReadOptions,
        w: &mut dyn FnMut(&dyn ReadSnapshot) -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        self.inner.read(o, w)
    }
}
struct HandoffJob {
    inner: Box<dyn WriteJob>,
    held: Arc<AtomicBool>,
    refused: Arc<AtomicUsize>,
}
impl HandoffJob {
    /// The operations of active job runs that record a handoff.
    fn handed_off(tx: &mut dyn WriteTransaction) -> Result<Vec<String>, StorageError> {
        let mut found = Vec::new();
        for job in tx.jobs().all_jobs(None, 50)? {
            let Some(run) = tx.jobs().active_run(&job.id)? else {
                continue;
            };
            let Some(operation) = run.operation_id else {
                continue;
            };
            if tx
                .operations()
                .operation(&operation)?
                .is_some_and(|record| devworks_core::services::jobs::runner::handed_off(&record))
            {
                found.push(operation.0.as_str().to_owned());
            }
        }
        Ok(found)
    }
}
impl WriteJob for HandoffJob {
    fn run(&mut self, tx: &mut dyn WriteTransaction) -> Result<(), StorageError> {
        let held = self.held.load(Ordering::SeqCst);
        let before = if held {
            Self::handed_off(tx)?
        } else {
            Vec::new()
        };
        self.inner.run(tx)?;
        if held && Self::handed_off(tx)?.iter().any(|op| !before.contains(op)) {
            self.refused.fetch_add(1, Ordering::SeqCst);
            return Err(StorageError::Busy);
        }
        Ok(())
    }
    fn finish(self: Box<Self>, outcome: Result<(), StorageError>) {
        self.inner.finish(outcome)
    }
}

/// The turn sends nothing until the scheduler has recorded its handoff, which saves the run:
/// inference admitted before it would be fenced by that save.
#[test]
fn a_scheduled_turn_sends_nothing_before_its_handoff_is_recorded() {
    let _native_case = native_runtime_case();
    let h = Harness::new();
    let inner = h.open();
    seed(&h);
    let (held, refused) = (
        Arc::new(AtomicBool::new(true)),
        Arc::new(AtomicUsize::new(0)),
    );
    let f = Fx::over(
        h,
        Arc::new(HoldHandoff {
            inner,
            held: held.clone(),
            refused: refused.clone(),
        }),
    );
    seed_local_route(&f);
    let prompt = seed_job_prompt(&f);
    let wire = JobWire::new(vec![Answer::Text("Scheduled work done")]);
    runtime().block_on(async {
        let app = boot(job_ports(&f, wire.clone())).await.unwrap();
        let run = run_job(
            &f,
            &app,
            prompt,
            json!({"kind":"Model","modelId":"watch-model"}),
        );
        within("the handoff is refused", async {
            while refused.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        // The session is open, but no model request left while the handoff is unrecorded.
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(wire.requests().is_empty(), "{:?}", wire.requests());
        held.store(false, Ordering::SeqCst);
        let finished = within(
            "a run whose handoff was delayed",
            wait_run(&f, &app, &run, terminal),
        )
        .await;
        assert_eq!(
            finished.status,
            "Succeeded",
            "{finished:?}; {:?}",
            wire.requests()
        );
        assert_eq!(wire.requests().len(), 1);
        app.shutdown().await;
    });
}
