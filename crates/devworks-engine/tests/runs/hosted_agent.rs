use super::*;
use devworks_core::protocol::Counter;
use devworks_core::protocol::records::HostedAgentSelection;
use devworks_core::services::sessions::hosted::{HostedAgentCatalog, HostedAgentPurpose};
use devworks_engine::hosted_agent::{
    HostedAgentConnector, HostedEvent, HostedTurn, HostedTurnEnd, HostedTurnFuture,
};

#[derive(Debug)]
struct Call {
    session: String,
    message: String,
    resumed: bool,
    retained_native_session: Option<String>,
    delegated: bool,
    owned_checkout: Option<Id>,
    chat_worktree: Option<Id>,
    prompt: String,
}

#[derive(Debug, Default)]
struct ScriptedAgent {
    calls: Mutex<Vec<Call>>,
    antigravity: bool,
    second_checkout_qualified: std::sync::atomic::AtomicBool,
    lose_process: bool,
    interrupt_before_prompt: bool,
    refuse_child: bool,
    finish_child: Option<Arc<tokio::sync::Notify>>,
}
impl ScriptedAgent {
    fn selection(&self, purpose: HostedAgentPurpose, chat_worktree: &str) -> HostedAgentSelection {
        if self.antigravity {
            HostedAgentSelection::Antigravity {
                model: id("fixture-gemini"),
                thinking: Some(id("high")),
                worktree: (purpose == HostedAgentPurpose::Chat).then(|| id(chat_worktree)),
                worktree_revision: (purpose == HostedAgentPurpose::Chat)
                    .then(|| Revision::new(1).unwrap()),
            }
        } else {
            HostedAgentSelection::ClaudeCode {
                model: id("fixture-claude"),
                worktree: (purpose == HostedAgentPurpose::Chat).then(|| id(chat_worktree)),
                worktree_revision: (purpose == HostedAgentPurpose::Chat)
                    .then(|| Revision::new(1).unwrap()),
            }
        }
    }
}

impl HostedAgentCatalog for ScriptedAgent {
    fn offers(
        &self,
        project: &ProjectId,
        purpose: HostedAgentPurpose,
    ) -> Vec<HostedAgentSelection> {
        if project.0.as_str() != "project-a" {
            return Vec::new();
        }
        let mut offers = vec![self.selection(purpose, "checkout-a")];
        if self.antigravity
            && purpose == HostedAgentPurpose::Chat
            && self.second_checkout_qualified.load(Ordering::SeqCst)
        {
            offers.push(self.selection(purpose, "checkout-b"));
        }
        offers
    }

    fn can_continue(
        &self,
        project: &ProjectId,
        _session: &Id,
        retained: &devworks_core::ports::storage::StoredHostedNativeSession,
    ) -> bool {
        self.antigravity
            && project.0.as_str() == "project-a"
            && retained.session_id == "agy-assigned-fixture-id"
    }
}
impl HostedAgentConnector for ScriptedAgent {
    fn run(
        &self,
        ctx: InvocationContext,
        turn: HostedTurn,
        _: tokio::sync::watch::Receiver<bool>,
    ) -> HostedTurnFuture {
        assert_eq!(ctx.project_id(), Some(&ProjectId(id("project-a"))));
        self.calls.lock().unwrap().push(Call {
            session: turn.native_session_id,
            message: turn.native_message_id,
            resumed: turn.resume,
            retained_native_session: turn
                .retained_native_session
                .as_ref()
                .map(|n| n.session_id.clone()),
            delegated: ctx.assignment_id().is_some(),
            owned_checkout: ctx.worktree().map(|tree| tree.id().clone()),
            chat_worktree: turn
                .selection
                .chat_checkout()
                .map(|(checkout, _)| checkout.clone()),
            prompt: turn.prompt,
        });
        let finish_child = self.finish_child.clone();
        let antigravity = self.antigravity;
        let lose_process = self.lose_process;
        let interrupt_before_prompt = self.interrupt_before_prompt;
        let refuse_child = self.refuse_child;
        Box::pin(async move {
            if interrupt_before_prompt {
                return HostedTurnEnd::Interrupted("Verified stop before prompt admission.".into());
            }
            if refuse_child {
                if let Some(finish) = finish_child {
                    finish.notified().await;
                }
                return HostedTurnEnd::Refused(REFUSAL.into());
            }
            if antigravity {
                let binding = json!({"fixture":"same host scope"});
                turn.events
                    .bind_native_session("agy-assigned-fixture-id", binding.clone())
                    .await
                    .unwrap();
                assert!(matches!(
                    turn.events
                        .bind_native_session("different-remote-session", binding)
                        .await,
                    Err(StorageError::ScopeDenied)
                ));
            }
            turn.events
                .record(HostedEvent::TextDelta("Scoped reply".into()))
                .await
                .unwrap();
            if lose_process {
                return HostedTurnEnd::Unresolved("Native process outcome is unknown.".into());
            }
            if ctx.assignment_id().is_some() {
                if let Some(finish) = finish_child {
                    finish.notified().await;
                }
                HostedTurnEnd::Completed("The scoped assignment is verified.".into())
            } else {
                HostedTurnEnd::Completed("Scoped reply".into())
            }
        })
    }
}

#[test]
fn hosted_agent_project_chat_uses_saved_inputs_and_resumes_without_duplicate_dispatch() {
    verify_saved_chat(false);
}

#[test]
fn hosted_agent_antigravity_keeps_its_opaque_native_session_across_chat_turns() {
    verify_saved_chat(true);
}

fn verify_saved_chat(antigravity: bool) {
    let _case = native_runtime_case();
    let f = Fx::new();
    let agent = Arc::new(ScriptedAgent {
        antigravity,
        ..Default::default()
    });
    let mut ports =
        workspace_reply::workspace_ports(&f, Arc::new(AgentWire(Arc::new(AtomicUsize::new(0)))));
    ports.config.providers = None;
    ports.config.hosted_agents = Some(agent.clone());
    runtime().block_on(async {
        let app = boot(ports).await.unwrap();
        let start = |project: &str| {
            json!({"mode":"Command","protocol":PROTOCOL,"schemaRevision":if antigravity {42} else {43},
            "requestKey":format!("open-{project}"),"body":{"kind":"sessions.start","scope":{"kind":"Project","projectId":project},"title":"Hosted project chat",
            "hostedAgent":agent.selection(HostedAgentPurpose::Chat, "checkout-a")}})
        };
        let rejected = app.command(&f.user, "sessions.start", start("project-b").to_string().as_bytes()).unwrap();
        assert!(matches!(rejected,CommandReply::Recorded{receipt,..} if matches!(receipt.decision,DomainDecision::Refused{ref fault} if fault.code==DomainErrorCode::UnsupportedCapability)));
        let session = applied(&app.command(&f.user, "sessions.start", start("project-a").to_string().as_bytes()).unwrap());
        let session = id(session["id"].as_str().unwrap());
        agent.second_checkout_qualified.store(true, Ordering::SeqCst);
        if antigravity {
            assert_eq!(
                agent.offers(&ProjectId(id("project-a")), HostedAgentPurpose::Chat).len(),
                2
            );
        }
        for (n, text) in ["First question", "Second question"].into_iter().enumerate() {
            let revision = read(&*f.store, |r| r.sessions().session(&session)).unwrap().revision;
            let message = json!({"protocol":PROTOCOL,"schemaRevision":33,"requestKey":format!("hosted-chat-{n}"),"sessionId":session,
              "expectedSessionRevision":revision.to_string(),"content":[{"kind":"Text","text":text}]})
            .to_string();
            applied(&app.command(&f.user, "sessions.append_message", message.as_bytes()).unwrap());
            workspace_reply::wait_for_replies(&f, n + 1).await;
            assert!(replayed(&app.command(&f.user, "sessions.append_message", message.as_bytes()).unwrap()));
        }
        let entries = read(&*f.store, |r| r.sessions().entries(&session, 0, 20));
        assert_eq!(entries.iter().filter(|e| e.body["visibleText"] == "Scoped reply").count(), 2);
        {
            let calls = agent.calls.lock().unwrap();
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0].session, calls[1].session);
            assert_ne!(calls[0].message, calls[1].message);
            assert!(!calls[0].resumed && calls[1].resumed);
            assert!(calls[0].retained_native_session.is_none());
            assert_eq!(
                calls[1].retained_native_session.as_deref(),
                antigravity.then_some("agy-assigned-fixture-id")
            );
            assert!(!calls[0].delegated && !calls[1].delegated);
            for call in &*calls {
                assert_eq!(call.chat_worktree, Some(id("checkout-a")));
            }
            assert_eq!(calls[0].prompt, "First question");
            assert_eq!(calls[1].prompt, "Second question");
        }
        // The normal desktop human ingress has no explicit project lineage. The exact
        // recorded session still owns its reply operations, attempts, and native evidence.
        let project_a = ProjectId(id("project-a"));
        let project_b = ProjectId(id("project-b"));
        let plan = read(&*f.store, |r| r.projects().purge_planning(&project_a)).unwrap();
        let other = read(&*f.store, |r| r.projects().purge_planning(&project_b)).unwrap();
        use devworks_core::ports::storage::ProjectPurgeRowAction::{Delete, Scrub};
        // The compacted receipt keeps its operation id for replay. The operation header
        // is scrubbed; its attempts and the native evidence are deleted.
        for (table, action) in [("hosted_agent_turns", Delete), ("hosted_agent_events", Delete),
            ("operations", Scrub), ("operation_attempts", Delete)] {
            let owned: Vec<_> = plan.rows.iter().filter(|r| r.table == table && r.action == action).collect();
            assert_eq!(owned.len(), 2, "project A's {table}");
            assert!(other.rows.iter().all(|r| r.table != table || !owned.iter().any(|owner| owner.key_digest == r.key_digest)), "project B acquired {table}");
        }
        let db = rusqlite::Connection::open(f.h.root.join("workspace.sqlite")).unwrap();
        let mut receipts = db.prepare("SELECT json_array(actor_id,scope_key,idempotency_key)
             FROM command_receipts WHERE command_kind='sessions.append_message'
               AND operation_id IN(SELECT id FROM operations WHERE capability='workspace.reply'
               AND json_extract(payload_json,'$.sessionId')=?1)").unwrap();
        let receipt_keys = receipts.query_map([session.as_str()], |row| row.get::<_, String>(0))
            .unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(receipt_keys.len(), 2);
        for key in receipt_keys {
            let digest = devworks_core::fingerprint::sha256_hex(key.as_bytes());
            assert!(plan.rows.iter().any(|row| row.table == "command_receipts"
                && row.key_digest == digest && row.action == Scrub));
            assert!(other.rows.iter().all(|row| row.key_digest != digest));
        }
        app.shutdown().await;
    });
}

#[test]
fn hosted_agent_unknown_process_outcome_preserves_evidence_and_blocks_another_prompt() {
    verify_first_turn_hold(true);
}

#[test]
fn hosted_agent_first_interruption_does_not_establish_native_resume_history() {
    verify_first_turn_hold(false);
}

fn verify_first_turn_hold(process_lost: bool) {
    let _case = native_runtime_case();
    let f = Fx::new();
    let agent = Arc::new(ScriptedAgent {
        lose_process: process_lost,
        interrupt_before_prompt: !process_lost,
        ..Default::default()
    });
    let mut ports =
        workspace_reply::workspace_ports(&f, Arc::new(AgentWire(Arc::new(AtomicUsize::new(0)))));
    ports.config.providers = None;
    ports.config.hosted_agents = Some(agent.clone());
    runtime().block_on(async {
        let app = boot(ports).await.unwrap();
        let open = json!({"mode":"Command","protocol":PROTOCOL,"schemaRevision":43,"requestKey":"uncertain-host","body":{"kind":"sessions.start","scope":{"kind":"Project","projectId":"project-a"},"title":"Hosted","hostedAgent":agent.selection(HostedAgentPurpose::Chat, "checkout-a")}});
        let session = applied(&app.command(&f.user, "sessions.start", open.to_string().as_bytes()).unwrap());
        let session = id(session["id"].as_str().unwrap());
        let message = |key: &str, revision: i64| json!({"protocol":PROTOCOL,"schemaRevision":33,"requestKey":key,"sessionId":session,"expectedSessionRevision":revision.to_string(),"content":[{"kind":"Text","text":"Inspect the task"}]}).to_string();
        applied(&app.command(&f.user, "sessions.append_message", message("lost", 1).as_bytes()).unwrap());
        within("hosted process hold", async {
            while app.workspace_reply_status(&f.user, &session).unwrap() != Some(devworks_engine::WorkspaceReplyStatus::NeedsReconciliation) {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await;
        let revision = read(&*f.store, |r| r.sessions().session(&session)).unwrap().revision;
        let retry = app.command(&f.user, "sessions.append_message", message("second", revision).as_bytes()).unwrap();
        assert!(matches!(retry,CommandReply::Recorded{receipt,..} if matches!(receipt.decision,DomainDecision::Refused{ref fault} if fault.code==DomainErrorCode::Conflict)));
        let db = rusqlite::Connection::open(f.h.root.join("workspace.sqlite")).unwrap();
        let evidence: (String, i64) = db
            .query_row("SELECT state,(SELECT COUNT(*) FROM hosted_agent_events e WHERE e.session_id=t.session_id AND e.turn_id=t.turn_id) FROM hosted_agent_turns t WHERE session_id=?1", [session.as_str()], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(evidence, ("Unresolved".into(), 1));
        assert!(!read(&*f.store, |r| r.sessions().hosted_session_has_history(&session)));
        let event: String = db.query_row("SELECT event_json FROM hosted_agent_events WHERE session_id=?1", [session.as_str()], |row| row.get(0)).unwrap();
        let event: Value = serde_json::from_str(&event).unwrap();
        if process_lost {
            assert_eq!(event["TextDelta"], "Scoped reply");
        } else {
            assert_eq!(event["NativeStopVerified"], true);
        }
        assert_eq!(agent.calls.lock().unwrap().len(), 1);
        app.shutdown().await;
    });
}

/// A native Auto coordinator emits the regular selected agents.delegate tool and consumes
/// its child watcher. The controlled connector only replaces the external runtime.
struct DelegatingWire {
    store: Arc<dyn ApplicationStore>,
    auto: auto_routing::AutoWire,
    selection: HostedAgentSelection,
    delegated: std::sync::atomic::AtomicBool,
    resumed: std::sync::atomic::AtomicBool,
}
impl StreamingHttp for DelegatingWire {
    fn open(
        &self,
        request: &HttpRequest,
        limits: &StreamLimits,
        cancel: &Cancellation,
    ) -> Result<Box<dyn HttpStream>, TransportError> {
        let payload: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
        if !matches!(
            payload["model"].as_str(),
            Some("fixture-model" | "same-tier-backup-upstream")
        ) {
            return self.auto.open(request, limits, cancel);
        }
        let content = payload.to_string();
        if content.contains("The scoped assignment is verified.") || content.contains(REFUSAL) {
            self.resumed.store(true, Ordering::SeqCst);
        }
        let delegate = payload["tools"].as_array().and_then(|tools| {
            tools.iter().find_map(|tool| {
                tool["function"]["name"]
                    .as_str()
                    .filter(|n| n.contains("delegate"))
            })
        });
        if let Some(name) = delegate
            && !self.delegated.swap(true, Ordering::SeqCst)
        {
            let revision = read(&*self.store, |r| r.runs().root_control(&rid("root-i")))
                .unwrap()
                .revision;
            let args = json!({"rootId":"root-i","expectedControlRevision":revision.to_string(),"taskIds":[],"roleId":"worker",
                "instruction":"Verify the complete scoped issue.","hostedAgent":self.selection});
            let event = json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"hosted-child","type":"function","function":{"name":name,"arguments":args.to_string()}}]},"finish_reason":null}]});
            let wire = format!(
                "data: {event}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
            );
            return Ok(Box::new(AgentStream {
                head: ResponseHead {
                    status: 200,
                    headers: vec![("content-type".into(), "text/event-stream".into())],
                },
                body: Some(wire.into_bytes()),
            }));
        }
        self.auto.open(request, limits, cancel)
    }
}

#[test]
fn hosted_agent_native_auto_delegates_whole_issue_and_resumes_from_child_watcher() {
    verify_scoped_native_delegation(false, ChildEnd::Success);
}

#[test]
fn hosted_agent_native_auto_delegates_to_antigravity_and_receives_one_handoff() {
    verify_scoped_native_delegation(true, ChildEnd::Success);
}

const REFUSAL: &str = "Subscription access could not be verified before dispatch.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChildEnd {
    Success,
    Refusal,
    SettlementFailure,
}

#[test]
fn hosted_agent_preprompt_refusal_reaches_native_parent_as_one_failed_child() {
    verify_scoped_native_delegation(true, ChildEnd::Refusal);
}

#[test]
fn hosted_agent_child_settlement_failure_rolls_back_result_and_keeps_reconciliation_hold() {
    for antigravity in [true, false] {
        verify_scoped_native_delegation(antigravity, ChildEnd::SettlementFailure);
    }
}

fn verify_scoped_native_delegation(antigravity: bool, end: ChildEnd) {
    use devworks_core::ports::storage::{HostedTurnState, WatchEventState};
    let _case = native_runtime_case();
    let f = Fx::new();
    auto_routing::seed_auto(&f, true);
    let finish = Arc::new(tokio::sync::Notify::new());
    let agent = Arc::new(ScriptedAgent {
        antigravity,
        refuse_child: end == ChildEnd::Refusal,
        finish_child: Some(finish.clone()),
        ..Default::default()
    });
    let wire = Arc::new(DelegatingWire {
        store: f.store.clone(),
        auto: Default::default(),
        selection: agent.selection(HostedAgentPurpose::Delegation, "checkout-a"),
        delegated: false.into(),
        resumed: false.into(),
    });
    let mut ports = workspace_reply::workspace_ports(&f, wire.clone());
    let (source, owned) = {
        ports.process_host = Arc::new(devworks_adapters::process::NativeProcessHost);
        use devworks_core::ports::storage::StoredRepository;
        use devworks_core::services::git::{GitConfig, RegisteredGitRoot};
        let source = f.h.root.join("hosted-source");
        let owned = f.h.root.join("hosted-owned");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&owned).unwrap();
        let source = source.canonicalize().unwrap();
        let owned = owned.canonicalize().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(&source)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(source.join("README.md"), "base").unwrap();
        git(&["add", "README.md"]);
        git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "Base",
        ]);
        let registration = source.clone();
        f.tx(move |_, tx| {
            let repository = id("hosted-repository");
            tx.projects().insert_repository(&StoredRepository {
                id: repository.clone(),
                location: registration.to_string_lossy().into_owned(),
                name: "Hosted fixture".into(),
                remote_url: None,
                primary: true,
                lifecycle: "Active".into(),
                languages: Vec::new(),
                revision: 1,
                registered_at_ms: T0,
            })?;
            tx.projects().set_members(
                &ProjectId(id("project-a")),
                std::slice::from_ref(&repository),
            )?;
            tx.work()
                .set_work_repositories(&id("root-i"), &[repository])?;
            let mut card = tx.work().work(&id("root-i"))?.unwrap();
            let prior_revision = card.revision;
            card.revision += 1;
            card.title = "Canonical card title".into();
            card.brief = json!({
                "description":"Canonical card description",
                "goals":["Canonical card goal"],
                "acceptance":[{"id":"criterion-a","text":"Work-card-only acceptance criterion",
                    "evidenceIds":[],"state":"Unmet"}]
            });
            tx.work().update_work(&card, prior_revision)
        });
        ports.git = Some(devworks_engine::git::GitComposition {
            config: GitConfig {
                roots: vec![RegisteredGitRoot {
                    id: id("hosted-owned"),
                    path: owned.clone(),
                }],
                filesystem: Some(Arc::new(NativeFilesystem::new())),
                ..GitConfig::default()
            },
            github_http: None,
        });
        ports.indexing = Some(devworks_engine::IndexComposition {
            parser: Arc::new(devworks_adapters::index::treesitter::TreeSitterParser::new()),
            source: Arc::new(devworks_adapters::index::NativeSourceTree::new()),
            fs: Arc::new(NativeFilesystem::new()),
            settings: Default::default(),
            config: devworks_engine::IndexingConfig {
                discover_at_boot: false,
                ..Default::default()
            },
            enrichers: Vec::new(),
        });
        (source, owned)
    };
    ports.config.hosted_agents = Some(agent.clone());
    ports.application.settings = Some(devworks_engine::SettingsPorts {
        roles: Arc::new(devworks_core::authority::HostRoles {
            store: f.store.clone(),
        }),
        paths: Arc::new(devworks_adapters::paths::FsPathProbe),
    });
    ports.config.process_tools = Some(devworks_engine::runtime::ProcessToolComposition {
        bindings: devworks_core::services::process::tools::ToolBindings::new([], []).unwrap(),
        filesystem: Arc::new(NativeFilesystem::new()),
        protected_roots: ProtectedRoots::new(vec![], vec![], None),
        secrets: Arc::new(devworks_core::ports::secrets::SessionSecrets::new()),
    });
    ports.config.watch_interval = Duration::from_millis(40);
    runtime().block_on(async {
        let app = Arc::new(boot(ports).await.unwrap());
        let project_a = ProjectId(id("project-a"));
        let project_b = ProjectId(id("project-b"));
        let selection = agent.selection(HostedAgentPurpose::Delegation, "checkout-a");
        let enabled = |project| read(&*f.store, |r| {
            Ok(devworks_core::services::sessions::hosted::require_delegation_enabled(
                r.configuration(), project, &selection,
            ).is_ok())
        });
        assert!(!enabled(&project_a));
        let key = if antigravity {
            devworks_core::settings::catalog::ANTIGRAVITY_DELEGATION_KEY
        } else {
            devworks_core::settings::catalog::CLAUDE_CODE_DELEGATION_KEY
        };
        let schema = devworks_core::settings::catalog::descriptor(key).unwrap().schema_ref();
        let enable = |request_key| json!({
            "mode":"Command","protocol":PROTOCOL,"schemaRevision":8,
            "requestKey":request_key,
            "body":{"kind":"settings.save_revision","scope":{"kind":"Project","projectId":"project-a"},
                    "expectedRevision":"1","entries":[{"key":key,"value":{"schema":schema,"value":true}}]}
        });
        let generic = app.command(&f.user, "settings.save_revision",
            enable("no-native-delegation-witness").to_string().as_bytes()).unwrap();
        let held = app.confirm_hosted_delegation_received(
            &f.user, enable("desktop-held-delegation").to_string().as_bytes(),
            devworks_core::services::desktop::ControlEpoch::UNKNOWN,
        ).unwrap();
        for refused in [generic, held] {
            assert!(matches!(refused, CommandReply::Recorded { receipt, .. } if
                matches!(receipt.decision, DomainDecision::Refused { ref fault } if
                    fault.code == DomainErrorCode::PermissionDenied)));
        }
        assert!(!enabled(&project_a));
        applied(&app.confirm_hosted_delegation_received(
            &f.user, enable("human-enabled-delegation").to_string().as_bytes(),
            app.desktop_control_epoch(),
        ).unwrap());
        assert!(enabled(&project_a));
        assert!(!enabled(&project_b));
        if antigravity && end == ChildEnd::Success {
            let stopped = f.stop(&f.user, "root-i");
            assert!(matches!(
                stopped,
                CommandReply::Recorded { receipt, .. } if matches!(
                    receipt.decision, DomainDecision::Applied { .. } | DomainDecision::Accepted { .. }
                )
            ));
            let historic_stop = f.control("root-i").stop_operation_id.expect("durable Stop");
            applied(&f.resume(&f.user, "root-i"));
            assert_eq!(f.control("root-i").stop_operation_id, Some(historic_stop));
        } else {
            let work_revision = read(&*f.store, |snapshot| snapshot.work().work(&id("root-i"))).unwrap().revision;
            applied(
                &app.command(
                    &f.user,
                    "runs.start",
                    json!({"protocol":PROTOCOL,"requestKey":"start-hosted-parent",
                "command":{"kind":"runs.start","rootId":"root-i","expectedWorkRevision":work_revision.to_string(),"expectedControlRevision":"1"}})
                    .to_string()
                    .as_bytes(),
                )
                .unwrap(),
            );
        }
        app.runs().install_launcher(Arc::new(AgentLauncher::new(f.store.clone(), f.h.ids.clone(), app.agents().clone(), Arc::new(NativeAgentTurnExecutor::new(&app))))).unwrap();
        let root = rid("root-i");
        within("first hosted child dispatch", async {
            while agent.calls.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await;
        // This is a new command key, using the current parent's real session/claim.
        // Replacing Claude with another worker must not repeat the running issue.
        let (parent, child, session, activation, revision) = read(&*f.store, |r| {
            let assignments = devworks_core::services::runs::root_assignments(r.runs(), &root, false)?;
            let child = assignments.iter().find(|a| a.purpose == AssignmentPurpose::Child).unwrap();
            let parent = r.runs().assignment(child.parent_id.as_ref().unwrap())?.unwrap();
            let session = r.sessions().session(&parent.session_id)?.unwrap();
            let activation = r.runs().activation(parent.execution_id.as_ref().unwrap())?.unwrap();
            let control = r.runs().root_control(&root)?.unwrap();
            Ok((parent.id, child.id.clone(), session, activation, control.revision))
        });
        let parent = devworks_core::context::HostIngress::new(&*f.store)
            .context(session.agent_id, PrincipalKind::Agent, id("second-delegate"), id("second-hosted-assignment"), Counter::new(f.store.info().restore_epoch).unwrap(), Revision::new(1).unwrap())
            .with_lineage(session.project_id, Some(root.clone()), Some(parent))
            .with_session(session.id)
            .with_activation(activation.id, activation.owner_epoch);
        let child_source = read(&*f.store, |r| r.runs().assignment(&child)).unwrap();
        let parent_session = parent.session_id().unwrap();
        let canonical = read(&*f.store, |r| r.watchers().watchers(
            &devworks_core::ports::storage::WatcherFilter::Session(parent_session.clone()), &[], None, 10));
        let [canonical] = canonical.as_slice() else { panic!("expected one automatic watcher"); };
        for key in ["watch-hosted-explicit", "watch-hosted-again"] {
            let explicit = json!({"mode":"Command","protocol":PROTOCOL,"schemaRevision":18,"requestKey":key,
                "body":{"kind":"watch.create","assignmentId":child,"maxLifetimeMs":"60000"}});
            let reply = app.command(&parent, "watch.create", explicit.to_string().as_bytes()).unwrap();
            let DomainDecision::NoChange { result } = decision(&reply) else {
                panic!("expected the existing hosted watcher, got {reply:?}");
            };
            let watcher = &serde_json::to_value(result).unwrap()["value"];
            assert_eq!(watcher["id"], json!(canonical.id));
            assert_eq!(watcher["assignment"]["sessionId"], json!(child_source.session_id));
            assert_eq!(watcher["expiresAtMs"], json!(canonical.expires_at_ms.unwrap().to_string()));
        }
        let duplicate = json!({
            "mode":"Command","protocol":PROTOCOL,"schemaRevision":42,"requestKey":"distinct-delegate-key",
            "body":{"kind":"agents.delegate","rootId":root,"expectedControlRevision":revision.to_string(),
                    "taskIds":[],"roleId":"worker","instruction":"Repeat the same scoped issue."}
        });
        let decision = app.command(&parent, "agents.delegate", duplicate.to_string().as_bytes()).unwrap();
        if end == ChildEnd::SettlementFailure {
            let db = rusqlite::Connection::open(f.h.root.join("workspace.sqlite")).unwrap();
            db.busy_timeout(Duration::from_secs(5)).unwrap();
            // Simulate the new settlement transaction failing after the result was accepted
            // and journaled, at the assignment update that previously committed separately.
            db.execute_batch("CREATE TRIGGER decoded_child_settlement_failure BEFORE UPDATE OF state ON assignments
                WHEN OLD.parent_id IS NOT NULL AND NEW.state='Completed'
                BEGIN SELECT RAISE(ABORT, 'fixture interrupted hosted settlement'); END;").unwrap();
        }
        finish.notify_one();
        assert!(
            matches!(decision, CommandReply::Recorded{ref receipt,..} if
            matches!(receipt.decision, DomainDecision::Refused{ref fault} if
                fault.code==DomainErrorCode::Conflict && fault.target_id.as_ref()==Some(&child.0))),
            "second assignment to the same work: {decision:?}"
        );
        let timeout = tokio::time::timeout(Duration::from_secs(25), async {
            loop {
                let ended = read(&*f.store, |r| r.runs().activations(&ActivationFilter::Root(root.clone()), None, 5));
                if let Some(a) = ended.first().filter(|a| a.outcome.is_some()) {
                    break a.clone();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        let finished = timeout.unwrap_or_else(|_| panic!("hosted root did not finish; calls={:?}", agent.calls.lock().unwrap()));
        let assignments = read(&*f.store, |r| devworks_core::services::runs::root_assignments(r.runs(), &root, false));
        let child = assignments.iter().find(|a| a.purpose == AssignmentPurpose::Child).unwrap();
        let parent = assignments.iter().find(|a| a.purpose == AssignmentPurpose::Primary).unwrap();
        let transcript = read(&*f.store, |r| r.sessions().entries(&child.session_id, 0, 10));
        let terminal = read(&*f.store, |r| r.sessions().hosted_turn_state(&child.session_id, &child.id.0));
        if end == ChildEnd::SettlementFailure {
            assert_eq!(finished.outcome, Some(ActivationOutcome::Interrupted), "{finished:?}");
            assert!(f.holds("root-i").iter().any(|hold| hold.cause == HoldCause::Reconciliation));
            assert_eq!(terminal, Some(HostedTurnState::Started));
            assert!(transcript.iter().all(|e| e.kind != "AssistantAttempt"));
            assert!(!wire.resumed.load(Ordering::SeqCst));
            assert_eq!(agent.calls.lock().unwrap().len(), 1);
            app.shutdown().await;
            return;
        }
        assert_eq!(finished.outcome, Some(ActivationOutcome::Completed), "{finished:?}");
        assert!(wire.resumed.load(Ordering::SeqCst), "native coordinator did not receive the watch result");
        let events = read(&*f.store, |r| r.watchers().watch_events(&parent.session_id,
            &[WatchEventState::Pending, WatchEventState::Delivered, WatchEventState::Acknowledged], 10));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].state, WatchEventState::Acknowledged);
        assert_eq!(child.work_id, root);
        assert_eq!(child.state, if end == ChildEnd::Refusal { AssignmentState::Failed } else { AssignmentState::Completed });
        assert_eq!(terminal, Some(if end == ChildEnd::Refusal { HostedTurnState::Refused } else { HostedTurnState::Completed }));
        assert!(child.parent_id.is_some());
        let checkouts = read(&*f.store, |read| read.git().git_worktrees(&root.0, None, 64));
        let [checkout] = checkouts.as_slice() else {
            panic!("expected one checkout, got {checkouts:?}");
        };
        let path = std::path::Path::new(&checkout.path);
        assert!(path.starts_with(owned) && path != source);
        assert_eq!(checkout.owner_assignment_id.as_ref(), Some(&child.id));
        assert_eq!(checkout.owner_root_id.as_ref(), Some(&root));
        assert!(checkout.pending_operation_id.is_none() && checkout.location.is_some());
        assert_eq!(std::fs::read_to_string(path.join("README.md")).unwrap(), "base");
        let retained = read(&*f.store, |r| r.sessions().hosted_native_session(&child.session_id));
        assert_eq!(
            retained.as_ref().map(|s| s.session_id.as_str()),
            (antigravity && end == ChildEnd::Success).then_some("agy-assigned-fixture-id")
        );
        let report = if end == ChildEnd::Refusal { REFUSAL } else { "The scoped assignment is verified." };
        assert_eq!(transcript.iter().filter(|e| e.body["visibleText"] == report).count(), 1);
        {
            let calls = agent.calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert!(calls[0].delegated && calls[0].prompt.contains("Verify the complete scoped issue."));
            assert!(calls[0].chat_worktree.is_none());
            assert_eq!(calls[0].owned_checkout.as_ref(), Some(&checkout.id));
            for field in ["Canonical card title", "Canonical card description", "Canonical card goal", "Work-card-only acceptance criterion"] {
                assert!(calls[0].prompt.contains(field), "missing {field} in hosted provider prompt");
            }
        }
        app.shutdown().await;
    });
}
