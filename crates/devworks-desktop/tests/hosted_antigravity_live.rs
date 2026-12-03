//! Opt-in live qualification. The DevWorks coordinator's inference is scripted locally; the
//! hosted child is the installed and signed Antigravity CLI using its signed-in Google plan.
#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

mod common;

use devworks_core::authority::destructive::FileIdentity;
use devworks_core::ports::http::HttpRequest;
use devworks_core::ports::provider_http::{
    HttpStream, ResponseHead, SendPhase, StreamCloser, StreamLimits, StreamingHttp, TransportError,
    TransportFailure,
};
use devworks_core::ports::storage::{
    ActivationFilter, ActivationOutcome, AssignmentPurpose, AssignmentState, Cancellation,
    DiscoveredModel, StoredConnection, StoredRouteModel, WatchEventState,
};
use devworks_core::ports::storage::{
    ApplicationStore, ApprovalSourceFilter, ConfigScope, GitWorktreeLocation, ProcessPhase,
    ReadOptions, ReadSnapshot, StorageError, StoredApproval, StoredGitWorktree, StoredRepository,
    WriteOptions, read_snapshot, run_write,
};
use devworks_core::protocol::data::{GitOid, ObjectFormat};
use devworks_core::protocol::records::HostedAgentSelection;
use devworks_core::protocol::results::{DomainCommandReply, DomainDecision};
use devworks_core::protocol::{CommandReply, Id, ProjectId, RootId};
use devworks_desktop::host::Engine;
use devworks_engine::Runtime;
use devworks_test_support::seed::{ProjectSeed, WorkSeed};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const PROJECT: &str = "antigravity-live";
const CHAT_WORK: &str = "antigravity-chat-checkout";
const AUTO_WORK: &str = "antigravity-auto-issue";
const CHAT_TREE: &str = "antigravity-project-chat";
const REPO: &str = "antigravity-live-repository";
const PROTOCOL: &str = "1.0-draft.1";
const LIVE_BOUND: Duration = Duration::from_secs(150);

struct Fixture {
    engine: Engine,
    _data: common::Root,
    chat_worktree: PathBuf,
}

impl Fixture {
    fn new(wire: Option<devworks_engine::providers::driver::ProviderComposition>) -> Self {
        assert_eq!(
            std::env::var("DEVWORKS_LIVE_ANTIGRAVITY").as_deref(),
            Ok("1"),
            "Set DEVWORKS_LIVE_ANTIGRAVITY=1 to use the signed-in plan with this disposable fixture"
        );
        let data = common::Root::new("antigravity-live");
        let home = std::env::var_os("HOME").expect("a native Google account home");
        let official = PathBuf::from(home).join(".local").join("bin").join("agy");
        assert!(
            official.is_file(),
            "install and sign in to Antigravity before running this live case"
        );
        let main = data.dir("repository").canonicalize().unwrap();
        git(&main, &["init", "--initial-branch=main"]);
        fs::write(
            main.join("README.md"),
            "Disposable DevWorks Antigravity qualification.\n",
        )
        .unwrap();
        git(&main, &["add", "README.md"]);
        git(
            &main,
            &[
                "-c",
                "user.name=DevWorks Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-m",
                "Start fixture",
            ],
        );
        let chat = data.dir("chat-worktree").canonicalize().unwrap();
        git(
            &main,
            &[
                "worktree",
                "add",
                "-b",
                "hosted-chat",
                chat.to_str().unwrap(),
            ],
        );
        let git_dir = PathBuf::from(git(&chat, &["rev-parse", "--absolute-git-dir"]));
        let common_dir = PathBuf::from(git(
            &chat,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        ));
        let head = git(&chat, &["rev-parse", "HEAD"]);
        let mut config = common::config(&data.0);
        config.providers = wire;
        config.connection_tick = None;
        config.use_installed_antigravity = true;
        let engine = Engine::start(config).expect("boot the real desktop runtime");
        let app = engine.host().runtime();
        let person = engine.host().user().principal().clone();
        let store = &**app.store();
        devworks_test_support::seed::rows(
            store,
            &[ProjectSeed::new(PROJECT)],
            &[
                WorkSeed::issue(CHAT_WORK, PROJECT),
                WorkSeed::issue(AUTO_WORK, PROJECT),
            ],
        )
        .unwrap();
        let repository = StoredRepository {
            id: id(REPO),
            location: main.to_str().unwrap().into(),
            name: "Antigravity fixture".into(),
            remote_url: None,
            primary: true,
            lifecycle: "Active".into(),
            languages: Vec::new(),
            revision: 1,
            registered_at_ms: 1,
        };
        let tree = StoredGitWorktree {
            id: id(CHAT_TREE),
            repository_id: id(REPO),
            work_id: id(CHAT_WORK),
            owner: person,
            ownership_revision: 1,
            owner_root_id: None,
            owner_assignment_id: None,
            registered_root_id: id("host-antigravity-fixture"),
            path: chat.to_str().unwrap().into(),
            branch: "refs/heads/hosted-chat".into(),
            head: GitOid {
                format: ObjectFormat::Sha1,
                hex: head,
            },
            revision: 1,
            removed: false,
            location: Some(GitWorktreeLocation {
                root: identity(&chat),
                git_dir: identity(&git_dir),
                common_dir: identity(&common_dir),
            }),
            pending_operation_id: None,
            last_operation_id: None,
            last_result: None,
        };
        run_write(store, WriteOptions::fixture(), move |tx| {
            tx.projects().insert_repository(&repository)?;
            tx.projects().set_members(&project(), &[id(REPO)])?;
            tx.work()
                .set_work_repositories(&id(CHAT_WORK), &[id(REPO)])?;
            tx.work()
                .set_work_repositories(&id(AUTO_WORK), &[id(REPO)])?;
            tx.git().insert_git_worktree(&tree)
        })
        .unwrap();
        Self {
            _data: data,
            engine,
            chat_worktree: chat,
        }
    }

    fn app(&self) -> &Runtime {
        self.engine.host().runtime()
    }

    fn selection(&self) -> HostedAgentSelection {
        let job = self
            .engine
            .host()
            .antigravity_models_for_worktree(project(), id(CHAT_TREE))
            .expect("installed Antigravity is available for native project discovery");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let offers = runtime.block_on(async {
            tokio::time::timeout(LIVE_BOUND, job)
                .await
                .expect("model offer deadline")
                .expect("model offer worker")
                .expect("qualified paid model offers")
        });
        offers.into_iter().find(|offer| {
            matches!(offer, HostedAgentSelection::Antigravity { model, thinking: Some(thinking), .. }
                if model.as_str() == "gemini-4-neon" && thinking.as_str() == "low")
        }).expect("the exact native Gemini model and effort must be offered")
    }

    fn command(&self, operation: &str, frame: Value) -> Value {
        applied(
            self.app()
                .command(self.engine.host().user(), operation, &bytes(&frame))
                .unwrap(),
        )
    }

    fn read<T>(&self, f: impl FnOnce(&dyn ReadSnapshot) -> Result<T, StorageError>) -> T {
        read_snapshot(&**self.app().store(), &ReadOptions::default(), f).unwrap()
    }

    fn decision(&self, row: &StoredApproval, decision: &str, key: &str) -> DomainCommandReply {
        let input = json!({"kind":"approvals.record_human_decision","proposalId":row.id,
            "expectedRevision":row.revision.to_string(),"contentDigest":row.content_digest,
            "decision":decision,"rationale":"The disposable fixture matches this exact action"});
        self.app()
            .record_human_decision_received(
                self.engine.host().user(),
                &bytes(&frame(3, key, input)),
                self.app().desktop_control_epoch(),
            )
            .unwrap()
    }

    fn pending(&self, marker: &str) -> StoredApproval {
        until("exact live Antigravity tool decision", || {
            self.read(|s| {
            for source in s.decisions().list_approval_sources(&ApprovalSourceFilter {
                scope: ConfigScope::Project(project()), state: None,
            }, None, 32)? {
                if let Some(row) = s.decisions().approval(&source.id)?
                    && row.state == "Pending"
                    && row.payload["reviewed"]["request"]["input"]["toolCall"]["args"]["Content"] == marker
                {
                    return Ok(Some(row));
                }
            }
            Ok(None)
        })
        })
    }

    fn process_reaped(&self, row: &StoredApproval) {
        let process = id(row.payload["reviewed"]["request"]["process"]
            .as_str()
            .unwrap());
        until("owned Antigravity process reaped", || {
            self.read(|s| {
                Ok(s.resources()
                    .process(&process)?
                    .filter(|record| record.phase == ProcessPhase::Reaped))
            })
        });
    }
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null") // dev-host: allow-path ignore personal Git config in isolated test
        .output()
        .expect("fixture git");
    assert!(
        output.status.success(),
        "fixture Git command failed with {}",
        output.status
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn identity(path: &Path) -> FileIdentity {
    let metadata = fs::metadata(path).unwrap();
    FileIdentity {
        volume: metadata.dev(),
        file: metadata.ino(),
    }
}

fn until<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + LIVE_BOUND;
    loop {
        if let Some(result) = check() {
            return result;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(50));
    }
}

fn id(text: &str) -> Id {
    Id::new(text).unwrap()
}
fn project() -> ProjectId {
    ProjectId(id(PROJECT))
}
fn bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}
fn frame(revision: u32, key: &str, body: Value) -> Value {
    json!({"protocol":PROTOCOL,"mode":"Command","schemaRevision":revision,"requestKey":key,"body":body})
}
fn applied(reply: DomainCommandReply) -> Value {
    let CommandReply::Recorded { receipt, .. } = reply else {
        panic!("command was not recorded")
    };
    let DomainDecision::Applied { result } = receipt.decision else {
        panic!("command did not apply: {:?}", receipt.decision)
    };
    serde_json::to_value(result).unwrap()["value"].clone()
}

#[test]
#[ignore = "uses the signed-in, installed Antigravity CLI and a small amount of plan quota"]
fn live_devworks_chat_approves_denies_and_stops_antigravity() {
    let _local = common::native_runtime_case();
    let native_requests = Arc::new(NoNativeInference::default());
    let fixture = Fixture::new(Some(
        devworks_engine::providers::driver::ProviderComposition::new(native_requests.clone()),
    ));
    let selection = fixture.selection();
    for (case, marker, action) in [
        ("approve", "DW551_DEVWORKS_APPROVED", Some("Approve")),
        ("deny", "DW551_DEVWORKS_DENIED", Some("Reject")),
        ("stop", "DW551_DEVWORKS_STOPPED", None),
    ] {
        let session = fixture.command(
            "sessions.start",
            frame(
                42,
                &format!("start-{case}"),
                json!({
                    "kind":"sessions.start","scope":{"kind":"Project","projectId":PROJECT},
                    "title":format!("Antigravity live {case}"),"hostedAgent":selection,
                }),
            ),
        );
        let session_id = id(session["id"].as_str().expect("native hosted Chat session"));
        let file = format!("qualification-{case}.txt");
        let target = fixture.chat_worktree.join(&file);
        let prompt = format!(
            "Use only the write_file editor tool, never the terminal, to create {file} in the current worktree. Its exact content must be {marker}. Wait for client approval. If denied do not retry or create it another way. Then reply DW551_CHAT_FINISHED."
        );
        fixture.command("sessions.append_message", json!({"protocol":PROTOCOL,"schemaRevision":33,
            "requestKey":format!("message-{case}"),"sessionId":session_id,"expectedSessionRevision":"1",
            "content":[{"kind":"Text","text":prompt}]}));
        let proposal = fixture.pending(marker);
        assert!(!target.exists(), "worktree changed before consent");
        let app = fixture.app();
        let person = fixture.engine.host().user();
        let snapshot = app
            .hosted_chat_state(person, &session_id)
            .unwrap()
            .expect("hosted Chat state");
        assert!(
            snapshot.steer.is_none(),
            "Antigravity cannot steer while waiting for a permission answer"
        );
        if let Some(decision) = action {
            applied(fixture.decision(&proposal, decision, &format!("decision-{case}")));
        } else {
            app.stop_hosted_chat(person, &snapshot.stop.expect("exact active native reply"))
                .unwrap();
        }
        if action == Some("Approve") {
            until("streamed and retained Antigravity chat reply", || {
                fixture.read(|s| {
                    Ok(s.sessions()
                        .entries(&session_id, 0, 30)?
                        .into_iter()
                        .find(|entry| {
                            entry.body["visibleText"]
                                .as_str()
                                .is_some_and(|text| text.contains("DW551_CHAT_FINISHED"))
                        }))
                })
            });
            assert_eq!(fs::read_to_string(&target).unwrap(), marker);
            let revision = fixture
                .read(|read| read.sessions().session(&session_id))
                .unwrap()
                .revision;
            const SECOND: &str = "DW551_DEVWORKS_SECOND";
            let title = "qualification-second.txt";
            fixture.command("sessions.append_message", json!({"protocol":PROTOCOL,"schemaRevision":33,
                "requestKey":"message-continue", "sessionId":session_id,"expectedSessionRevision":revision.to_string(),
                "content":[{"kind":"Text","text":format!("Use the write_file tool to create {title} with exact content {SECOND}. Wait for client approval. Reply DW551_SECOND_FINISHED.")}]}));
            let second = fixture.pending(SECOND);
            assert_eq!(
                second.target_id, proposal.target_id,
                "the same owned ACP process continued Chat"
            );
            assert_ne!(
                second.id, proposal.id,
                "a new turn has a distinct approval receipt"
            );
            applied(fixture.decision(&second, "Approve", "decision-continue"));
            until("second DevWorks Chat reply persisted", || {
                fixture.read(|read| {
                    Ok(read
                        .sessions()
                        .entries(&session_id, 0, 40)?
                        .into_iter()
                        .find(|entry| {
                            entry.body["visibleText"]
                                .as_str()
                                .is_some_and(|text| text.contains("DW551_SECOND_FINISHED"))
                        }))
                })
            });
            assert_eq!(
                fs::read_to_string(fixture.chat_worktree.join(title)).unwrap(),
                SECOND
            );
        } else {
            if action.is_some() {
                until("exact denied Chat permission settled", || {
                    fixture.read(|read| {
                        Ok(read
                            .sessions()
                            .recent_hosted_activity(&session_id)?
                            .into_iter()
                            .find(|item| item.to_string().contains("Denied")))
                    })
                });
            }
            assert!(!target.exists(), "denied or stopped file effect occurred");
        }
        if action.is_none() {
            fixture.process_reaped(&proposal);
            let late = fixture.decision(&proposal, "Approve", "late-after-exact-stop");
            assert!(matches!(late, CommandReply::Recorded { receipt, .. }
                if matches!(receipt.decision, DomainDecision::Refused { .. })));
            assert!(!target.exists(), "late decision escaped the Stop fence");
        }
        println!(
            "Live DevWorks Chat {case}: paid native ACP, exact proposal, checked worktree effect"
        );
    }
    assert_eq!(
        native_requests.0.load(Ordering::SeqCst),
        0,
        "hosted Chat must use Antigravity for all three cases"
    );
}

#[derive(Default)]
struct NoNativeInference(AtomicUsize);
impl StreamingHttp for NoNativeInference {
    fn open(
        &self,
        _: &HttpRequest,
        _: &StreamLimits,
        _: &Cancellation,
    ) -> Result<Box<dyn HttpStream>, TransportError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(TransportError {
            phase: SendPhase::NotSent,
            kind: TransportFailure::Unreachable,
        })
    }
}

#[test]
#[ignore = "uses the signed-in, installed Antigravity CLI and a small amount of plan quota"]
fn live_devworks_chat_steers_a_running_antigravity_reply() {
    let _local = common::native_runtime_case();
    let native_requests = Arc::new(NoNativeInference::default());
    let fixture = Fixture::new(Some(
        devworks_engine::providers::driver::ProviderComposition::new(native_requests.clone()),
    ));
    let session = fixture.command(
        "sessions.start",
        frame(
            42,
            "start-steering",
            json!({
                "kind":"sessions.start","scope":{"kind":"Project","projectId":PROJECT},
                "title":"Antigravity live steering","hostedAgent":fixture.selection(),
            }),
        ),
    );
    let session = id(session["id"].as_str().unwrap());
    const STARTED: &str = "DW552_ORIGINAL_STARTED";
    const REPLY: &str = "DW552_STEERED_REPLY";
    let instruction = format!("Do not make any more tool calls. Reply with exactly {REPLY}.");
    fixture.command(
        "sessions.append_message",
        json!({
            "protocol":PROTOCOL,"schemaRevision":33,"requestKey":"message-steering",
            "sessionId":session,"expectedSessionRevision":"1",
            "content":[{"kind":"Text","text":format!("Start with {STARTED} on a line by itself, then spell out every number from 1 to 180, one per line. Use no tools. Follow any newer instruction I send.")}],
        }),
    );
    let app = fixture.app();
    let person = fixture.engine.host().user();
    let active = until(
        "a scoped Send now control on the streaming native reply",
        || {
            let preview = app
                .hosted_chat_preview(person, &session)
                .unwrap()
                .flatten()?;
            if !preview.text.contains(STARTED) {
                return None;
            }
            assert!(
                preview.finalized_through.is_none(),
                "original reply completed before steering"
            );
            app.hosted_chat_state(person, &session).unwrap()?.steer
        },
    );
    app.steer_hosted_chat_received(person, &active, &instruction, app.desktop_control_epoch())
        .unwrap();
    until(
        "the steering instruction is written to the exact chat",
        || {
            fixture.read(|read| {
                Ok(read
                    .sessions()
                    .entries(&session, 0, 30)?
                    .into_iter()
                    .find(|entry| {
                        entry.kind == "UserMessage" && entry.body.to_string().contains(REPLY)
                    }))
            })
        },
    );
    until(
        "a real Gemini reply with the steering instruction applied",
        || {
            let state = app.hosted_chat_state(person, &session).unwrap().unwrap();
            assert!(
                !matches!(
                    state.status,
                    Some(devworks_engine::WorkspaceReplyStatus::NeedsReconciliation)
                ),
                "native steering needs reconciliation: {:?}",
                state.outcome_detail,
            );
            fixture.read(|read| {
                Ok(read
                    .sessions()
                    .entries(&session, 0, 40)?
                    .into_iter()
                    .find(|entry| {
                        entry.body["visibleText"]
                            .as_str()
                            .is_some_and(|v| v.contains(REPLY))
                    }))
            })
        },
    );
    let submissions = fixture.read(|read| {
        Ok(read
            .sessions()
            .entries(&session, 0, 40)?
            .into_iter()
            .filter(|entry| entry.kind == "UserMessage" && entry.body.to_string().contains(REPLY))
            .count())
    });
    assert_eq!(submissions, 1, "one durable user instruction");
    assert!(
        app.steer_hosted_chat_received(
            person,
            &active,
            "Do not replay",
            app.desktop_control_epoch()
        )
        .is_err(),
        "the previous reply can no longer accept steering"
    );
    assert_eq!(native_requests.0.load(Ordering::SeqCst), 0);
    println!(
        "Live DevWorks Chat: Gemini applied a single scoped steering instruction during streaming"
    );
}

const HANDOFF: &str = "DW551_LIVE_AUTO_HANDOFF";
const AUTO_MARKER: &str = "DW551_LIVE_AUTO_EDIT";

#[derive(Default)]
struct AutoCoordinator {
    store: OnceLock<Arc<dyn ApplicationStore>>,
    delegated: AtomicBool,
    received_handoff: AtomicBool,
}

impl StreamingHttp for AutoCoordinator {
    fn open(
        &self,
        request: &HttpRequest,
        _: &StreamLimits,
        _: &Cancellation,
    ) -> Result<Box<dyn HttpStream>, TransportError> {
        let payload: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
        if payload["model"] == "devworks-auto-classifier-fixture" {
            let route = json!({"choices":[{"index":0,"delta":{"content":"High"},"finish_reason":"stop"}],"usage":{"prompt_tokens":20,"completion_tokens":1}});
            return Ok(Box::new(FixtureStream {
                head: ResponseHead {
                    status: 200,
                    headers: vec![("content-type".into(), "text/event-stream".into())],
                },
                response: std::io::Cursor::new(
                    format!("data: {route}\n\ndata: [DONE]\n\n").into_bytes(),
                ),
            }));
        }
        assert_eq!(
            payload["model"], "devworks-auto-fixture",
            "the real child must not route through native inference"
        );
        let input = payload.to_string();
        if input.contains("Hosted result from session") && input.contains(HANDOFF) {
            self.received_handoff.store(true, Ordering::SeqCst);
        }
        let delegate = payload["tools"].as_array().and_then(|tools| {
            tools.iter().find_map(|tool| {
                tool["function"]["name"]
                    .as_str()
                    .filter(|name| name.contains("delegate"))
            })
        });
        let response = if let Some(name) = delegate
            && !self.delegated.swap(true, Ordering::SeqCst)
        {
            let root = RootId(id(AUTO_WORK));
            let store = self.store.get().expect("native coordinator fixture store");
            let revision = read_snapshot(&**store, &ReadOptions::default(), |s| {
                s.runs().root_control(&root)
            })
            .unwrap()
            .unwrap()
            .revision;
            let args = json!({"rootId":root,"expectedControlRevision":revision.to_string(),"taskIds":[],"roleId":"worker",
                "instruction":format!("Use the write_file editor tool only, without any terminal command or other tool. Write exactly {AUTO_MARKER} into qualification-auto.txt in the assigned worktree. Wait for client approval. If denied, do not retry. Once it is created, return exactly {HANDOFF}."),
                "hostedAgent":{"kind":"Antigravity","model":"gemini-4-neon","thinking":"low"}});
            let event = json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"live-auto-delegate","type":"function","function":{"name":name,"arguments":args.to_string()}}]},"finish_reason":null}]});
            format!(
                "data: {event}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\n"
            )
        } else {
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Native coordinator finished the verified child result.\"},\"finish_reason\":\"stop\"}]}\n\n".to_owned()
        };
        Ok(Box::new(FixtureStream {
            head: ResponseHead {
                status: 200,
                headers: vec![("content-type".into(), "text/event-stream".into())],
            },
            response: std::io::Cursor::new(format!("{response}data: [DONE]\n\n").into_bytes()),
        }))
    }
}

struct FixtureStream {
    head: ResponseHead,
    response: std::io::Cursor<Vec<u8>>,
}

struct FixtureCloser;
impl StreamCloser for FixtureCloser {
    fn close(&self) -> Result<(), TransportError> {
        Ok(())
    }
}
impl HttpStream for FixtureStream {
    fn closer(&self) -> Arc<dyn StreamCloser> {
        Arc::new(FixtureCloser)
    }
    fn head(&self) -> &ResponseHead {
        &self.head
    }
    fn read(&mut self, buffer: &mut [u8], _: &Cancellation) -> Result<usize, TransportError> {
        Ok(std::io::Read::read(&mut self.response, buffer).expect("in-memory fixture"))
    }
    fn close(&mut self) -> Result<(), TransportError> {
        Ok(())
    }
}

fn seed_coordinator(store: &dyn ApplicationStore) {
    run_write(store, WriteOptions::fixture(), |tx| {
        let connection = id("auto-fixture-connection");
        let time = tx.now_ms();
        tx.router().put_connection(&StoredConnection {
            id: connection.clone(), name: "Deterministic DevWorks coordinator".into(), profile: "CompatibleChat".into(),
            endpoint: "http://localhost:11434/v1".into(), enabled: true, local_free: true, open_router: None,
            credential_ref: None, credential_revision: 0, credential_epoch: None, lifecycle: "Connected".into(),
            state_reason: None, account_revision: 1, refresh_operation_id: None, account_digest: None,
            access_expires_at_ms: None, risk: None, discovered: Some(["devworks-auto-fixture", "devworks-auto-classifier-fixture"].into_iter().map(|model| DiscoveredModel { id:model.into(), context_tokens:Some(16_000) }).collect()),
            discovered_at_ms: Some(time), healthy: Some(true), checked_at_ms: Some(time), revision: 1,
            created_at_ms: time, updated_at_ms: time,
        }, None)?;
        tx.router().put_route_model(&StoredRouteModel {
            id: id("auto-fixture-high"), display_name: "Deterministic coordinator".into(), endpoint_profile: "CompatibleChat".into(),
            upstream_model_id: "devworks-auto-fixture".into(), enabled: true, efforts: Vec::new(), image_input: false,
            tools: true, context_tokens: Some(16_000), connection_id: Some(connection.clone()), position: 1, revision: 1, updated_at_ms: time,
        }, None)?;
        tx.router().put_route_model(&StoredRouteModel {
            id:id("auto-fixture-low"), display_name:"Deterministic classifier".into(), endpoint_profile:"CompatibleChat".into(),
            upstream_model_id:"devworks-auto-classifier-fixture".into(), enabled:true, efforts:Vec::new(), image_input:false,
            tools:false, context_tokens:Some(16_000), connection_id:Some(connection), position:2, revision:1, updated_at_ms:time,
        }, None)?;
        let values: serde_json::Map<String, Value> = [
            ("routing.tierLow.members", json!(["auto-fixture-low"])),
            ("routing.tierHigh.members", json!(["auto-fixture-high"])), ("routing.managedAuto", json!(true)),
        ].into_iter().map(|(key, value)| (key.into(), json!({
            "schema":devworks_core::settings::catalog::descriptor(key).unwrap().schema_ref(), "value":value,
        }))).collect();
        let scope = ConfigScope::Workspace;
        let current = tx.configuration().current(&scope, "settings")?.map_or(1, |revision| revision.revision);
        tx.configuration().append_revision(&scope, "settings", current, 1, json!({"values":values}))?;
        Ok(())
    }).unwrap();
}

struct AutoFixture {
    fixture: Fixture,
    wire: Arc<AutoCoordinator>,
    root: RootId,
    row: StoredApproval,
    child: devworks_core::protocol::AssignmentId,
    path: PathBuf,
}

fn begin_live_auto() -> AutoFixture {
    let wire = Arc::new(AutoCoordinator::default());
    let fixture = Fixture::new(Some(
        devworks_engine::providers::driver::ProviderComposition::new(wire.clone()),
    ));
    fixture.selection();
    let app = fixture.app();
    wire.store
        .set(app.store().clone())
        .unwrap_or_else(|_| panic!("store already assigned"));
    seed_coordinator(&**app.store());
    let preference = devworks_core::settings::catalog::ANTIGRAVITY_DELEGATION_KEY;
    let schema = devworks_core::settings::catalog::descriptor(preference)
        .unwrap()
        .schema_ref();
    let current = fixture
        .read(|s| {
            s.configuration()
                .current(&ConfigScope::Project(project()), "settings")
        })
        .map_or(1, |revision| revision.revision);
    let enable = frame(
        8,
        "enable-antigravity-delegation",
        json!({
            "kind":"settings.save_revision", "scope":{"kind":"Project","projectId":PROJECT},
            "expectedRevision":current.to_string(), "entries":[{"key":preference,"value":{"schema":schema,"value":true}}],
        }),
    );
    applied(
        app.confirm_hosted_delegation_received(
            fixture.engine.host().user(),
            &bytes(&enable),
            app.desktop_control_epoch(),
        )
        .unwrap(),
    );
    let root = RootId(id(AUTO_WORK));
    let (work_rev, control_rev) = fixture.read(|s| {
        Ok((
            s.work().work(&root.0)?.unwrap().revision,
            s.runs()
                .root_control(&root)?
                .map_or(1, |control| control.revision),
        ))
    });
    fixture.command("runs.start", json!({"protocol":PROTOCOL,"requestKey":"start-live-auto",
        "command":{"kind":"runs.start","rootId":root,"expectedWorkRevision":work_rev.to_string(),"expectedControlRevision":control_rev.to_string()}}));
    let row = fixture.pending(AUTO_MARKER);
    let worktree = id(row.payload["reviewed"]["request"]["worktree"]["id"]
        .as_str()
        .unwrap());
    let checkout = fixture
        .read(|s| s.git().git_worktree(&worktree))
        .expect("native child owns a recorded worktree");
    let child = checkout
        .owner_assignment_id
        .clone()
        .expect("separate assigned child custody");
    assert_eq!(checkout.work_id, root.0);
    assert_ne!(Path::new(&checkout.path), fixture.chat_worktree);
    let path = PathBuf::from(checkout.path).join("qualification-auto.txt");
    assert!(!path.exists());
    AutoFixture {
        fixture,
        wire,
        root,
        row,
        child,
        path,
    }
}

#[test]
#[ignore = "uses the signed-in, installed Antigravity CLI and a small amount of plan quota"]
fn live_devworks_auto_delegates_an_issue_and_receives_antigravity_handoff() {
    let _local = common::native_runtime_case();
    let AutoFixture {
        fixture,
        wire,
        root,
        row,
        child,
        path,
    } = begin_live_auto();
    applied(fixture.decision(&row, "Approve", "approve-real-auto-edit"));
    fixture.process_reaped(&row);
    let assignment = until(
        "live child completion and handoff through native Auto",
        || {
            fixture.read(|s| {
                Ok(s.runs()
                    .assignment(&child)?
                    .filter(|assignment| assignment.state == AssignmentState::Completed))
            })
        },
    );
    assert_eq!(assignment.purpose, AssignmentPurpose::Child);
    assert_eq!(fs::read_to_string(path).unwrap(), AUTO_MARKER);
    let _ending = until("native Auto root completed", || {
        fixture.read(|s| {
            Ok(s.runs()
                .activations(&ActivationFilter::Root(root.clone()), None, 5)?
                .into_iter()
                .find(|activation| activation.outcome == Some(ActivationOutcome::Completed)))
        })
    });
    let transcript = fixture.read(|s| s.sessions().entries(&assignment.session_id, 0, 50));
    assert_eq!(
        transcript
            .iter()
            .filter(|entry| entry.body["visibleText"]
                .as_str()
                .is_some_and(|text| text.contains(HANDOFF)))
            .count(),
        1
    );
    let parent = assignment
        .parent_id
        .as_ref()
        .expect("native Auto owns hosted child");
    let parent_session = fixture
        .read(|s| s.runs().assignment(parent))
        .unwrap()
        .session_id;
    let accepted = fixture.read(|s| {
        s.watchers()
            .watch_events(&parent_session, &[WatchEventState::Acknowledged], 32)
    });
    assert_eq!(
        accepted
            .iter()
            .filter(|notice| {
                let detail = notice.payload.to_string();
                detail.contains("Hosted result from session") && detail.contains(HANDOFF)
            })
            .count(),
        1,
        "the parent consumed exactly one success handoff"
    );
    assert!(wire.delegated.load(Ordering::SeqCst));
    assert!(wire.received_handoff.load(Ordering::SeqCst));
    println!(
        "Live DevWorks Auto: scripted native coordinator called agents.delegate, real Antigravity child wrote the approved file in its own worktree, one handoff returned, native root completed"
    );
}

#[test]
#[ignore = "uses the signed-in, installed Antigravity CLI and a small amount of plan quota"]
fn live_devworks_auto_denial_cannot_complete_the_antigravity_child() {
    let _local = common::native_runtime_case();
    let AutoFixture {
        fixture,
        wire,
        root,
        row,
        child,
        path,
    } = begin_live_auto();
    applied(fixture.decision(&row, "Reject", "deny-real-auto-edit"));
    fixture.process_reaped(&row);
    let child = until("denial settles only the hosted child", || {
        fixture
            .read(|s| s.runs().assignment(&child))
            .filter(|child| child.state == AssignmentState::Failed)
    });
    let parent_session = fixture
        .read(|s| s.runs().assignment(child.parent_id.as_ref().unwrap()))
        .unwrap()
        .session_id;
    until("native parent acknowledged the failed child", || {
        let events = fixture.read(|s| {
            s.watchers()
                .watch_events(&parent_session, &[WatchEventState::Acknowledged], 32)
        });
        (events
            .iter()
            .filter(|notice| notice.payload.to_string().contains("denied a tool request"))
            .count()
            == 1)
            .then_some(())
    });
    assert!(!path.exists());
    assert!(!wire.received_handoff.load(Ordering::SeqCst));
    let _native_parent_completed = until("native root continues after a refused child", || {
        fixture.read(|s| {
            Ok(s.runs()
                .activations(&ActivationFilter::Root(root.clone()), None, 5)?
                .into_iter()
                .find(|activation| activation.outcome == Some(ActivationOutcome::Completed)))
        })
    });
    println!(
        "Live DevWorks Auto denial: file absent, owned child reaped, no successful task result"
    );
}

#[test]
#[ignore = "uses the signed-in, installed Antigravity CLI and a small amount of plan quota"]
fn live_devworks_auto_stop_fences_the_pending_antigravity_tool_decision() {
    let _local = common::native_runtime_case();
    let AutoFixture {
        fixture,
        wire,
        root,
        row,
        child,
        path,
    } = begin_live_auto();
    let control = fixture.read(|s| s.runs().root_control(&root)).unwrap();
    let stop = frame(
        1,
        "stop-live-auto",
        json!({
            "kind":"runs.stop", "rootId":root, "expectedControlRevision":control.revision.to_string(),
        }),
    );
    let reply = fixture
        .app()
        .command(fixture.engine.host().user(), "runs.stop", &bytes(&stop))
        .unwrap();
    assert!(matches!(reply, CommandReply::Recorded { receipt, .. }
        if matches!(receipt.decision, DomainDecision::Accepted { .. })));
    verify_unfinished_child(&fixture, &wire, &root, &row, &child, &path);
    assert!(
        matches!(fixture.decision(&row, "Approve", "late-after-auto-stop"),
        CommandReply::Recorded { receipt, .. } if matches!(receipt.decision, DomainDecision::Refused { .. }))
    );
    assert!(!path.exists());
    println!(
        "Live DevWorks Auto stop: pending approval revoked, file absent, owned child reaped, stale grant refused"
    );
}

fn verify_unfinished_child(
    fixture: &Fixture,
    wire: &AutoCoordinator,
    root: &RootId,
    row: &StoredApproval,
    child: &devworks_core::protocol::AssignmentId,
    path: &Path,
) {
    fixture.process_reaped(row);
    let ended = until(
        "stopped or denied native root settled without a successful child",
        || {
            fixture.read(|s| {
                Ok(s.runs()
                    .activations(&ActivationFilter::Root(root.clone()), None, 5)?
                    .into_iter()
                    .filter_map(|activation| activation.outcome)
                    .next())
            })
        },
    );
    assert_ne!(ended, ActivationOutcome::Completed);
    let assignment = fixture
        .read(|s| s.runs().assignment(child))
        .expect("retained child assignment");
    assert_ne!(assignment.state, AssignmentState::Completed);
    assert!(!path.exists(), "a denied or stopped task wrote a file");
    assert!(
        !wire.received_handoff.load(Ordering::SeqCst),
        "an uncompleted child supplied a success handoff"
    );
}
