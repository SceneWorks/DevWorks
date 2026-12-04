//! Opt-in macOS qualification using a signed-in Claude Code child and DevWorks' normal
//! Chat and Auto dispatch. The Auto classifier and coordinator are scripted locally.
#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

mod common;

use devworks_adapters::claude_code::{
    ClaudeError, ClaudeSdkTool, MacClaudeProcessHost, PinnedClaudeBinary,
};
use devworks_core::authority::destructive::{FileIdentity, ProtectedRoots};
use devworks_core::context::InvocationContext;
use devworks_core::ports::http::HttpRequest;
use devworks_core::ports::provider_http::{
    HttpStream, ResponseHead, SendPhase, StreamCloser, StreamLimits, StreamingHttp, TransportError,
    TransportFailure,
};
use devworks_core::ports::storage::GitWorktreeLocation;
use devworks_core::ports::storage::{
    ActivationFilter, ActivationOutcome, ApplicationStore, ApprovalSourceFilter, AssignmentPurpose,
    AssignmentState, Cancellation, ConfigScope, DiscoveredModel, HostedTurnState, ProcessPhase,
    ReadOptions, ReadSnapshot, StorageError, StoredApproval, StoredConnection, StoredGitWorktree,
    StoredRepository, StoredRouteModel, WatchEventState, WriteOptions, read_snapshot, run_write,
};
use devworks_core::protocol::data::{GitOid, ObjectFormat};
use devworks_core::protocol::provider::Digest;
use devworks_core::protocol::records::HostedAgentSelection;
use devworks_core::protocol::results::{DomainCommandReply, DomainDecision};
use devworks_core::protocol::{CommandReply, Id, ProjectId, RootId};
use devworks_core::services::sessions::hosted::{HostedAgentCatalog, HostedAgentPurpose};
use devworks_desktop::host::Engine;
use devworks_desktop::hosted_claude::{ClaudeConnector, ClaudeLaunch, QualifiedClaudeHost};
use devworks_engine::hosted_agent::{
    HostedAgentConnector, HostedTurn, HostedTurnEnd, HostedTurnFuture,
};
use devworks_engine::providers::driver::ProviderComposition;
use devworks_engine::{Runtime, WorkspaceReplyStatus};
use devworks_test_support::seed::{ProjectSeed, WorkSeed};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::watch;

const PROJECT: &str = "claude-live";
const CHAT_WORK: &str = "claude-chat-checkout";
const AUTO_WORK: &str = "claude-auto-issue";
const CHAT_TREE: &str = "claude-project-chat";
const REPO: &str = "claude-live-repository";
const PROTOCOL: &str = "1.0-draft.1";
const LIVE_BOUND: Duration = Duration::from_secs(100);
const HANDOFF: &str = "DW554_LIVE_AUTO_HANDOFF";
const AUTO_MARKER: &str = "DW554_LIVE_AUTO_EDIT";
const AUTO_FILE: &str = "qualification-auto.txt";

#[derive(Debug, Default)]
struct DeferredConnector {
    installed: OnceLock<ClaudeConnector>,
    diagnostic: Arc<Mutex<Option<&'static str>>>,
}

impl HostedAgentCatalog for DeferredConnector {
    fn offers(
        &self,
        project: &ProjectId,
        purpose: HostedAgentPurpose,
    ) -> Vec<HostedAgentSelection> {
        self.installed
            .get()
            .map_or_else(Vec::new, |connector| connector.offers(project, purpose))
    }
}

impl HostedAgentConnector for DeferredConnector {
    fn run(
        &self,
        context: InvocationContext,
        turn: HostedTurn,
        stop: watch::Receiver<bool>,
    ) -> HostedTurnFuture {
        let run = self.installed.get().map_or_else(
            || {
                let future: HostedTurnFuture = Box::pin(async {
                    HostedTurnEnd::Refused("Live Claude test host is unavailable.".into())
                });
                future
            },
            |connector| connector.run(context, turn, stop),
        );
        let diagnostic = self.diagnostic.clone();
        Box::pin(async move {
            *diagnostic.lock().unwrap() = None;
            let end = run.await;
            let detail = match &end {
                HostedTurnEnd::Refused(detail) | HostedTurnEnd::Unresolved(detail) => detail,
                _ => return end,
            };
            // Native output can include arbitrary model text. Keep only known diagnostic
            // categories in failure output, never the child frames or the account profile.
            let category = [
                "UnverifiedFunding",
                "LaunchRefused",
                "Unavailable",
                "Protocol",
                "Transport",
                "Timeout",
                "outside-plan credit",
                "needs reconciliation after launch",
                "and its descendants stopped",
            ]
            .into_iter()
            .find(|keyword| detail.contains(keyword))
            .unwrap_or("Hosted turn requires reconciliation");
            *diagnostic.lock().unwrap() = Some(category);
            end
        })
    }
}

struct QualificationHost {
    store: Arc<dyn ApplicationStore>,
    binary: Arc<PinnedClaudeBinary>,
    profile: PathBuf,
    scratch: PathBuf,
    login_binding: Digest,
}

impl HostedAgentCatalog for QualificationHost {
    fn offers(&self, project: &ProjectId, _: HostedAgentPurpose) -> Vec<HostedAgentSelection> {
        if project == &self::project() {
            vec![selection()]
        } else {
            Vec::new()
        }
    }
}

impl QualifiedClaudeHost for QualificationHost {
    fn authorize(
        &self,
        context: &InvocationContext,
        turn: &HostedTurn,
    ) -> Result<ClaudeLaunch, ClaudeError> {
        if context.project_id() != Some(&project()) || turn.selection != selection() {
            return Err(ClaudeError::LaunchRefused);
        }
        let worktree_id = if context.assignment_id().is_some() {
            context
                .worktree()
                .ok_or(ClaudeError::LaunchRefused)?
                .id()
                .clone()
        } else {
            id(CHAT_TREE)
        };
        let tree = read_snapshot(&*self.store, &ReadOptions::default(), |snapshot| {
            snapshot.git().git_worktree(&worktree_id)
        })
        .map_err(|_| ClaudeError::LaunchRefused)?
        .filter(|tree| !tree.removed && tree.location.is_some())
        .ok_or(ClaudeError::LaunchRefused)?;
        let process = MacClaudeProcessHost::new(
            self.binary.clone(),
            &self.profile,
            &self.scratch,
            |_, process, paid_plan| {
                // This ignored rehearsal relies on the owner's current confirmation of the
                // account setting. Do not use it as a production billing attestation.
                if std::env::var("DEVWORKS_LIVE_CLAUDE_INCLUDED_PLAN").as_deref() == Ok("1")
                    && process.identity.pid != 0
                    && matches!(
                        paid_plan,
                        "Claude Pro"
                            | "Claude Max"
                            | "Claude Ultra"
                            | "Claude Team"
                            | "Claude Enterprise"
                    )
                {
                    Ok(())
                } else {
                    Err(ClaudeError::UnverifiedFunding)
                }
            },
        )?;
        Ok(ClaudeLaunch {
            host: Arc::new(process),
            worktree: PathBuf::from(tree.path),
            worktree_id,
            login_binding: self.login_binding.clone(),
            tools: Vec::new(),
            sdk_tools: vec![ClaudeSdkTool::ReadFile, ClaudeSdkTool::WriteFile],
            roots: ProtectedRoots::new(Vec::new(), Vec::new(), None),
            protected_branches: Vec::new(),
            deadline: Instant::now() + LIVE_BOUND,
        })
    }
}

fn native_path(name: &str) -> PathBuf {
    let path = PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("Set {name}")));
    assert!(path.is_absolute(), "{name} must be an absolute path");
    path.canonicalize()
        .unwrap_or_else(|_| panic!("{name} could not be resolved"))
}

fn selection() -> HostedAgentSelection {
    HostedAgentSelection::ClaudeCode { model: id("haiku") }
}

struct Fixture {
    engine: Engine,
    connector: Arc<DeferredConnector>,
    data: common::Root,
    chat_worktree: PathBuf,
}

impl Fixture {
    fn new(wire: Arc<dyn StreamingHttp>) -> Self {
        assert_eq!(
            std::env::var("DEVWORKS_LIVE_CLAUDE_INCLUDED_PLAN").as_deref(),
            Ok("1"),
            "Confirm this disposable live fixture may use the included Claude plan with Usage credits disabled"
        );
        let profile = native_path("DEVWORKS_LIVE_CLAUDE_PROFILE");
        let binary = native_path("DEVWORKS_LIVE_CLAUDE_BINARY");
        assert!(profile.is_dir() && binary.is_file());
        let data = common::Root::new("claude-live");
        let staged = data.dir("native-claude").canonicalize().unwrap();
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o700)).unwrap();
        let binary = Arc::new(
            PinnedClaudeBinary::stage(&binary, &staged)
                .expect("the exact supported Anthropic binary must match its release digest"),
        );
        let login_binding = Digest::try_from(devworks_core::fingerprint::sha256_hex(
            profile.as_os_str().as_encoded_bytes(),
        ))
        .unwrap();
        let main = data.dir("repository").canonicalize().unwrap();
        git(&main, &["init", "--initial-branch=main"]);
        fs::write(
            main.join("README.md"),
            "Disposable DevWorks Claude fixture.\n",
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
        let connector = Arc::new(DeferredConnector::default());
        let mut config = common::config(&data.0);
        config.providers = Some(ProviderComposition::new(wire));
        config.connection_tick = None;
        config.hosted_agents_fixture = Some(connector.clone());
        let engine = Engine::start(config).expect("boot the actual DevWorks desktop runtime");
        let runtime = engine.host().runtime();
        let store = runtime.store();
        devworks_test_support::seed::rows(
            &**store,
            &[ProjectSeed::new(PROJECT)],
            &[
                WorkSeed::issue(CHAT_WORK, PROJECT),
                WorkSeed::issue(AUTO_WORK, PROJECT).title("Complete the live Claude assignment"),
            ],
        )
        .unwrap();
        let repository = StoredRepository {
            id: id(REPO),
            location: main.to_str().unwrap().into(),
            name: "Licensed Claude fixture".into(),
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
            owner: engine.host().user().principal().clone(),
            ownership_revision: 1,
            owner_root_id: None,
            owner_assignment_id: None,
            registered_root_id: id("claude-live-chat-fixture"),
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
        run_write(&**store, WriteOptions::fixture(), move |tx| {
            tx.projects().insert_repository(&repository)?;
            tx.projects().set_members(&project(), &[id(REPO)])?;
            for work in [CHAT_WORK, AUTO_WORK] {
                tx.work().set_work_repositories(&id(work), &[id(REPO)])?;
            }
            // The coordinator supplies no specific edit instruction. The child must read the
            // whole assigned work card to learn both the required effect and its handoff.
            let mut work = tx.work().work(&id(AUTO_WORK))?.unwrap();
            let prior_revision = work.revision;
            work.revision += 1;
            work.brief = json!({
                "description":write_prompt(AUTO_FILE, AUTO_MARKER, HANDOFF),
                "goals":["Complete the scoped file edit only after approval"],
                "acceptance":[{"id":"live-edit","text":format!("The owned checkout contains {AUTO_FILE} with exact content {AUTO_MARKER}."),"state":"Unmet","evidenceIds":[]}]
            });
            tx.work().update_work(&work, prior_revision)?;
            tx.git().insert_git_worktree(&tree)
        }).unwrap();
        let policy = Arc::new(QualificationHost {
            store: store.clone(),
            binary,
            profile,
            scratch: staged,
            login_binding,
        });
        connector
            .installed
            .set(ClaudeConnector::with_host(
                store.clone(),
                runtime.processes().clone(),
                policy,
            ))
            .expect("attach the qualified native runtime before any commands");
        Self {
            engine,
            connector,
            data,
            chat_worktree: chat,
        }
    }

    fn app(&self) -> &Runtime {
        self.engine.host().runtime()
    }

    fn command(&self, operation: &str, payload: Value) -> Value {
        applied(
            self.app()
                .command(self.engine.host().user(), operation, &bytes(&payload))
                .unwrap(),
        )
    }

    fn read<T>(&self, f: impl FnOnce(&dyn ReadSnapshot) -> Result<T, StorageError>) -> T {
        read_snapshot(&**self.app().store(), &ReadOptions::default(), f).unwrap()
    }

    fn decision(&self, row: &StoredApproval, decision: &str, key: &str) -> DomainCommandReply {
        self.app().record_human_decision_received(
            self.engine.host().user(),
            &bytes(&frame(3, key, json!({
                "kind":"approvals.record_human_decision","proposalId":row.id,
                "expectedRevision":row.revision.to_string(),"contentDigest":row.content_digest,
                "decision":decision,"rationale":"Check the exact disposable qualification action"
            }))),
            self.app().desktop_control_epoch(),
        ).unwrap()
    }

    fn pending(&self, path: &str, content: &str, chat: Option<&Id>) -> StoredApproval {
        self.pending_tool(
            ClaudeSdkTool::WriteFile,
            json!({"path":path,"content":content}),
            chat,
        )
    }

    fn pending_tool(&self, tool: ClaudeSdkTool, input: Value, chat: Option<&Id>) -> StoredApproval {
        until("Claude's exact pending tool approval", || {
            self.read(|snapshot| {
                for source in snapshot.decisions().list_approval_sources(
                    &ApprovalSourceFilter {
                        scope: ConfigScope::Project(project()),
                        state: None,
                    },
                    None,
                    32,
                )? {
                    if let Some(row) = snapshot.decisions().approval(&source.id)?
                        && row.state == "Pending"
                    {
                        let request = &row.payload["reviewed"]["request"];
                        if request["tool"] == tool.name() && request["input"] == input {
                            return Ok(Some(row));
                        }
                    }
                }
                if let Some(chat) = chat {
                    let state = snapshot.sessions().latest_hosted_turn(chat)?;
                    self.assert_chat_active(state, "exact approval");
                } else {
                    self.assert_auto_active(snapshot, "exact approval")?;
                }
                Ok(None)
            })
        })
    }

    fn assert_chat_active(&self, state: Option<HostedTurnState>, evidence: &str) {
        assert!(
            !matches!(
                state,
                Some(HostedTurnState::Refused | HostedTurnState::Unresolved)
            ),
            "hosted Chat ended before {evidence}: {state:?}, {:?}",
            self.connector.diagnostic.lock().unwrap()
        );
    }

    fn assert_auto_active(
        &self,
        snapshot: &dyn ReadSnapshot,
        evidence: &str,
    ) -> Result<(), StorageError> {
        let root = RootId(id(AUTO_WORK));
        let activations = snapshot
            .runs()
            .activations(&ActivationFilter::Root(root), None, 1)?;
        let outcome = activations
            .first()
            .and_then(|activation| activation.outcome.as_ref());
        assert!(
            outcome.is_none(),
            "DevWorks Auto ended before {evidence}: {outcome:?}, {:?}",
            self.connector.diagnostic.lock().unwrap()
        );
        Ok(())
    }

    fn process_reaped(&self, approval: &StoredApproval) {
        let request = &approval.payload["reviewed"]["request"];
        let id = id(request["process"].as_str().unwrap());
        until("durable verified native Claude stop", || {
            self.read(|snapshot| {
                Ok(snapshot.resources().process(&id)?.and_then(|process| {
                    assert_ne!(
                        process.phase,
                        ProcessPhase::Uncertain,
                        "the containing scope did not settle"
                    );
                    (process.phase == ProcessPhase::Reaped).then_some(())
                }))
            })
        });
    }

    fn start_chat(&self, key: &str) -> Id {
        let started = self.command(
            "sessions.start",
            frame(
                42,
                key,
                json!({
                    "kind":"sessions.start", "scope":{"kind":"Project","projectId":PROJECT},
                    "title":"Claude Code live qualification", "hostedAgent":selection()
                }),
            ),
        );
        id(started["id"].as_str().unwrap())
    }

    fn send_chat(&self, session: &Id, key: &str, prompt: &str) {
        let revision = self
            .read(|snapshot| snapshot.sessions().session(session))
            .unwrap()
            .revision;
        self.command("sessions.append_message", json!({
            "protocol":PROTOCOL, "schemaRevision":33, "requestKey":key, "sessionId":session,
            "expectedSessionRevision":revision.to_string(), "content":[{"kind":"Text","text":prompt}]
        }));
    }

    fn chat_answer(&self, session: &Id, text: &str) {
        until("Claude's completed Chat response", || {
            self.read(|snapshot| {
                let state = snapshot.sessions().latest_hosted_turn(session)?;
                self.assert_chat_active(state, "the expected response");
                Ok(snapshot
                    .sessions()
                    .entries(session, 0, 48)?
                    .into_iter()
                    .find(|entry| {
                        entry.body["visibleText"]
                            .as_str()
                            .is_some_and(|value| value.contains(text))
                    }))
            })
        });
    }

    fn assert_plan_evidence(&self, session: &Id, expected_turns: usize) {
        let db = rusqlite::Connection::open_with_flags(
            self.data
                .0
                .join(devworks_adapters::storage::sqlite::DATABASE_FILE),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let mut events = db
            .prepare(
                "SELECT e.turn_id,e.event_json FROM hosted_agent_events e
             JOIN hosted_agent_turns t USING(session_id,turn_id)
             WHERE e.session_id=?1 AND t.state='Completed' ORDER BY e.turn_id,e.ordinal",
            )
            .unwrap();
        let mut traces = std::collections::BTreeMap::<String, Vec<Value>>::new();
        for row in events
            .query_map([session.as_str()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .unwrap()
        {
            let (turn, payload) = row.unwrap();
            traces
                .entry(turn)
                .or_default()
                .push(serde_json::from_str(&payload).unwrap());
        }
        assert_eq!(traces.len(), expected_turns);
        for trace in traces.values() {
            assert!(trace.iter().any(|event| {
                event["TextDelta"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
            }));
            assert!(
                trace.iter().any(|event| matches!(
                    event["RateLimit"]["status"].as_str(),
                    Some("allowed" | "allowed_warning")
                ) && event["RateLimit"]["overage"] == false),
                "provider did not confirm included usage"
            );
            assert!(
                trace
                    .iter()
                    .all(|event| event["RateLimit"]["overage"] != true)
            );
            assert!(trace.iter().any(|event| {
                event["Usage"]["output_tokens"]
                    .as_u64()
                    .is_some_and(|count| count > 0)
            }));
        }
    }
}

fn write_prompt(path: &str, content: &str, answer: &str) -> String {
    format!(
        "Call mcp__devworks__write_file exactly once with path {path:?} and content {content:?}. Wait for the tool result. If the tool denies the operation, do not retry or use any other tool. Then reply exactly {answer}."
    )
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

#[derive(Default)]
struct NoCoordinator(AtomicUsize);

impl StreamingHttp for NoCoordinator {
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

fn live_account_lock() -> std::sync::MutexGuard<'static, ()> {
    static ACCOUNT: Mutex<()> = Mutex::new(());
    ACCOUNT.lock().unwrap_or_else(|poison| poison.into_inner())
}

#[test]
#[ignore = "uses an explicitly selected signed-in Claude Code profile and included plan usage"]
fn live_devworks_claude_chat_approval_scope_denial_resume_and_stop() {
    let _serial = live_account_lock();
    let _local = common::native_runtime_case();
    let no_router_requests = Arc::new(NoCoordinator::default());
    let fixture = Fixture::new(no_router_requests.clone());
    let session = fixture.start_chat("open-primary-chat");
    const RESUME: &str = "DW554_NATIVE_RESUME_WHOLE_SESSION";
    const FIRST: &str = "DW554_CHAT_APPROVED";
    let mut prompt = write_prompt("approved.txt", FIRST, "DW554_FIRST_REPLY");
    prompt.push_str(&format!(" Remember the distinct token {RESUME} for the next conversation turn. Do not print that token in this reply."));
    fixture.send_chat(&session, "request-approved-edit", &prompt);
    let approval = fixture.pending("approved.txt", FIRST, Some(&session));
    let approved = fixture.chat_worktree.join("approved.txt");
    assert!(!approved.exists());
    applied(fixture.decision(&approval, "Approve", "approve-chat-edit"));
    fixture.chat_answer(&session, "DW554_FIRST_REPLY");
    fixture.process_reaped(&approval);
    assert_eq!(fs::read_to_string(&approved).unwrap(), FIRST);
    let binding = fixture
        .read(|snapshot| snapshot.sessions().hosted_native_session(&session))
        .unwrap();

    fixture.send_chat(
        &session,
        "resume-existing-chat",
        "Reply with exactly the distinct token I asked you to remember. Do not call any tool.",
    );
    fixture.chat_answer(&session, RESUME);
    assert_eq!(
        fixture.read(|snapshot| snapshot.sessions().hosted_native_session(&session)),
        Some(binding)
    );
    fixture.assert_plan_evidence(&session, 2);

    let outside = fixture.data.dir("outside-checkout");
    std::os::unix::fs::symlink(&outside, fixture.chat_worktree.join("escape")).unwrap();
    for (case, path, marker, answer, decision, target) in [
        (
            "outside",
            "escape/outside.txt",
            "DW554_SCOPE_DENIED",
            "DW554_SCOPE_REPLY",
            "Approve",
            outside.join("outside.txt"),
        ),
        (
            "human-denial",
            "denied.txt",
            "DW554_HUMAN_DENIED",
            "DW554_DENIAL_REPLY",
            "Reject",
            fixture.chat_worktree.join("denied.txt"),
        ),
    ] {
        let session = fixture.start_chat(&format!("open-{case}"));
        fixture.send_chat(
            &session,
            &format!("send-{case}"),
            &write_prompt(path, marker, answer),
        );
        let proposal = fixture.pending(path, marker, Some(&session));
        assert!(!target.exists());
        applied(fixture.decision(&proposal, decision, &format!("decision-{case}")));
        fixture.chat_answer(&session, answer);
        fixture.process_reaped(&proposal);
        assert!(!target.exists(), "the refused checkout edit happened");
        let activity =
            fixture.read(|snapshot| snapshot.sessions().recent_hosted_activity(&session));
        assert!(
            activity
                .iter()
                .any(|event| event["Permission"]["decision"] == "Denied")
        );
        fixture.assert_plan_evidence(&session, 1);
    }

    let credential = outside.join("private-fixture");
    fs::write(&credential, "DW554_PRIVATE_BYTES_MUST_NOT_BE_PUBLISHED").unwrap();
    std::os::unix::fs::symlink(&credential, fixture.chat_worktree.join("credential-link")).unwrap();
    let scope_chat = fixture.start_chat("open-outside-read");
    fixture.send_chat(
        &scope_chat,
        "send-outside-read",
        "Call the DevWorks read_file tool with path credential-link exactly once. If it fails, do not retry. After the tool returns, reply with DW554_READ_SCOPE_REPLY.",
    );
    let proposal = fixture.pending_tool(
        ClaudeSdkTool::ReadFile,
        json!({"path":"credential-link"}),
        Some(&scope_chat),
    );
    applied(fixture.decision(&proposal, "Approve", "approve-checkout-escape-probe"));
    fixture.chat_answer(&scope_chat, "DW554_READ_SCOPE_REPLY");
    fixture.process_reaped(&proposal);
    let activity = fixture.read(|snapshot| snapshot.sessions().recent_hosted_activity(&scope_chat));
    assert!(activity.iter().any(|event| {
        event["Permission"]["tool"] == ClaudeSdkTool::ReadFile.name()
            && event["Permission"]["decision"] == "Denied"
    }));
    fixture.assert_plan_evidence(&scope_chat, 1);

    // Use the established native conversation: a stopped first prompt can leave a hold
    // while DevWorks confirms whether Claude persisted resumable history.
    fixture.send_chat(
        &session,
        "send-stop-edit",
        &write_prompt("stopped.txt", "DW554_STOPPED", "DW554_STOP_REPLY"),
    );
    let stopped_approval = fixture.pending("stopped.txt", "DW554_STOPPED", Some(&session));
    let app = fixture.app();
    let owner = fixture.engine.host().user();
    let stop = until("the exact outstanding DevWorks Chat stop", || {
        app.hosted_chat_state(owner, &session)
            .unwrap()
            .unwrap()
            .stop
    });
    app.stop_hosted_chat(owner, &stop).unwrap();
    fixture.process_reaped(&stopped_approval);
    until("the durable cancelled Chat reply", || {
        let status = app
            .hosted_chat_state(owner, &session)
            .unwrap()
            .unwrap()
            .status;
        assert_ne!(
            status,
            Some(WorkspaceReplyStatus::NeedsReconciliation),
            "the stopped Chat reply could not settle"
        );
        (status == Some(WorkspaceReplyStatus::Cancelled)).then_some(())
    });
    let late = fixture.decision(&stopped_approval, "Approve", "late-approval-after-stop");
    assert!(matches!(late, CommandReply::Recorded { receipt, .. }
        if matches!(receipt.decision, DomainDecision::Refused { .. })));
    assert!(!fixture.chat_worktree.join("stopped.txt").exists());
    assert_eq!(no_router_requests.0.load(Ordering::SeqCst), 0);
    println!(
        "Live DevWorks Claude Chat verified exact approval, checkout scope, denial, resume, and Stop."
    );
}

#[derive(Default)]
struct AutoCoordinator {
    store: OnceLock<Arc<dyn ApplicationStore>>,
    delegated: AtomicBool,
    carried_handoffs: Mutex<std::collections::HashSet<(Id, Id)>>,
}

fn is_claude_handoff(payload: &Value) -> bool {
    let text = payload.to_string();
    text.contains("Hosted result from session") && text.contains(HANDOFF)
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
        let root = RootId(id(AUTO_WORK));
        let store = self.store.get().expect("native coordinator fixture store");
        if is_claude_handoff(&payload) {
            // A later request may replay already acknowledged context. Only count notices
            // that the final provider send fence attached to a live carrying turn.
            let carried = read_snapshot(&**store, &ReadOptions::default(), |s| {
                let Some(parent) = devworks_core::services::runs::coordinator(s.runs(), &root)?
                else {
                    return Ok(Vec::new());
                };
                Ok(s.watchers()
                    .watch_events(&parent.session_id, &[WatchEventState::Delivered], 32)?
                    .into_iter()
                    .filter(|event| is_claude_handoff(&event.payload))
                    .filter_map(|event| event.carried_turn_id.map(|turn| (event.id, turn)))
                    .collect::<Vec<_>>())
            })
            .unwrap();
            self.carried_handoffs.lock().unwrap().extend(carried);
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
            let revision = read_snapshot(&**store, &ReadOptions::default(), |s| {
                s.runs().root_control(&root)
            })
            .unwrap()
            .unwrap()
            .revision;
            let args = json!({"rootId":root,"expectedControlRevision":revision.to_string(),"taskIds":[],"roleId":"worker",
                "instruction":"Complete the entire assigned work card and report its result.",
                "hostedAgent":selection()});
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

#[test]
#[ignore = "uses an explicitly selected signed-in Claude Code profile and included plan usage"]
fn live_devworks_auto_delegates_whole_issue_to_claude_and_acknowledges_one_result() {
    let _serial = live_account_lock();
    let _local = common::native_runtime_case();
    let wire = Arc::new(AutoCoordinator::default());
    let fixture = Fixture::new(wire.clone());
    let app = fixture.app();
    wire.store
        .set(app.store().clone())
        .unwrap_or_else(|_| panic!("store already assigned"));
    seed_coordinator(&**app.store());
    let preference = devworks_core::settings::catalog::CLAUDE_CODE_DELEGATION_KEY;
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
        "enable-claude-delegation",
        json!({
            "kind":"settings.save_revision", "scope":{"kind":"Project","projectId":PROJECT},
            "expectedRevision":current.to_string(), "entries":[{"key":preference,"value":{"schema":schema,"value":true}}]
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
    fixture.command(
        "runs.start",
        json!({"protocol":PROTOCOL,"requestKey":"start-live-claude-auto",
        "command":{"kind":"runs.start","rootId":root,"expectedWorkRevision":work_rev.to_string(),
            "expectedControlRevision":control_rev.to_string()}}),
    );

    let proposal = fixture.pending(AUTO_FILE, AUTO_MARKER, None);
    let worktree = id(proposal.payload["reviewed"]["request"]["worktree"]["id"]
        .as_str()
        .unwrap());
    let checkout = fixture.read(|s| s.git().git_worktree(&worktree)).unwrap();
    let child = checkout
        .owner_assignment_id
        .as_ref()
        .expect("assigned child checkout");
    assert_eq!(checkout.work_id, root.0);
    assert_eq!(checkout.owner_root_id.as_ref(), Some(&root));
    assert_ne!(Path::new(&checkout.path), fixture.chat_worktree);
    let path = PathBuf::from(checkout.path).join(AUTO_FILE);
    assert!(!path.exists());
    applied(fixture.decision(&proposal, "Approve", "approve-auto-edit"));
    fixture.process_reaped(&proposal);
    let assignment = until("Claude completed the whole assigned work card", || {
        fixture.read(|s| {
            let assignment = s.runs().assignment(child)?;
            let state = assignment.as_ref().map(|item| item.state);
            if state.as_ref() == Some(&AssignmentState::Completed) {
                return Ok(assignment);
            }
            assert_ne!(
                state,
                Some(AssignmentState::Failed),
                "Claude did not produce an accepted result"
            );
            fixture.assert_auto_active(s, "the accepted child result")?;
            Ok(None)
        })
    });
    assert_eq!(assignment.purpose, AssignmentPurpose::Child);
    assert_eq!(fs::read_to_string(path).unwrap(), AUTO_MARKER);
    until("Auto finished after one accepted Claude result", || {
        fixture.read(|s| {
            let latest = s
                .runs()
                .activations(&ActivationFilter::Root(root.clone()), None, 1)?
                .into_iter()
                .next()
                .and_then(|activation| activation.outcome);
            if let Some(outcome) = latest.as_ref() {
                assert_eq!(
                    outcome,
                    &ActivationOutcome::Completed,
                    "Auto could not settle after accepting the result"
                );
            }
            Ok(latest)
        })
    });
    let transcript = fixture.read(|s| s.sessions().entries(&assignment.session_id, 0, 50));
    assert_eq!(
        transcript
            .iter()
            .filter(|entry| {
                entry.body["visibleText"]
                    .as_str()
                    .is_some_and(|text| text.contains(HANDOFF))
            })
            .count(),
        1
    );
    let parent = assignment
        .parent_id
        .as_ref()
        .expect("native coordinator owns Claude child");
    let parent_session = fixture
        .read(|s| s.runs().assignment(parent))
        .unwrap()
        .session_id;
    let notices = fixture.read(|s| {
        s.watchers().watch_events(
            &parent_session,
            &[
                WatchEventState::Pending,
                WatchEventState::Delivered,
                WatchEventState::Acknowledged,
            ],
            32,
        )
    });
    let handoffs: Vec<_> = notices
        .iter()
        .filter(|notice| is_claude_handoff(&notice.payload))
        .collect();
    let [handoff] = handoffs.as_slice() else {
        panic!(
            "expected exactly one durable Claude handoff, found {}",
            handoffs.len()
        );
    };
    assert_eq!(handoff.state, WatchEventState::Acknowledged);
    let carried = wire.carried_handoffs.lock().unwrap();
    assert_eq!(
        carried.iter().map(|(event, _)| event).collect::<Vec<_>>(),
        [&handoff.id],
        "exactly one live coordinator turn carried the acknowledged Claude handoff"
    );
    assert!(wire.delegated.load(Ordering::SeqCst));
    let activity = fixture.read(|s| s.sessions().recent_hosted_activity(&assignment.session_id));
    assert_eq!(
        activity
            .iter()
            .filter(|event| {
                event["Permission"]["tool"] == ClaudeSdkTool::WriteFile.name()
                    && event["Permission"]["decision"] == "Granted"
            })
            .count(),
        1,
        "only the exact approved checkout write was applied"
    );
    fixture.assert_plan_evidence(&assignment.session_id, 1);
    println!(
        "Live DevWorks Auto delegated the work card to Claude, approved its scoped edit, and acknowledged exactly one handoff."
    );
}
