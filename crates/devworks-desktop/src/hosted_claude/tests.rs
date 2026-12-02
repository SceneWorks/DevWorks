//! An inert local protocol peer exercises the actual adapter, supervisor and desktop turn loop.
//! The peer uses shell builtins only; it never invokes Claude or a network client.
use super::*;
use devworks_adapters::process::NativeProcessHost;
use devworks_adapters::storage::sqlite::{SqliteConfig, SqliteStore};
use devworks_core::context::{HostIngress, PrincipalKind};
use devworks_core::ports::process::ProcessSpec;
use devworks_core::ports::storage::{
    ProcessPhase, StoredApproval, StoredHumanDecision, WriteOptions, run_write,
};
use devworks_core::protocol::{ActorId, Counter, Revision};
use devworks_core::services::resources::ResourceService;
use devworks_test_support::{FixedClock, TempRoot, TestIds, seed};
use std::cell::{Cell, RefCell};
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, Ordering};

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

#[derive(Clone, Copy)]
enum Review {
    Missing,
    Exact,
    DifferentInput,
    Pending { withdrawal_fails: bool },
}
struct FixturePolicy {
    store: Arc<dyn ApplicationStore>,
    review: Review,
    staged: AtomicBool,
    script: PathBuf,
    uncertain: bool,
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
    fn stage_permission(
        &self,
        context: &InvocationContext,
        binding: &Value,
    ) -> Result<Option<Id>, StorageError> {
        let proposal = id("fixture-approval");
        assert_eq!(binding["worktree"]["id"], "fixture-worktree");
        assert_eq!(binding["worktree"]["ownershipRevision"], 2);
        if matches!(self.review, Review::Missing) {
            return Ok(Some(proposal));
        }
        // Seed the existing owner’s decision and audit just as if its review had completed.
        // This exercises the consuming driver and does not qualify human-decision staging.
        let mut reviewed = binding.clone();
        if matches!(self.review, Review::DifferentInput) {
            reviewed["input"]["file_path"] = json!("a-different-file");
        }
        let context = context.clone();
        let approval_id = proposal.clone();
        let awaiting = matches!(self.review, Review::Pending { .. });
        run_write(&*self.store, WriteOptions::fixture(), move |tx| {
            let scope_digest = canonical_digest_or_text(&json!(context.project_id()));
            let digest = canonical_digest_or_text(&reviewed);
            let human = ActorId(id("fixture-human"));
            let mut row = StoredApproval {
                id: approval_id.clone(),
                scope: ConfigScope::Project(context.project_id().unwrap().clone()),
                revision: 1,
                state: "Pending".into(),
                operation_kind: PERMISSION_OPERATION.into(),
                target_id: id(reviewed["process"].as_str().unwrap()),
                target_revision: 1,
                content_digest: digest.clone(),
                scope_digest: scope_digest.clone(),
                summary: "Read fixture input".into(),
                artifact: None,
                payload: json!({"reviewed": reviewed}),
                author: context.principal().clone(),
                author_kind: context.principal_kind(),
                created_at_ms: 1,
                decided_by: None,
                decided_at_ms: None,
                rationale: None,
                restore_epoch: context.restore_epoch().get(),
            };
            tx.decisions().put_approval(&row, None)?;
            if awaiting {
                return Ok(());
            }
            row.revision = 2;
            row.state = "Approved".into();
            row.decided_by = Some(human.clone());
            row.decided_at_ms = Some(2);
            tx.decisions().put_approval(&row, Some(1))?;
            tx.decisions().insert_human_decision(&StoredHumanDecision {
                source: ApprovalSource::Generic,
                proposal_id: approval_id,
                reviewed_proposal_revision: 1,
                decision: "Approved".into(),
                rationale: None,
                actor: human,
                at_ms: 2,
                content_digest: digest,
                scope_digest,
                reviewed_snapshot: json!({"reviewedContent":reviewed}),
            })
        })?;
        self.staged.store(true, Ordering::SeqCst);
        Ok(Some(proposal))
    }

    fn withdraw_permission(
        &self,
        context: &InvocationContext,
        binding: &Value,
        proposal: Option<&Id>,
    ) -> Result<(), StorageError> {
        if matches!(
            self.review,
            Review::Pending {
                withdrawal_fails: true
            }
        ) {
            return Err(StorageError::CommitUnknown);
        }
        let context = context.clone();
        let digest = canonical_digest_or_text(binding);
        let id = proposal.cloned().unwrap();
        run_write(&*self.store, WriteOptions::fixture(), move |tx| {
            let mut row = tx
                .decisions()
                .approval(&id)?
                .ok_or(StorageError::ScopeDenied)?;
            if row.content_digest != digest || row.author != *context.principal() {
                return Err(StorageError::ScopeDenied);
            }
            let rev = row.revision;
            row.revision += 1;
            row.state = "Expired".into();
            tx.decisions().put_approval(&row, Some(rev))
        })
    }
}
impl ClaudeCodeHost for FixturePolicy {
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
        Ok(())
    }
    fn verify_stop(&self, _: &ClaudeSessionOptions, _: &OwnedProcess) -> StopOutcome {
        if self.uncertain {
            StopOutcome::Uncertain("fixture could not attest descendants".into())
        } else {
            StopOutcome::Reaped {
                graceful: true,
                exit_code: None,
                signal: None,
            }
        }
    }
}

fn id(s: &str) -> Id {
    Id::new(s).unwrap()
}

fn interaction(review: Review, cancel: bool, uncertain: bool) -> (HostedTurnEnd, Vec<HostedEvent>) {
    let root = TempRoot::new("dw-hosted-claude").created();
    let work = root.path().canonicalize().unwrap();
    let script = work.join("peer");
    std::fs::write(&script, SCRIPT).unwrap();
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
    let fixture = Arc::new(FixturePolicy {
        script,
        uncertain,
        store: store.clone(),
        review,
        staged: AtomicBool::new(false),
    });
    let agent = ActorId(id("fixture-agent"));
    run_write(&*store, WriteOptions::fixture(), |tx| {
        tx.actors().register(
            &ActorId(id("fixture-agent")),
            PrincipalKind::Agent,
            "Fixture agent",
        )?;
        tx.actors().register(
            &ActorId(id("fixture-human")),
            PrincipalKind::Human,
            "Fixture human",
        )
    })
    .unwrap();
    let context = HostIngress::new(&*store)
        .context(
            agent,
            PrincipalKind::Agent,
            id("invoke"),
            id("fixture"),
            Counter::new(store.info().restore_epoch).unwrap(),
            Revision::new(1).unwrap(),
        )
        .with_lineage(Some(project), None, None);
    let installation = Installation {
        store: store.clone(),
        supervisor: Arc::new(ProcessSupervisor::new(
            store.clone(),
            Arc::new(NativeProcessHost),
            Arc::new(ResourceService::new(ids, clock)),
        )),
        policy: fixture.clone(),
    };
    let session = ClaudeCodeSession::start(
        installation.supervisor.clone(),
        &context,
        &LaunchPolicy {
            fs: &NativeFilesystem::default(),
            roots: &ProtectedRoots::new(Vec::new(), Vec::new(), None),
            protected_branches: &[],
        },
        fixture.clone(),
        ClaudeSessionOptions {
            worktree: work.clone(),
            model: "haiku".into(),
            session_id: SESSION.into(),
            resume: false,
            tools: vec!["Read".into()],
        },
    )
    .unwrap();
    let process = session.process().id.clone();
    let seen = RefCell::new(Vec::new());
    let stop = Cell::new(false);
    let events = |event| {
        if cancel && matches!(event, HostedEvent::TextDelta(_)) {
            stop.set(true);
        }
        seen.borrow_mut().push(event);
        Ok(())
    };
    let end = ActiveTurn {
        installation: &installation,
        context: &context,
        id: &id("turn"),
        native_session: SESSION,
        native_message: MESSAGE,
        worktree: &WorktreeScope {
            id: id("fixture-worktree"),
            repository: id("fixture-repository"),
            work: id("fixture-work"),
            ownership_revision: 2,
            path: work.to_string_lossy().into_owned(),
        },
        stopped: &|| {
            stop.get()
                || (matches!(review, Review::Pending { .. })
                    && fixture.staged.load(Ordering::SeqCst))
        },
        record: &events,
    }
    .dispatch(session, "fixture", Instant::now() + Duration::from_secs(5));
    let row = read_snapshot(&*store, &ReadOptions::default(), |s| {
        s.resources().process(&process)
    })
    .unwrap()
    .unwrap();
    assert!(matches!(
        row.phase,
        ProcessPhase::Reaped | ProcessPhase::Uncertain
    ));
    if let Review::Pending { withdrawal_fails } = review {
        let row = read_snapshot(&*store, &ReadOptions::default(), |s| {
            s.decisions().approval(&id("fixture-approval"))
        })
        .unwrap()
        .unwrap();
        assert_eq!(
            row.state,
            if withdrawal_fails {
                "Pending"
            } else {
                "Expired"
            }
        );
    }
    (end, seen.into_inner())
}

#[test]
fn real_child_denies_missing_human_decision_and_records_result_usage() {
    let (end, events) = interaction(Review::Missing, false, false);
    assert!(matches!(end,HostedTurnEnd::Completed(answer) if answer=="denied"));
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
                decision: HostedPermissionDecision::Denied,
                ..
            },
            HostedEvent::RateLimit {
                overage: Some(false),
                ..
            },
            HostedEvent::Usage {
                input_tokens: Some(2),
                output_tokens: Some(1),
                cache_read_input_tokens: None,
                ..
            }
        ]
    ));
}

#[test]
fn cancellation_requires_verified_stop_and_never_publishes_a_late_result() {
    let (end, events) = interaction(Review::Missing, true, false);
    assert!(matches!(end, HostedTurnEnd::Interrupted(_)));
    assert!(matches!(
        events.as_slice(),
        [
            HostedEvent::ProcessStarted { .. },
            HostedEvent::TextDelta(_)
        ]
    ));
    let (end, _) = interaction(Review::Missing, true, true);
    assert!(matches!(end, HostedTurnEnd::Unresolved(_)));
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

#[test]
fn only_the_audited_decision_for_the_exact_live_request_reaches_the_child() {
    let (end, events) = interaction(Review::Exact, false, false);
    assert!(matches!(end,HostedTurnEnd::Completed(answer) if answer=="allowed"));
    assert!(events.iter().any(|e| matches!(
        e,
        HostedEvent::Permission {
            decision: HostedPermissionDecision::Granted,
            ..
        }
    )));
    let (end, events) = interaction(Review::DifferentInput, false, false);
    assert!(matches!(end,HostedTurnEnd::Completed(answer) if answer=="denied"));
    assert!(events.iter().any(|e| matches!(
        e,
        HostedEvent::Permission {
            decision: HostedPermissionDecision::Denied,
            ..
        }
    )));
}

#[test]
fn stopping_after_staging_withdraws_the_exact_proposal_and_records_the_native_cancellation() {
    for withdrawal_fails in [false, true] {
        let (end, events) = interaction(Review::Pending { withdrawal_fails }, false, false);
        assert!(matches!(events.as_slice(),[
            HostedEvent::ProcessStarted{..},HostedEvent::TextDelta(_),
            HostedEvent::Permission{decision:HostedPermissionDecision::Requested,id:first,..},
            HostedEvent::Permission{decision:HostedPermissionDecision::Cancelled,id:last,..}
        ] if first == last));
        if withdrawal_fails {
            assert!(matches!(end, HostedTurnEnd::Unresolved(_)));
        } else {
            assert!(matches!(end, HostedTurnEnd::Interrupted(_)));
        }
    }
}
