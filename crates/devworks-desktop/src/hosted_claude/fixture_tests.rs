//! An inert local protocol peer exercises the actual adapter, supervisor and desktop turn loop.
//! The peer uses shell builtins and invokes neither Claude nor a network client.
use super::*;
use devworks_adapters::process::NativeProcessHost;
use devworks_adapters::storage::sqlite::{SqliteConfig, SqliteStore};
use devworks_core::authority::destructive::FileIdentity;
use devworks_core::authority::{HostAuthority, HostRoles, service};
use devworks_core::context::{HostIngress, PrincipalKind};
use devworks_core::gateway::Gateway;
use devworks_core::ports::process::ProcessSpec;
use devworks_core::ports::storage::{
    ApprovalSource, ApprovalSourceFilter, AttemptBinding, ClaimRequest, ConfigScope,
    GitWorktreeLocation, NewEvent, NewOperation, NewPrincipalBinding, NewQueueEntry, ProcessPhase,
    StoredApproval, StoredGitWorktree, StoredRepository, StoredSession,
};
use devworks_core::protocol::data::{GitOid, ObjectFormat};
use devworks_core::protocol::{ActorId, Counter, EventId, OperationId, OperationState, Revision};
use devworks_core::services::UseCases;
use devworks_core::services::approvals::ApprovalService;
use devworks_core::services::process::OwnedProcess;
use devworks_core::services::resources::ResourceService;
use devworks_core::services::runs::ControlService;
use devworks_core::services::sessions::workspace_reply::{CAPABILITY, CONSUMER};
use devworks_core::settings::catalog::AgentRole;
use devworks_test_support::{FixedClock, TempRoot, TestIds, seed};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};

const SESSION: &str = "bf703ae6-4a89-4ca8-b138-862fe7cb4353";
const MESSAGE: &str = "efc6c0ca-c304-42fe-9d37-9abe6bfb052f";
const SCRIPT: &str = r#"#!/bin/sh
IFS= read -r init || exit 2
printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"init","response":{"account":{"apiProvider":"firstParty","subscriptionType":"Claude Pro"}}}}'
IFS= read -r prompt || exit 3
printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"working"}}}'
printf '%s\n' '{"type":"control_request","request_id":"read","request":{"subtype":"can_use_tool","tool_use_id":"tool-1","tool_name":"Read","input":{"file_path":"example.txt"}}}'
IFS= read -r answer || exit 4
case "$answer" in
    *'"behavior":"deny"'*) answer=denied ;;
    *'"behavior":"allow"'*'"file_path":"example.txt"'*) answer=allowed ;;
    *) exit 5 ;;
esac
printf '%s\n' '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","isUsingOverage":false}}'
printf '{"type":"result","subtype":"success","uuid":"result","user_message_uuid":"efc6c0ca-c304-42fe-9d37-9abe6bfb052f","session_id":"bf703ae6-4a89-4ca8-b138-862fe7cb4353","is_error":false,"result":"%s","usage":{"input_tokens":2,"output_tokens":1}}\n' "$answer"
IFS= read -r final
"#;
const HUNG_USAGE_PEER: &str = r#"#!/bin/sh
IFS= read -r init || exit 2
printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"init","response":{"account":{"email":"test@example.invalid","organization":"Fixture","apiProvider":"firstParty","subscriptionType":"Claude Pro"},"models":[{"value":"haiku"}]}}}'
IFS= read -r usage || exit 3
case "$usage" in
    *'"subtype":"get_usage"'*) ;;
    *) exit 4 ;;
esac
case "$usage" in
    *'"skip_behaviors":true'*) ;;
    *) exit 4 ;;
esac
: > requested-usage
IFS= read -r unexpected && : > unexpected-prompt
"#;

#[derive(Clone, Copy)]
enum Review {
    Approve,
    Reject,
    Cancel,
    WithdrawApproved,
    RevokeAuthority,
    StopBeforePrompt,
    ProtectBeforePrompt,
    StopDuringPromptAdmission,
    StopDuringUsageCheck,
    UsageCheckTimeout,
    StopDuringApprovalAdmission,
    StopDelivery,
    ChangeWorktree,
}

struct FixturePolicy {
    script: PathBuf,
    uncertain: bool,
    stop_on_admission: Option<(usize, Arc<SqliteStore>)>,
    admissions: AtomicUsize,
    require_usage: bool,
}
impl HostedAgentCatalog for FixturePolicy {
    fn offers(&self, _: &ProjectId, _: HostedAgentPurpose) -> Vec<HostedAgentSelection> {
        Vec::new()
    }
}
impl QualifiedClaudeHost for FixturePolicy {
    fn authorize(
        &self,
        _: &InvocationContext,
        _: &HostedTurn,
    ) -> Result<ClaudeLaunch, ClaudeError> {
        Err(ClaudeError::Unavailable)
    }
}
impl ClaudeCodeHost for FixturePolicy {
    fn requires_live_usage(&self) -> bool {
        self.require_usage
    }

    fn prepare(
        &self,
        opts: &ClaudeSessionOptions,
        args: &[String],
    ) -> Result<ProcessSpec, ClaudeError> {
        let mut argv = vec![self.script.to_str().unwrap().to_owned()];
        argv.extend_from_slice(args);
        let mut spec = ProcessSpec::new(&argv).unwrap();
        spec.cwd = Some(opts.worktree.clone());
        spec.clear_env = true;
        spec.env = vec![("CI".into(), "1".into())];
        Ok(spec)
    }
    fn admit_turn(
        &self,
        _: &ClaudeSessionOptions,
        _: &OwnedProcess,
        _: &str,
    ) -> Result<(), ClaudeError> {
        let admission = self.admissions.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some((when, store)) = &self.stop_on_admission
            && admission == *when
        {
            run_write(&**store, WriteOptions::fixture(), move |tx| {
                assert!(
                    tx.queue()
                        .cancel(&id("fixture-reply-delivery"))?
                        .cancel_requested
                );
                Ok(())
            })
            .unwrap();
        }
        Ok(())
    }
    fn verify_stop(&self, _: &ClaudeSessionOptions, _: &OwnedProcess) -> bool {
        !self.uncertain
    }
}

fn id(s: &str) -> Id {
    Id::new(s).unwrap()
}

fn context(store: &dyn ApplicationStore, actor: ActorId, kind: PrincipalKind) -> InvocationContext {
    HostIngress::new(store).context(
        actor,
        kind,
        id("invoke"),
        id("fixture"),
        Counter::new(store.info().restore_epoch).unwrap(),
        Revision::new(1).unwrap(),
    )
}

fn decide(
    cases: &UseCases,
    gateway: &Gateway<'_>,
    human: &InvocationContext,
    row: &StoredApproval,
    decision: &str,
    key: &str,
    trusted: bool,
) -> Value {
    let mut input = json!({
        "proposalId": row.id,
        "expectedRevision": row.revision.to_string(),
        "contentDigest": row.content_digest,
        "decision": decision,
        "rationale": "Review the exact tool request"
    });
    let ctx = if trusted {
        HostIngress::new(gateway.store)
            .human_decision_context(human, &serde_json::from_value(input.clone()).unwrap())
            .unwrap()
    } else {
        human.clone()
    };
    input["kind"] = json!("approvals.record_human_decision");
    let frame = json!({
        "mode":"Command", "protocol":"1.0-draft.1", "schemaRevision":3, "requestKey":key,
        "body": input
    });
    match cases.command(
        gateway,
        &ctx,
        "approvals.record_human_decision",
        frame.to_string().as_bytes(),
    ) {
        Ok(reply) => serde_json::to_value(reply).unwrap(),
        Err(error) => json!({"gatewayFailure": format!("{error:?}")}),
    }
}

fn current_approval(store: &dyn ApplicationStore, project: &ProjectId) -> Option<StoredApproval> {
    read_snapshot(store, &ReadOptions::default(), |s| {
        let refs = s.decisions().list_approval_sources(
            &ApprovalSourceFilter {
                scope: ConfigScope::Project(project.clone()),
                state: None,
            },
            None,
            2,
        )?;
        assert!(refs.len() <= 1);
        refs.first()
            .map(|source| s.decisions().approval(&source.id))
            .transpose()
            .map(Option::flatten)
    })
    .unwrap()
}

fn source_request(row: &StoredApproval) -> hosted_permission::Request {
    serde_json::from_value(row.payload["reviewed"]["request"].clone()).unwrap()
}

fn interaction(review: Review, uncertain: bool) -> (HostedTurnEnd, Vec<HostedEvent>) {
    let root = TempRoot::new("dw-hosted-claude").created();
    let work = root.path().canonicalize().unwrap();
    let script = work.join("peer");
    let require_usage = matches!(
        review,
        Review::StopDuringUsageCheck | Review::UsageCheckTimeout
    );
    std::fs::write(
        &script,
        if require_usage {
            HUNG_USAGE_PEER
        } else {
            SCRIPT
        },
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let clock = Arc::new(FixedClock);
    let ids = Arc::new(TestIds::new());
    let actor = ActorId(id("fixture-host"));
    let store = Arc::new(
        SqliteStore::open(SqliteConfig::new(
            work.join("data"),
            clock.clone(),
            ids.clone(),
            actor.clone(),
        ))
        .unwrap(),
    );
    let project = ProjectId(id("fixture-project"));
    seed::projects(&*store, &[seed::ProjectSeed::new(project.0.as_str())]).unwrap();
    seed::work(
        &*store,
        &[seed::WorkSeed::issue("fixture-work", project.0.as_str())],
    )
    .unwrap();
    let stop_on_admission = match review {
        Review::StopDuringPromptAdmission => Some((1, store.clone())),
        Review::StopDuringApprovalAdmission => Some((2, store.clone())),
        _ => None,
    };
    let fixture = Arc::new(FixturePolicy {
        script,
        uncertain,
        stop_on_admission,
        admissions: AtomicUsize::new(0),
        require_usage,
    });
    let agent = ActorId(id("fixture-agent"));
    let human = context(&*store, ActorId(id("fixture-human")), PrincipalKind::Human);
    let host = context(&*store, actor, PrincipalKind::Host);
    let context = context(&*store, agent.clone(), PrincipalKind::Agent)
        .with_lineage(Some(project.clone()), None, None)
        .with_session(id("fixture-session"));
    let turn_id = id("turn");
    let permission_turn = hosted_permission::Turn::admitted(&context, &turn_id, None);
    let witness = FileIdentity { volume: 1, file: 2 };
    let tree = StoredGitWorktree {
        id: id("fixture-worktree"),
        repository_id: id("fixture-repository"),
        work_id: id("fixture-work"),
        owner: agent.clone(),
        ownership_revision: 2,
        owner_root_id: None,
        owner_assignment_id: None,
        registered_root_id: id("fixture-registered-root"),
        path: work.to_string_lossy().into_owned(),
        branch: "refs/heads/fixture".into(),
        head: GitOid {
            format: ObjectFormat::Sha1,
            hex: "a".repeat(40),
        },
        revision: 1,
        removed: false,
        location: Some(GitWorktreeLocation {
            root: witness,
            git_dir: witness,
            common_dir: witness,
        }),
        pending_operation_id: None,
        last_operation_id: None,
        last_result: None,
    };
    let worktree = hosted_permission::Worktree::from(tree.clone());
    let login = Digest::try_from("a".repeat(64)).unwrap();
    let native = native_binding(SESSION, &tree, &login);
    if matches!(review, Review::Approve) {
        let mut other_tree = tree.clone();
        other_tree.ownership_revision += 1;
        let other_checkout = native_binding(SESSION, &other_tree, &login);
        let other_login =
            native_binding(SESSION, &tree, &Digest::try_from("b".repeat(64)).unwrap());
        assert!(matches_native_binding(&native, Some(&native), true));
        assert!(!matches_native_binding(&native, None, true));
        assert!(!matches_native_binding(
            &other_checkout,
            Some(&native),
            true
        ));
        assert!(!matches_native_binding(&other_login, Some(&native), true));
    }
    let ctx = context.clone();
    let person = human.principal().clone();
    let digest = permission_turn.owner_digest(&ctx);
    let owner = host.clone();
    let turn = turn_id.clone();
    run_write(&*store, WriteOptions::fixture(), move |tx| {
        let project_id = ctx.project_id().unwrap();
        let session_id = ctx.session_id().unwrap();
        tx.actors()
            .register(&agent, PrincipalKind::Agent, "Fixture agent")?;
        tx.actors()
            .register(&person, PrincipalKind::Human, "Fixture human")?;
        tx.decisions().bind_notification_user(&person)?;
        service::bind_principal(
            tx,
            &owner,
            NewPrincipalBinding {
                actor: agent.clone(),
                kind: PrincipalKind::Agent,
                role: Some(AgentRole::Worker),
                project_id: Some(project_id.clone()),
                tool_families: Some(Vec::new()),
                bound_by: owner.principal().clone(),
            },
            None,
        )
        .unwrap();
        tx.projects().insert_repository(&StoredRepository {
            id: tree.repository_id.clone(),
            location: tree.path.clone(),
            name: "fixture".into(),
            remote_url: None,
            primary: true,
            lifecycle: "Active".into(),
            languages: Vec::new(),
            revision: 1,
            registered_at_ms: 1,
        })?;
        tx.projects()
            .set_members(project_id, std::slice::from_ref(&tree.repository_id))?;
        tx.git().insert_git_worktree(&tree)?;
        tx.sessions().insert_session(&StoredSession {
            id: session_id.clone(),
            conversation_id: id("fixture-conversation"),
            agent_id: agent,
            project_id: Some(project_id.clone()),
            root_id: None,
            title: "Fixture".into(),
            context_epoch: 1,
            revision: 1,
            created_by: person,
            created_at_ms: 1,
            closed_at_ms: None,
            closed_by: None,
            next_sequence: 1,
            checkpoint_sequence: 0,
        })?;
        tx.sessions().bind_hosted_agent(
            session_id,
            &HostedAgentSelection::ClaudeCode {
                model: id("haiku"),
                worktree: Some(tree.id.clone()),
                worktree_revision: Some(Revision::new(tree.ownership_revision).unwrap()),
            },
        )?;
        let operation = OperationId(turn.clone());
        let intent = tx.operations().record_intent(NewOperation {
            id: operation.clone(),
            root_id: None,
            assignment_id: None,
            capability: CAPABILITY.into(),
            schema_version: 1,
            args_digest: "a".repeat(64),
            payload: json!({}),
        })?;
        let event = EventId(id("fixture-reply-event"));
        tx.history().append(NewEvent {
            id: event.clone(),
            actor: owner.principal().clone(),
            project_id: Some(project_id.clone()),
            root_id: None,
            operation_id: Some(operation.clone()),
            aggregate_kind: "Session".into(),
            aggregate_id: session_id.as_str().into(),
            aggregate_revision: 1,
            kind: "WorkspaceReplyRequested".into(),
            payload: json!({}),
        })?;
        let ready_at_ms = tx.now_ms();
        tx.queue().enqueue(NewQueueEntry {
            id: id("fixture-reply-delivery"),
            consumer: CONSUMER.into(),
            event_id: event,
            root_id: None,
            operation_id: Some(operation.clone()),
            partition: Some(session_id.as_str().into()),
            priority: 0,
            ready_at_ms,
            payload: json!({}),
        })?;
        assert_eq!(
            tx.queue()
                .claim_ready(&ClaimRequest {
                    consumer: CONSUMER.into(),
                    owner: id("fixture-queue-owner"),
                    lease_ms: 60_000,
                    limit: 1,
                })?
                .len(),
            1
        );
        let attempt = tx.operations().begin_attempt(
            &operation,
            intent.revision,
            AttemptBinding::default(),
        )?;
        tx.operations().transition(
            &operation,
            intent.revision + 1,
            Some(&attempt.fence()),
            OperationState::Dispatching,
            None,
        )?;
        tx.sessions().start_hosted_turn(session_id, &turn, &digest)
    })
    .unwrap();

    let cases = UseCases::new().with_approvals(Arc::new(ApprovalService::new(
        ids.clone(),
        clock.clone(),
        Arc::new(HostRoles {
            store: store.clone(),
        }),
        Arc::new(ControlService::new(ids.clone())),
    )));
    let authority = HostAuthority {
        store: &*store,
        clock: &*clock,
        protected_branches: &[],
    };
    let gateway = Gateway {
        authority: &authority,
        store: &*store,
        ids: &*ids,
    };
    let supervisor = Arc::new(ProcessSupervisor::new(
        store.clone(),
        Arc::new(NativeProcessHost),
        Arc::new(ResourceService::new(ids.clone(), clock.clone())),
    ));
    let installation = Installation {
        store: store.clone(),
        supervisor: Arc::new(supervisor.clone().into()),
        policy: fixture.clone(),
    };
    let launch = || {
        ClaudeCodeSession::start(
            supervisor.clone(),
            &context,
            &LaunchPolicy {
                fs: &NativeFilesystem::default(),
                roots: &ProtectedRoots::new(Vec::new(), Vec::new(), None),
                protected_branches: &[],
            },
            fixture.clone(),
            ClaudeSessionOptions {
                sdk_tools: Vec::new(),
                checkout: Some(ScopedCheckout {
                    id: worktree.id.clone(),
                    revision: 1,
                }),
                worktree: work.clone(),
                model: "haiku".into(),
                session_id: SESSION.into(),
                resume: false,
                tools: vec!["Read".into()],
            },
        )
    };
    let session = launch().unwrap();
    let process = session.process().id.clone();
    let seen = RefCell::new(Vec::new());
    let events = |event| {
        let ctx = context.clone();
        let turn = turn_id.clone();
        let encoded = serde_json::to_value(&event).unwrap();
        let stop_before_prompt = matches!(review, Review::StopBeforePrompt)
            && matches!(&event, HostedEvent::ProcessStarted { .. });
        let protect = matches!(review, Review::ProtectBeforePrompt)
            && matches!(&event, HostedEvent::ProcessStarted { .. });
        run_write(&*store, WriteOptions::observed(), move |tx| {
            tx.sessions()
                .append_hosted_event(ctx.session_id().unwrap(), &turn, &encoded)?;
            if protect {
                tx.router().put_session_pin(
                    &devworks_core::ports::storage::StoredPin {
                        session_id: ctx.session_id().unwrap().clone(),
                        pin_id: id("local-pin"),
                        model_id: id(&"f".repeat(64)),
                        connection_id: id("embedded-local"),
                        revision: 1,
                        intent: serde_json::json!({"kind":"Model","modelId":"f".repeat(64)})
                            .to_string(),
                        requested_effort: "Default".into(),
                        effective_effort: "Default".into(),
                        required_capabilities: vec![],
                        reason: "Initial".into(),
                        replaced_pin_id: None,
                        updated_at_ms: 0,
                        upstream_model_id: Some("f".repeat(64)),
                        endpoint_profile: Some("EmbeddedLocal".into()),
                        identity_origin: "Resolved".into(),
                    },
                    None,
                )?;
            }
            if stop_before_prompt {
                assert!(
                    tx.queue()
                        .cancel(&id("fixture-reply-delivery"))?
                        .cancel_requested
                );
            }
            Ok(())
        })
        .unwrap();
        if matches!(
            &event,
            HostedEvent::Permission {
                decision: HostedPermissionDecision::Granted,
                ..
            }
        ) {
            let row = current_approval(&*store, &project).unwrap();
            let request = source_request(&row);
            let (ctx, turn) = (context.clone(), permission_turn.clone());
            assert!(
                !run_write(&*store, WriteOptions::host_state(), move |tx| {
                    hosted_permission::consume(tx, &ctx, &turn, &request)
                })
                .unwrap(),
                "an already delivered approval must not authorize a second reply"
            );
        }
        seen.borrow_mut().push(event);
        Ok(())
    };
    let acted = std::cell::Cell::new(false);
    let stopped = || {
        if matches!(review, Review::StopDuringUsageCheck) && work.join("requested-usage").is_file()
        {
            return true;
        }
        if acted.get() {
            return matches!(review, Review::Cancel | Review::ChangeWorktree);
        }
        let Some(row) = current_approval(&*store, &project) else {
            return false;
        };
        acted.set(true);
        let request = source_request(&row);
        assert_eq!(&request.process, &process);
        assert_eq!(request.worktree, worktree);
        assert_eq!(request.input, json!({"file_path":"example.txt"}));
        let frame = json!({
            "mode":"Query", "protocol":"1.0-draft.1", "schemaRevision":3,
            "queryId":"inspect-native-permission", "body": {
                "kind":"approvals.inspect", "proposalId":row.id
            }
        });
        let inspected = cases
            .query(
                &gateway,
                &human,
                "approvals.inspect",
                frame.to_string().as_bytes(),
            )
            .unwrap();
        let projection = serde_json::to_value(inspected).unwrap();
        assert_eq!(
            projection["result"]["value"]["reviewedContent"]["request"]["input"],
            request.input
        );

        if matches!(review, Review::Cancel) {
            return true;
        }
        if matches!(review, Review::ChangeWorktree) {
            let tree_id = request.worktree.id.clone();
            run_write(&*store, WriteOptions::fixture(), move |tx| {
                let mut tree = tx.git().git_worktree(&tree_id)?.unwrap();
                tree.revision += 1;
                tree.removed = true;
                tx.git().update_git_worktree(&tree, tree.revision - 1)
            })
            .unwrap();
        }

        let reply = decide(&cases, &gateway, &human, &row, "Approve", "unbound", false);
        assert_ne!(
            reply.pointer("/receipt/decision/kind"),
            Some(&json!("Applied")),
            "{reply}"
        );
        assert_eq!(
            current_approval(&*store, &project).unwrap().state,
            "Pending"
        );

        let decision = if matches!(review, Review::Reject) {
            "Reject"
        } else {
            "Approve"
        };
        let reply = decide(&cases, &gateway, &human, &row, decision, "trusted", true);
        if matches!(review, Review::ChangeWorktree) {
            assert_ne!(
                reply.pointer("/receipt/decision/kind"),
                Some(&json!("Applied")),
                "{reply}"
            );
            assert_eq!(
                current_approval(&*store, &project).unwrap().state,
                "Pending"
            );
            return true;
        }
        let expected = if decision == "Approve" {
            "Approved"
        } else {
            "Rejected"
        };
        assert_eq!(
            current_approval(&*store, &project).unwrap().state,
            expected,
            "{reply}"
        );
        let audit = read_snapshot(&*store, &ReadOptions::default(), |s| {
            s.decisions()
                .human_decision(ApprovalSource::Generic, &row.id)
        })
        .unwrap()
        .unwrap();
        assert_eq!(audit.actor, *human.principal());
        assert_eq!(audit.content_digest, row.content_digest);
        assert_eq!(audit.scope_digest, row.scope_digest);
        assert_eq!(
            audit.reviewed_snapshot["reviewedContent"]["request"]["input"],
            request.input
        );

        let (ctx, turn) = (context.clone(), permission_turn.clone());
        let auth = host.clone();
        run_write(&*store, WriteOptions::fixture(), move |tx| {
            if matches!(review, Review::Approve) {
                let mut other = request.clone();
                other.input["file_path"] = json!("different.txt");
                assert!(!hosted_permission::consume(tx, &ctx, &turn, &other)?);
                let other_turn = hosted_permission::Turn::admitted(&ctx, &id("other-turn"), None);
                assert!(!hosted_permission::consume(
                    tx,
                    &ctx,
                    &other_turn,
                    &request
                )?);
                let other_ctx = ctx.clone().with_session(id("other-session"));
                assert!(!hosted_permission::consume(
                    tx, &other_ctx, &turn, &request
                )?);
                assert_eq!(hosted_permission::stage(tx, &ctx, &turn, &request)?, row.id);
                assert!(matches!(
                    hosted_permission::stage(tx, &ctx, &turn, &other),
                    Err(StorageError::ScopeDenied)
                ));
            }
            if matches!(review, Review::WithdrawApproved) {
                hosted_permission::withdraw(tx, &ctx, &turn, &request)?;
                assert!(!hosted_permission::consume(tx, &ctx, &turn, &request)?);
            }
            if matches!(review, Review::StopDelivery) {
                let stopped = tx.queue().cancel(&id("fixture-reply-delivery"))?;
                assert!(stopped.cancel_requested);
                assert!(!hosted_permission::consume(tx, &ctx, &turn, &request)?);
            }
            if matches!(review, Review::RevokeAuthority) {
                service::revoke_principal(tx, &auth, ctx.principal(), 1).unwrap();
                assert!(!hosted_permission::consume(tx, &ctx, &turn, &request)?);
            }
            Ok(())
        })
        .unwrap();
        false
    };
    let end = ActiveTurn {
        disclosure: None,
        installation: &installation,
        context: &context,
        permission_turn: &permission_turn,
        native_session: SESSION,
        native_message: MESSAGE,
        worktree: &worktree,
        hosted_checkout: None,
        stopped: &stopped,
        record: &events,
    }
    .dispatch(
        session,
        "fixture",
        Instant::now() + Duration::from_secs(if require_usage { 15 } else { 3 }),
        || {
            let session = context.session_id().unwrap().clone();
            let turn = turn_id.clone();
            run_write(&*store, WriteOptions::observed(), move |tx| {
                tx.sessions()
                    .bind_hosted_native_session(&session, &turn, &native)?;
                assert_eq!(tx.sessions().hosted_native_session(&session)?, Some(native));
                Ok(())
            })
            .map_err(|_| ClaudeError::LaunchRefused)
        },
    );
    let row = read_snapshot(&*store, &ReadOptions::default(), |s| {
        s.resources().process(&process)
    })
    .unwrap()
    .unwrap();
    assert!(row.scope_verification_required);
    assert_eq!(row.scope_worktree_id.as_ref(), Some(&worktree.id));
    assert_eq!(
        row.phase,
        if uncertain {
            ProcessPhase::Uncertain
        } else {
            ProcessPhase::Reaped
        }
    );
    if uncertain {
        assert!(matches!(
            launch(),
            Err(ClaudeError::CheckoutNeedsReconciliation)
        ));
    }
    if matches!(review, Review::Cancel | Review::ChangeWorktree) {
        let row = current_approval(&*store, &project).unwrap();
        assert_eq!(row.state, "Expired");
        decide(&cases, &gateway, &human, &row, "Approve", "expired", true);
        assert!(
            read_snapshot(&*store, &ReadOptions::default(), |s| s
                .decisions()
                .human_decision(ApprovalSource::Generic, &row.id))
            .unwrap()
            .is_none()
        );
    }
    if matches!(
        review,
        Review::StopBeforePrompt | Review::StopDuringPromptAdmission
    ) {
        assert!(current_approval(&*store, &project).is_none());
    }
    if require_usage {
        assert!(work.join("requested-usage").is_file());
        assert!(!work.join("unexpected-prompt").exists());
        assert!(current_approval(&*store, &project).is_none());
    }
    (end, seen.into_inner())
}

#[test]
fn exact_gateway_approval_reaches_the_supervised_native_request() {
    let (end, events) = interaction(Review::Approve, false);
    assert!(matches!(end, HostedTurnEnd::Completed(answer) if answer == "allowed"));
    assert!(matches!(
        events.as_slice(),
        [
            HostedEvent::ProcessStarted { .. },
            HostedEvent::TextDelta(_),
            HostedEvent::Permission {
                decision: HostedPermissionDecision::Requested,
                ..
            },
            HostedEvent::Permission {
                decision: HostedPermissionDecision::Granted,
                ..
            },
            HostedEvent::RateLimit {
                overage: Some(false),
                ..
            },
            HostedEvent::Usage {
                input_tokens: Some(2),
                output_tokens: Some(1),
                ..
            },
        ]
    ));
}

#[test]
fn rejection_withdrawal_and_revocation_deny_the_supervised_native_request() {
    for review in [
        Review::Reject,
        Review::WithdrawApproved,
        Review::RevokeAuthority,
        Review::StopDelivery,
        Review::StopDuringApprovalAdmission,
    ] {
        let (end, events) = interaction(review, false);
        assert!(
            matches!(&end, HostedTurnEnd::Completed(answer) if answer == "denied"),
            "{end:?}"
        );
        assert!(events.iter().any(|e| matches!(
            e,
            HostedEvent::Permission {
                decision: HostedPermissionDecision::Denied,
                ..
            }
        )));
    }
}

#[test]
fn cancellation_and_stale_worktree_leave_no_approvable_request() {
    for review in [Review::Cancel, Review::ChangeWorktree] {
        let (end, events) = interaction(review, false);
        assert!(matches!(end, HostedTurnEnd::Interrupted(_)), "{end:?}");
        assert!(matches!(events.as_slice(), [
            HostedEvent::ProcessStarted {..}, HostedEvent::TextDelta(_),
            HostedEvent::Permission {decision: HostedPermissionDecision::Requested, id: first, ..},
            HostedEvent::Permission {decision: HostedPermissionDecision::Cancelled, id: last, ..},
        ] if first == last));
    }
    let (end, _) = interaction(Review::Cancel, true);
    assert!(matches!(end, HostedTurnEnd::Unresolved(_)));
}

#[test]
fn durable_stop_before_prompt_reaps_the_peer_without_sending() {
    for review in [
        Review::StopBeforePrompt,
        Review::StopDuringPromptAdmission,
        Review::ProtectBeforePrompt,
    ] {
        let (end, events) = interaction(review, false);
        assert!(matches!(end, HostedTurnEnd::Refused(_)), "{end:?}");
        assert!(matches!(
            events.as_slice(),
            [HostedEvent::ProcessStarted { .. }]
        ));
    }
}

#[test]
fn a_cancelled_or_hung_usage_check_cannot_send_a_prompt() {
    let (stopped, events) = interaction(Review::StopDuringUsageCheck, false);
    assert!(
        matches!(stopped, HostedTurnEnd::Interrupted(_)),
        "{stopped:?}"
    );
    assert!(matches!(
        events.as_slice(),
        [HostedEvent::ProcessStarted { .. }]
    ));
    let (timed_out, events) = interaction(Review::UsageCheckTimeout, false);
    assert!(
        matches!(timed_out, HostedTurnEnd::Refused(message) if message.contains("UnverifiedFunding"))
    );
    assert!(matches!(
        events.as_slice(),
        [HostedEvent::ProcessStarted { .. }]
    ));
}

#[test]
fn uncertain_launch_retains_process_for_reconciliation_and_unqualified_hosts_offer_nothing() {
    assert!(
        matches!(refused(ClaudeError::StartUncertain(id("process-123"))),HostedTurnEnd::Unresolved(text) if text.contains("process-123"))
    );
    for purpose in [HostedAgentPurpose::Chat, HostedAgentPurpose::Delegation] {
        assert!(
            ClaudeConnector::unavailable()
                .offers(&ProjectId(id("project")), purpose)
                .is_empty()
        );
    }
}
