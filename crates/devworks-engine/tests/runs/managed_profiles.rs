use super::*;
use devworks_adapters::storage::sqlite::{
    SqliteConfig, SqliteStore, managed_profiles::SqliteManagedProfiles,
};
use devworks_core::{
    protocol::{
        Counter,
        provider::Digest,
        support::{BoundedList, BoundedText},
    },
    services::{
        artifacts::{ArtifactService, version_ref},
        evals::managed_profile::Arm,
        router::InferenceRouter,
    },
};
use devworks_engine::agent_turns::initial_context;
use devworks_engine::trials::{
    FrozenTrial, Grade, TrialCase, native::managed_assignment::ManagedAssignments,
};

fn profile_fixture() -> (
    Fx,
    Arc<ArtifactService>,
    InvocationContext,
    InvocationContext,
) {
    let h = Harness::new();
    let mut config = SqliteConfig::new(
        h.root.clone(),
        h.clock(),
        h.ids.clone(),
        ActorId(id("host")),
    );
    config.running_image = Some(Digest::try_from("e".repeat(64)).unwrap());
    let store = Arc::new(SqliteStore::open(config).unwrap());
    seed(&h);
    let f = Fx::over(h, store);
    let files = Arc::new(ArtifactService::new(
        Arc::new(NativeArtifactFiles::new(
            f.h.root.clone(),
            f.h.root.join("cache"),
        )),
        Arc::new(HostArtifactSources::new(f.h.clock(), f.h.ids.clone())),
        Arc::new(NativeFilesystem::new()),
        f.h.clock(),
        f.h.ids.clone(),
    ));
    let host = principal(&*f.store, "host", PrincipalKind::Host);
    let person = f
        .user
        .clone()
        .with_lineage(Some(ProjectId(id("project-a"))), None, None);
    f.tx({
        let host=host.clone();
        move |_,tx|{
            devworks_core::services::settings::mirror_role_instructions(tx,&host,&ConfigScope::Project(ProjectId(id("project-a"))),AgentRole::Worker,"Inspect the invoice and answer precisely.",json!({"fixture":true})).unwrap();
            let key="routing.managedAuto";
            tx.configuration().stage(NewProposal{id:id("managed-change"),scope:ConfigScope::Workspace,namespace:"settings".into(),base_revision:1,author:ActorId(id("agent-a")),
                body:json!({"entries":[{"key":key,"value":{"schema":devworks_core::settings::catalog::descriptor(key).unwrap().schema_ref(),"value":true}}]})})?;
            Ok(())
        }
    });
    seed_local_route(&f);
    (f, files, host, person)
}

fn profile_owner(f: &Fx, files: &Arc<ArtifactService>) -> ManagedAssignments {
    ManagedAssignments::new(
        f.store.clone(),
        files.clone(),
        Arc::new(InferenceRouter::new(
            f.h.ids.clone(),
            f.h.clock(),
            Arc::new(
                devworks_core::services::router::connections::ConnectionService::new(
                    f.h.ids.clone(),
                    f.h.clock(),
                    f.store.clone(),
                    Arc::new(devworks_core::ports::http::NoNetwork),
                    Arc::new(devworks_core::ports::secrets::SessionSecrets::new()),
                    Arc::new(super::plan_review_tests::FixtureEntropy),
                ),
            ),
        )),
        Arc::new(SqliteManagedProfiles::new(
            f.h.root.clone(),
            f.h.clock(),
            f.h.ids.clone(),
        )),
        f.h.ids.clone(),
    )
}

#[test]
fn managed_profile_uses_actual_primary_and_delegated_entitled_assignment() {
    check_managed_assignment(AssignmentProbe::Lineage);
}

#[test]
fn deleting_the_original_redirect_version_invalidates_even_with_a_live_successor() {
    check_managed_assignment(AssignmentProbe::DeleteOriginal);
}

#[test]
fn authorized_restart_rebinds_the_same_native_assignment_and_consumes_the_exact_hold() {
    check_managed_assignment(AssignmentProbe::Restart);
}

enum AssignmentProbe {
    Lineage,
    DeleteOriginal,
    Restart,
}

fn check_managed_assignment(probe: AssignmentProbe) {
    let (f, files, host, person) = profile_fixture();
    let b = b"bounded, independently entitled invoice attachment";
    let stage = Arc::new(
        files
            .stage_host_bytes(&*f.store, b, json!({"fixture":"invoice"}))
            .unwrap()
            .unwrap(),
    );
    let original = f.tx({
        let files = files.clone();
        let stage = stage.clone();
        move |_, tx| {
            let v = files.commit_project_attachment(
                tx,
                &stage,
                ProjectId(id("project-a")),
                "Invoice",
                "text/plain",
                json!({"owner":"invoice issuer"}),
            )?;
            Ok(version_ref(&v))
        }
    });
    files.settle_host_bytes(&*f.store, &stage, true);
    applied(&f.start(&f.user, "root-i", 1, 1));
    applied(&f.command(&f.user,"runs.redirect",json!({"mode":"Command","protocol":PROTOCOL,"requestKey":f.key(),"body":{"kind":"runs.redirect","rootId":"root-i","expectedControlRevision":f.control("root-i").revision.to_string(),"message":"Use the attached invoice","attachments":[original]}})));
    let activation = f.launch("source-supervisor");
    let agents = Arc::new(AgentService::new(f.h.ids.clone(), f.service.clone()));
    let primary = f.tx({
        let agents = agents.clone();
        let act = activation.clone();
        let host = host.clone();
        move |_, tx| {
            Ok(agents
                .materialize_primary(tx, &host, &act.id, act.owner_epoch)
                .unwrap())
        }
    });
    let parent_session = read(&*f.store, |s| {
        let row = s.runs().assignment(&primary.assignment_id)?.unwrap();
        s.sessions().session(&row.session_id)
    })
    .unwrap();
    let coordinator = devworks_core::context::HostIngress::new(&*f.store)
        .context(
            parent_session.agent_id,
            PrincipalKind::Agent,
            id("coordinator-turn"),
            id("agent-turn"),
            Counter::new(f.store.info().restore_epoch).unwrap(),
            Revision::new(1).unwrap(),
        )
        .with_session(parent_session.id)
        .with_lineage(
            person.project_id().cloned(),
            Some(rid("root-i")),
            Some(primary.assignment_id.clone()),
        )
        .with_activation(activation.id.clone(), activation.owner_epoch);
    let child = f.tx({
        let agents = agents.clone();
        let host = host.clone();
        let activation = activation.clone();
        move |_, tx| {
            let control = devworks_core::services::runs::control_of(tx.runs(), &rid("root-i"))?;
            let child = agents
                .delegate(
                    tx,
                    &coordinator,
                    &devworks_core::operations::agents::DelegateInput {
                        hosted_agent: None,
                        root_id: rid("root-i"),
                        expected_control_revision: Revision::new(control.revision).unwrap(),
                        task_ids: BoundedList(vec![id("root-i")]),
                        role_id: id("worker"),
                        instruction: BoundedText("Review the attached invoice.".into()),
                        source_checkpoint_id: None,
                    },
                )
                .unwrap();
            Ok(agents
                .activate_child(
                    tx,
                    &host,
                    &child.assignment_id,
                    &activation.id,
                    activation.owner_epoch,
                )
                .unwrap()
                .unwrap())
        }
    });
    let nested = f.tx({
        let host = host.clone();
        let agents = agents.clone();
        let store = f.store.clone();
        let parent = child.assignment_id.clone();
        let reference = original.clone();
        move |_, tx| {
            let row = tx.runs().assignment(&parent)?.unwrap();
            let session = tx.sessions().session(&row.session_id)?.unwrap();
            let ctx = devworks_core::context::HostIngress::new(&*store)
                .context(
                    session.agent_id,
                    PrincipalKind::Agent,
                    id("nested-source"),
                    id("agent-turn"),
                    Counter::new(store.info().restore_epoch).unwrap(),
                    Revision::new(1).unwrap(),
                )
                .with_session(session.id)
                .with_lineage(
                    Some(ProjectId(id("project-a"))),
                    Some(rid("root-i")),
                    Some(parent.clone()),
                )
                .with_activation(activation.id.clone(), activation.owner_epoch);
            let checkpoint = devworks_core::services::agents::checkpoint_assignment(
                tx,
                &ctx,
                &devworks_core::operations::agents::CheckpointInput {
                    assignment_id: parent,
                    expected_revision: Revision::new(row.revision).unwrap(),
                    transcript_sequence: Counter::new(0).unwrap(),
                    content: reference,
                },
            )
            .unwrap();
            let control = devworks_core::services::runs::control_of(tx.runs(), &rid("root-i"))?;
            let mut input = devworks_core::operations::agents::DelegateInput {
                hosted_agent: None,
                root_id: rid("root-i"),
                expected_control_revision: Revision::new(control.revision).unwrap(),
                task_ids: BoundedList(vec![id("root-f")]),
                role_id: id("worker"),
                instruction: BoundedText("Verify the retained invoice checkpoint.".into()),
                source_checkpoint_id: Some(checkpoint.id),
            };
            assert!(agents.delegate(tx, &ctx, &input).is_err());
            input.task_ids = BoundedList(vec![id("root-i")]);
            let agent = agents.delegate(tx, &ctx, &input).unwrap();
            Ok(agents
                .activate_child(
                    tx,
                    &host,
                    &agent.assignment_id,
                    &activation.id,
                    activation.owner_epoch,
                )
                .unwrap()
                .unwrap())
        }
    });
    let owner = profile_owner(&f, &files);
    let run = runtime();
    for (i, agent) in [primary, child, nested].into_iter().enumerate() {
        let source = read(&*f.store, |s| {
            s.runs().agent_assignment_context(&agent.assignment_id)
        })
        .unwrap();
        let case = FrozenTrial::freeze(TrialCase {
            source: "issued assignment".into(),
            task: source.brief.clone(),
            captured_at_ms: 1,
            files: Default::default(),
            source_files: Default::default(),
            new_paths: Default::default(),
            read_only: true,
            checks_pass: true,
            review_approved: false,
            grade: Grade {
                expected_answer: "hidden answer".into(),
                accepted_answers: vec![],
                expected_files: Default::default(),
                require_delivery: false,
                private_resources: Default::default(),
            },
        })
        .unwrap();
        let campaign = id(&format!("production-managed-{i}"));
        let mut initial = None;
        for arm in [Arm::Baseline, Arm::Candidate] {
            let profile = run
                .block_on(owner.open(
                    &person,
                    campaign.clone(),
                    id("managed-change"),
                    agent.assignment_id.clone(),
                    &case,
                    id("check"),
                    arm,
                    1,
                ))
                .unwrap();
            let profile = if matches!(probe, AssignmentProbe::Restart) && arm == Arm::Candidate {
                let (activation, _) = profile.actor().activation().unwrap();
                let previous = activation.clone();
                let identity = profile.store().info().store_id;
                let assignment = profile.agent().assignment_id.clone();
                let old_generation = read(&**profile.store(), |s| s.runs().assignment(&assignment))
                    .unwrap()
                    .generation;
                drop(profile);
                let reopen = || {
                    run.block_on(owner.open(
                        &person,
                        campaign.clone(),
                        id("managed-change"),
                        agent.assignment_id.clone(),
                        &case,
                        id("check"),
                        arm,
                        1,
                    ))
                    .unwrap()
                };
                let profile = Arc::new(reopen());
                assert!(run.block_on(profile.revalidate()).is_err());
                let request = run.block_on(profile.restart_request()).unwrap();
                assert_eq!(request.child, identity);
                assert_eq!(request.previous_activation, previous);
                assert!(
                    run.block_on(profile.continue_before_first_effect(&host, &request))
                        .is_err()
                );
                let mut stale = request.clone();
                stale.control_revision += 1;
                assert!(
                    run.block_on(profile.continue_before_first_effect(&person, &stale))
                        .is_err()
                );
                // A stopped profile is independently reopenable after the durable hold was displayed.
                drop(profile);
                let profile = Arc::new(reopen());
                let request = run.block_on(profile.restart_request()).unwrap();
                let resumed = run
                    .block_on(profile.continue_before_first_effect(&person, &request))
                    .unwrap();
                assert!(
                    run.block_on(profile.continue_before_first_effect(&person, &request))
                        .is_err()
                );
                assert_eq!(resumed.store().info().store_id, identity);
                assert_eq!(resumed.agent().assignment_id, assignment);
                let current = resumed.actor().activation().unwrap().0;
                assert_ne!(current, &previous);
                let row = read(&**resumed.store(), |s| s.runs().assignment(&assignment)).unwrap();
                assert_eq!(row.execution_id.as_ref(), Some(current));
                assert!(row.generation > old_generation);
                let hold = read(&**resumed.store(), |s| {
                    s.runs().blocker(&request.hold.hold_id.0)
                })
                .unwrap();
                assert_eq!(
                    hold.state,
                    devworks_core::ports::storage::BlockerState::Cleared
                );
                let authority = &hold.clearance["clearedWith"];
                assert_eq!(authority["principalKind"], "Host");
                let grant_id = Id::new(authority["resumeGrant"].as_str().unwrap()).unwrap();
                let grant = read(&**resumed.store(), |s| s.grants().grant(&grant_id)).unwrap();
                assert_eq!(grant.uses_remaining, Some(0));
                assert!(!grant.active);
                assert!(grant.authority_source.starts_with("managed-restart:"));
                let resumed = Arc::new(resumed);
                let check = resumed.clone();
                f.tx(move |_, tx| {
                    let handoff = check.restart_lineage(tx)?.unwrap();
                    assert_eq!(handoff.previous_assignment, handoff.assignment);
                    assert_eq!(handoff.previous_session, handoff.session);
                    assert_ne!(handoff.previous_activation, handoff.activation);
                    assert_eq!(
                        grant.authority_source,
                        format!("managed-restart:{}", handoff.authorization.as_str())
                    );
                    Ok(())
                });

                Arc::try_unwrap(resumed).ok().expect("sole profile owner")
            } else {
                profile
            };
            run.block_on(profile.revalidate()).unwrap();
            let actual =
                initial_context(&**profile.store(), profile.actor(), profile.agent()).unwrap();
            let encoded = json!(actual);
            assert_eq!(initial.get_or_insert_with(|| encoded.clone()), &encoded);
            assert!(encoded.to_string().contains("Use the attached invoice"));
            assert!(
                actual
                    .instructions
                    .iter()
                    .any(|t| t.text == source.role_instructions)
            );
            assert!(!encoded.to_string().contains("hidden answer"));
            if i == 1 {
                assert!(encoded.to_string().contains("Review the attached invoice."));
                assert!(encoded.to_string().contains("Assigned task IDs"));
            }
            let local_ref = read(&**profile.store(), |s| {
                let row = s
                    .runs()
                    .instructions(profile.actor().root_id().unwrap(), 0, 5)?
                    .remove(0);
                Ok(
                    serde_json::from_value::<Vec<devworks_core::protocol::provider::ArtifactRef>>(
                        row.attachments,
                    )
                    .unwrap()
                    .remove(0),
                )
            });
            assert_ne!(local_ref.artifact_id, original.artifact_id);
            assert_eq!(
                profile
                    .artifacts()
                    .read_exact(&**profile.store(), profile.actor(), &local_ref, 4096)
                    .unwrap()
                    .0,
                b
            );
            if matches!(probe, AssignmentProbe::DeleteOriginal) {
                let profile = Arc::new(profile);
                let initial = profile.clone();
                f.tx(move |_, tx| initial.authorize_parent(tx));
                let reference = original.clone();
                f.tx(move |_, tx| {
                    let mut successor = tx.artifacts().version(&reference.version_id)?.unwrap();
                    successor.id = id("live-invoice-v2");
                    successor.version_no += 1;
                    tx.artifacts().insert_version(&successor)?;
                    let now = tx.now_ms();
                    tx.artifacts()
                        .tombstone_version(&reference.version_id, now)?;
                    assert!(tx.artifacts().version(&successor.id)?.unwrap().live());
                    Ok(())
                });
                assert!(run.block_on(profile.revalidate()).is_err());
                f.tx(move |_, tx| {
                    assert!(profile.authorize_parent(tx).is_err());
                    Ok(())
                });
                return;
            }
            if i == 2 {
                let check = read(&**profile.store(), |s| {
                    let leaf = s
                        .runs()
                        .assignment(&profile.agent().assignment_id)?
                        .unwrap();
                    let p = s.runs().assignment(&leaf.parent_id.unwrap())?.unwrap();
                    let root = s.runs().assignment(&p.parent_id.unwrap())?.unwrap();
                    assert!(root.parent_id.is_none());
                    let record: devworks_core::protocol::records::CheckpointRecord =
                        serde_json::from_value(p.checkpoint.unwrap()).unwrap();
                    let child = s
                        .runs()
                        .agent_assignment_context(&profile.agent().assignment_id)?
                        .unwrap();
                    assert_eq!(child.source_checkpoint_id, Some(record.id));
                    Ok(record.content)
                });
                assert_eq!(check, original);
                assert_eq!(
                    profile
                        .artifacts()
                        .read_exact(&**profile.store(), profile.actor(), &check, 4096)
                        .unwrap()
                        .0,
                    b
                );
            }
            if i == 2 && arm == Arm::Candidate {
                let artifact = original.artifact_id.clone();
                f.tx(move |_, tx| {
                    let mut v = tx.artifacts().artifact(&artifact)?.unwrap();
                    v.scope_revision += 1;
                    v.revision += 1;
                    v.scope = ArtifactScope::Project(ProjectId(id("project-b")));
                    tx.artifacts().update_artifact(&v)
                });
                assert!(run.block_on(profile.revalidate()).is_err());
            }
        }
    }
}

#[path = "managed_review_witness.rs"]
mod managed_review_witness;
pub(super) use managed_review_witness::{pin as pin_reviewer, record_report};

fn request_source(
    tx: &mut dyn WriteTransaction,
    who: &InvocationContext,
) -> Result<(), StorageError> {
    use devworks_core::{
        ports::IdKind,
        protocol::{AttemptId, provider::TranscriptBody},
        services::sessions::{
            transcript::{BatchOutcome, SessionBatch, SessionWriter},
            turn::batch_of,
        },
    };
    let session = tx.sessions().session(who.session_id().unwrap())?.unwrap();
    let response = TranscriptBody::AssistantAttempt {
        request_id: id("scripted-source-request"),
        attempt_id: AttemptId(id("source-attempt")),
        interrupted: false,
        visible_text: r#"{"needsSource":true,"findings":[]}"#.into(),
    };
    let batch = batch_of(
        &session.id,
        tx.new_id(IdKind::TranscriptBatch),
        session.context_epoch,
        session.next_sequence,
        vec![response],
        || tx.new_id(IdKind::TranscriptEntry),
    );
    match SessionWriter::append_in(tx, who, &SessionBatch::entries(batch))? {
        BatchOutcome::Accepted(_) => Ok(()),
        e => panic!("{e:?}"),
    }
}

#[test]
fn managed_profile_uses_actual_specialized_plan_review_and_rejects_supersession() {
    for change in [
        PlanChange::Superseded,
        PlanChange::RevokedView,
        PlanChange::RevokedArtifact,
        PlanChange::ParentComplete,
        PlanChange::AccountDrift,
    ] {
        check_plan_profile(change);
    }
}
#[test]
fn an_unsent_plan_reviewer_restarts_in_a_fresh_native_review_session() {
    check_plan_profile(PlanChange::Restart);
}

#[derive(Clone, Copy)]
enum PlanChange {
    Restart,
    Superseded,
    RevokedView,
    RevokedArtifact,
    ParentComplete,
    AccountDrift,
}
pub(super) fn plan_source_case(
    f: &Fx,
    files: &ArtifactService,
    host: &InvocationContext,
    person: &InvocationContext,
    app: &devworks_engine::Runtime,
    approve: bool,
) -> (
    devworks_core::protocol::records::AgentRecord,
    FrozenTrial,
    String,
    Id,
) {
    use devworks_core::services::work::{
        model::{PendingPlan, plan_digest},
        plan_review::next_target,
    };
    super::plan_review_tests::seed_source(f, app);
    // Native review permits a partial set of published views across a multi-repository plan.
    f.tx(|_, tx| {
        let first = id("review-repository");
        let mut second = tx.projects().repository(&first)?.unwrap();
        second.id = id("repository-without-index");
        second.location.push_str("-unindexed");
        second.primary = false;
        tx.projects().insert_repository(&second)?;
        let both = [first, second.id];
        tx.projects()
            .set_members(&ProjectId(id("project-a")), &both)?;
        tx.work().set_work_repositories(&id("root-f"), &both)
    });
    let reference = files
        .publish_evidence(
            &*f.store,
            devworks_core::services::artifacts::evidence::Evidence {
                scope: ArtifactScope::Project(ProjectId(id("project-a"))),
                producer: person.principal().clone(),
                principal_kind: "Human".into(),
                agent_session: None,
                root: None,
                assignment: None,
                title: "Plan".into(),
                media_type: "text/plain".into(),
                tags: vec![],
                source: json!({"kind":"TestPlan"}),
            },
            b"Preserve the committed invoice.",
            |_, _| Ok(()),
        )
        .unwrap()
        .0;
    let plan_artifact = reference.artifact_id.clone();
    let draft=serde_json::from_value(json!({"content":reference,"repositoryIds":["review-repository","repository-without-index"],"acceptance":[],"goals":[],"acceptanceTests":[],"requirements":[{"id":"E1","statement":"Recover the invoice after restart","status":"Confirmed","coveredByTaskIds":[]}]})).unwrap();
    let digest = plan_digest(&draft);
    let pending = serde_json::to_value(PendingPlan {
        digest: digest.clone(),
        draft,
        budget: None,
        review_required: true,
    })
    .unwrap();
    f.tx(move |_, tx| {
        tx.work().put_feature_plan(
            &StoredFeaturePlan {
                feature_id: id("root-f"),
                revision: 1,
                approved: None,
                approved_by: None,
                approved_at_ms: None,
                pending: Some(pending),
                pending_revision: Some(1),
            },
            None,
        )
    });
    if approve {
        let proposal=applied(&app.command(person,"features.request_plan_approval",json!({"mode":"Command","protocol":PROTOCOL,"requestKey":f.key(),"body":{"kind":"features.request_plan_approval","featureId":"root-f","expectedRevision":"1","planRevision":"1","planDigest":digest}}).to_string().as_bytes()).unwrap());
        applied(&app.record_human_decision(person,json!({"mode":"Command","protocol":PROTOCOL,"schemaRevision":3,"requestKey":f.key(),"body":{"kind":"approvals.record_human_decision","proposalId":proposal["id"],"expectedRevision":proposal["revision"],"contentDigest":proposal["contentDigest"],"decision":"Approve","rationale":"Approve the exact retained invoice plan."}}).to_string().as_bytes()).unwrap());
    }
    let work = read(&*f.store, |s| s.work().work(&id("root-f"))).unwrap();
    applied(&f.start(&f.user, "root-f", work.revision, 1));
    let act = f.launch("source-supervisor");
    let agents = Arc::new(AgentService::new(f.h.ids.clone(), f.service.clone()));
    let child = f.tx({
        let agents = agents.clone();
        let store = f.store.clone();
        let host = host.clone();

        move |_, tx| {
            let parent = agents
                .materialize_primary(tx, &host, &act.id, act.owner_epoch)
                .unwrap();
            let row = tx.runs().assignment(&parent.assignment_id)?.unwrap();
            let session = tx.sessions().session(&row.session_id)?.unwrap();
            let ctx = devworks_core::context::HostIngress::new(&*store)
                .context(
                    session.agent_id,
                    PrincipalKind::Agent,
                    id("source-turn"),
                    id("agent-turn"),
                    Counter::new(store.info().restore_epoch).unwrap(),
                    Revision::new(1).unwrap(),
                )
                .with_session(session.id)
                .with_lineage(
                    Some(ProjectId(id("project-a"))),
                    Some(rid("root-f")),
                    Some(parent.assignment_id),
                )
                .with_activation(act.id.clone(), act.owner_epoch);
            let (target, existing) =
                next_target(tx, &id("root-f"), &act.id, act.owner_epoch)?.unwrap();
            assert!(existing.is_none());
            let review = agents.delegate_plan_review(tx, &ctx, &target).unwrap();
            Ok(agents
                .activate_child(tx, &host, &review.assignment_id, &act.id, act.owner_epoch)
                .unwrap()
                .unwrap())
        }
    });
    let source = read(&*f.store, |s| {
        s.runs().agent_assignment_context(&child.assignment_id)
    })
    .unwrap();
    let case = FrozenTrial::freeze(TrialCase {
        source: "Real independent review".into(),
        task: source.brief,
        captured_at_ms: 1,
        files: Default::default(),
        source_files: [(
            "review-repository".into(),
            [
                ("lib.rs".into(), "fn captured_rebuild_contract() {}".into()),
                ("changed.rs".into(), "fn approved_other_bytes() {}".into()),
            ]
            .into(),
        )]
        .into(),
        new_paths: Default::default(),
        read_only: true,
        checks_pass: true,
        review_approved: false,
        grade: Grade {
            expected_answer: "private plan grade".into(),
            accepted_answers: vec![],
            expected_files: Default::default(),
            require_delivery: false,
            private_resources: Default::default(),
        },
    })
    .unwrap();
    (child, case, digest, plan_artifact)
}
fn check_plan_profile(change: PlanChange) {
    let _native = native_runtime_case();
    let (f, files, host, person) = profile_fixture();
    let run = runtime();
    let app = Arc::new(run.block_on(super::plan_review_tests::source_runtime(&f)));
    let agents = Arc::new(AgentService::new(f.h.ids.clone(), f.service.clone()));
    let (child, case, digest, plan_artifact) = plan_source_case(
        &f,
        &files,
        &host,
        &person,
        &app,
        matches!(change, PlanChange::AccountDrift),
    );
    let owner = profile_owner(&f, &files);
    let mut profiles = Vec::new();
    for arm in [Arm::Baseline, Arm::Candidate] {
        let p = run
            .block_on(owner.open(
                &person,
                id("plan-review-test"),
                id("managed-change"),
                child.assignment_id.clone(),
                &case,
                id("check"),
                arm,
                1,
            ))
            .unwrap();
        if matches!(change, PlanChange::AccountDrift) {
            let slot = read(&**p.store(), |s| {
                s.work().feature_plan(&p.actor().root_id().unwrap().0)
            })
            .unwrap();
            assert!(
                slot.approved.is_none() && slot.approved_by.is_none() && slot.pending.is_some()
            );
            let generation = p
                .selection()
                .connection_generation(&id("watch-connection"))
                .unwrap();
            assert_eq!(generation.account, 1);
            assert_eq!(p.selection().model_revision(&id("watch-model")), Some(1));
            let router = InferenceRouter::new(
                f.h.ids.clone(),
                f.h.clock(),
                Arc::new(p.selection().clone()),
            );
            let route = read(&**p.store(), |s| {
                router.trial_tier_route(s, "routing.tierHigh.members", vec![id("watch-model")], 0)
            });
            assert_eq!(route.model_id, id("watch-model"));
            assert_eq!(route.connection_id, id("watch-connection"));
            let row = read(&**p.store(), |s| {
                s.router().connection(&route.connection_id)
            })
            .unwrap();
            assert!(row.credential_ref.is_none() && row.account_digest.is_none() && !row.enabled);
        }
        let context = serde_json::to_string(&run.block_on(p.agent_context()).unwrap()).unwrap();
        assert!(
            context.contains(&digest)
                && context.contains("Preserve the committed invoice.")
                && context.contains("Recover the invoice after restart")
        );
        assert!(!context.contains("private plan grade"));
        assert_ne!(p.agent_input(), p.classifier_input());
        let classifier = run.block_on(p.classifier_rendered_context()).unwrap();
        let classifier = json!(classifier).to_string();
        assert!(
            classifier.contains("Rubric version")
                && classifier.contains("Assigned role: PlanReviewer")
        );
        assert!(classifier.contains("Project:") && classifier.contains("Work:"));
        assert!(
            !classifier.contains("private plan grade")
                && !classifier.contains("reviewedPlanDigest")
        );
        assert_ne!(p.classifier_rendered_input(), p.classifier_input());
        run.block_on(p.revalidate()).unwrap();
        profiles.push(Arc::new(p));
    }
    if matches!(change, PlanChange::Restart) {
        let profile = profiles.pop().unwrap();
        let previous = profile.agent().assignment_id.clone();
        let session = profile.actor().session_id().unwrap().clone();
        let case_key = profile.key().clone();
        drop(profile);
        let p = Arc::new(
            run.block_on(owner.open(
                &person,
                id("plan-review-test"),
                id("managed-change"),
                child.assignment_id.clone(),
                &case,
                id("check"),
                Arm::Candidate,
                1,
            ))
            .unwrap(),
        );
        let request = run.block_on(p.restart_request()).unwrap();
        let resumed = run
            .block_on(p.continue_before_first_effect(&person, &request))
            .unwrap();
        assert_eq!(resumed.key(), &case_key);
        assert_ne!(resumed.actor().session_id(), Some(&session));
        assert_ne!(resumed.agent().assignment_id, previous);
        let status = read(&**resumed.store(), |s| s.runs().assignment(&previous)).unwrap();
        assert_eq!(
            status.state,
            devworks_core::ports::storage::AssignmentState::Superseded
        );
        let actor = resumed.actor();
        let (activation, epoch) = actor.activation().unwrap();
        let current = read(&**resumed.store(), |s| {
            devworks_core::services::work::plan_review::owns_attempt(
                s.work(),
                &actor.root_id().unwrap().0,
                actor.assignment_id().unwrap(),
                actor.session_id().unwrap(),
                activation,
                epoch,
            )
        });
        assert!(current);
        run.block_on(resumed.revalidate()).unwrap();
        assert!(
            json!(run.block_on(resumed.agent_context()).unwrap())
                .to_string()
                .contains("Preserve the committed invoice.")
        );
        run.block_on(app.shutdown());
        return;
    }
    assert_eq!(profiles[0].agent_input(), profiles[1].agent_input());
    let original = profiles[0].clone();
    f.tx(move |_, tx| original.authorize_parent(tx));
    assert!(run.block_on(profiles[0].enable_plan_sources()).is_err());
    let source_reviewer = allow_plan_source(&f, &child.assignment_id);
    for p in &profiles {
        assert!(run.block_on(p.enable_plan_sources()).is_err());
        managed_review_witness::pin(p);
        let (first, first_digest) = run.block_on(p.outbound_task(0)).unwrap();
        assert!(first.tools.is_empty());
        assert_eq!(first.response_headroom, 4_000);
        assert_eq!(first.context.parameters.max_output_tokens, Some(4_000));
        assert_ne!(&first_digest, p.agent_input());
        managed_review_witness::record_report(p, &first, true);
        run.block_on(p.enable_plan_sources()).unwrap();
        let (continued, outbound_digest) = run.block_on(p.outbound_task(0)).unwrap();
        assert_eq!(first.pin, continued.pin);
        assert_eq!(first.binding, continued.binding);
        assert_ne!(first.head, continued.head);
        assert_eq!(continued.tools.len(), 1);
        assert_eq!(continued.tools[0].wire_name, "code_source_query");
        assert!(continued.context.messages.iter().flat_map(|m| &m.content).any(|item|
            matches!(item, devworks_core::providers::context::ContentBlock::Native { binding, .. }
                if binding == &first.binding)));
        let current = p.clone();
        f.tx(move |_, tx| {
            assert!(current.authorize_outbound_task(tx, &first_digest).is_err());
            current.authorize_outbound_task(tx, &outbound_digest)
        });
        assert!(
            json!(&continued.context)
                .to_string()
                .contains("Allowed view IDs: review-view-1")
        );
        assert!(
            json!(&continued.context)
                .to_string()
                .contains("Preserve the committed invoice.")
        );
        assert_eq!(
            run.block_on(p.outbound_task(0)).unwrap().0.head,
            continued.head
        );
        let query=serde_json::from_value(json!({"protocol":PROTOCOL,"queryId":"managed-review-source","scope":{"kind":"Project","projectId":p.actor().project_id()},"view":{"kind":"Exact","viewIds":["review-view-1"]},"query":{"kind":"Source","selection":{"kind":"File","repositoryId":"review-repository","path":"lib.rs","startLine":"1","endLine":"1"}},"limits":{"maxResults":10,"maxVisited":10000,"deadlineMs":5000}})).unwrap();
        let request = serde_json::to_value(&query).unwrap();
        for path in ["internal.rs", "changed.rs"] {
            let mut denied = serde_json::to_value(&query).unwrap();
            denied["query"]["selection"]["path"] = json!(path);
            let mut native = denied.clone();
            native["schemaRevision"] = json!(3);
            native["scope"]["projectId"] = json!(source_reviewer.project_id());
            let proof = app
                .query(
                    &source_reviewer,
                    "code.source",
                    native.to_string().as_bytes(),
                )
                .unwrap();
            assert!(
                json!(proof)
                    .to_string()
                    .contains("captured_rebuild_contract"),
                "normal reviewer can open {path}"
            );
            assert!(
                run.block_on(
                    p.read_plan_source(app.clone(), serde_json::from_value(denied).unwrap())
                )
                .is_err(),
                "{path} is outside the case's exact public bytes"
            );
        }
        let value = run
            .block_on(p.read_plan_source(app.clone(), query))
            .unwrap();
        assert!(
            json!(value)
                .to_string()
                .contains("captured_rebuild_contract")
        );
        let ready_for_final = if matches!(change, PlanChange::Superseded) {
            managed_review_witness::record_source_tool(p, &continued, &request, &json!(&value));
            let (next, _) = run.block_on(p.outbound_task(0)).unwrap();
            assert_eq!(next.pin, continued.pin);
            assert_eq!(next.binding, continued.binding);
            assert_ne!(next.head, continued.head);
            let blocks = next
                .context
                .messages
                .iter()
                .flat_map(|message| &message.content);
            assert!(blocks.clone().any(|item| matches!(
                item, devworks_core::providers::context::ContentBlock::ToolCall { wire_name, .. }
                    if wire_name == "code_source_query"
            )));
            assert!(blocks.clone().any(|item| matches!(
                item, devworks_core::providers::context::ContentBlock::ToolResult { content, .. }
                    if json!(content).to_string().contains("captured_rebuild_contract")
            )));
            next
        } else {
            continued
        };
        managed_review_witness::record_report(p, &ready_for_final, false);
    }
    if matches!(change, PlanChange::Superseded) {
        let prior = profiles.pop().unwrap();
        let identity = prior.store().info().store_id;
        let seal = prior.source_digest().clone();
        let session = prior.actor().session_id().unwrap().clone();
        let retained = read(&**prior.store(), |s| {
            s.sessions().provider_context_head(&session)
        })
        .unwrap();
        drop(prior);
        let recovered = run
            .block_on(owner.open(
                &person,
                id("plan-review-test"),
                id("managed-change"),
                child.assignment_id.clone(),
                &case,
                id("check"),
                Arm::Candidate,
                1,
            ))
            .unwrap();
        assert_eq!(recovered.store().info().store_id, identity);
        assert_eq!(recovered.source_digest(), &seal);
        assert!(
            run.block_on(recovered.revalidate()).is_err(),
            "a restarted child needs a newly authorized activation to send"
        );
        let after = read(&**recovered.store(), |s| {
            s.sessions().provider_context_head(&session)
        })
        .unwrap();
        assert_eq!(retained, after);
        let head = serde_json::from_value(after.artifact).unwrap();
        let bytes = recovered
            .artifacts()
            .read_exact(&**recovered.store(), recovered.actor(), &head, 64 * 1024)
            .unwrap()
            .0;
        let context = String::from_utf8(bytes).unwrap();
        assert!(
            context.contains("scripted-code-source")
                && context.contains("captured_rebuild_contract")
        );
        let recovered = Arc::new(recovered);
        assert!(run.block_on(recovered.outbound_task(0)).is_err());
        profiles.push(recovered);
    }
    // Normal completion in the child prevents another send. The parent still accepts its
    // settled effect evidence until the independent source owner changes.
    let child = profiles[0].clone();
    run.block_on(child.settle_plan_review()).unwrap();
    let parent_view_remains_external = read(&**child.store(), |s| {
        s.indexing().published(&id("review-repository"))
    });
    assert!(parent_view_remains_external.is_none());
    let outcome = read(&**child.store(), |s| {
        Ok(
            devworks_core::services::work::plan_review::target_for_assignment(
                s.work(),
                &child.actor().root_id().unwrap().0,
                child.actor().assignment_id().unwrap(),
            )?
            .unwrap()
            .0
            .outcome,
        )
    });
    assert!(matches!(
        outcome,
        devworks_core::services::work::plan_review::ReviewOutcome::Complete { findings: 0, .. }
    ));
    let completed = child.clone();
    let local_host = principal(
        &**child.store(),
        child.store().info().host_actor.0.as_str(),
        PrincipalKind::Host,
    );
    let local_agents = AgentService::new(
        f.h.ids.clone(),
        Arc::new(ControlService::new(f.h.ids.clone())),
    );
    write(&**child.store(), move |tx| {
        let (act, epoch) = completed.actor().activation().unwrap();
        local_agents
            .complete_child(
                tx,
                &local_host,
                &completed.agent().assignment_id,
                act,
                epoch,
            )
            .unwrap();
        Ok(())
    })
    .unwrap();
    assert!(run.block_on(child.revalidate()).is_err());
    f.tx(move |_, tx| child.authorize_parent(tx));
    let parent_store = f.store.clone();
    f.tx(move |_, tx| match change {
        PlanChange::Restart => unreachable!(),
        PlanChange::Superseded => {
            let mut slot = tx.work().feature_plan(&id("root-f"))?.unwrap();
            let before = slot.revision;
            slot.pending_revision = Some(2);
            slot.revision += 1;
            tx.work().put_feature_plan(&slot, Some(before))
        }
        PlanChange::RevokedView => {
            let current = tx.indexing().published(&id("review-repository"))?.unwrap();
            tx.indexing()
                .publish(
                    &id("review-repository"),
                    &id("review-view-2"),
                    current.revision,
                )
                .map(|_| ())
        }
        PlanChange::RevokedArtifact => {
            let mut row = tx.artifacts().artifact(&plan_artifact)?.unwrap();
            row.scope = ArtifactScope::Project(ProjectId(id("project-b")));
            row.scope_revision += 1;
            row.revision += 1;
            tx.artifacts().update_artifact(&row)
        }
        PlanChange::AccountDrift => {
            assert_eq!(
                tx.router()
                    .route_model(&id("watch-model"))?
                    .unwrap()
                    .revision,
                1
            );
            let mut current = tx.router().connection(&id("watch-connection"))?.unwrap();
            let prior = current.revision;
            current.account_revision += 1;
            current.revision += 1;
            tx.router()
                .put_connection(&current, Some(prior))
                .map(|_| ())
        }
        PlanChange::ParentComplete => {
            let assignment = source_reviewer.assignment_id().unwrap().clone();
            let (act, epoch) = source_reviewer.activation().unwrap();
            let host = devworks_core::context::HostIngress::new(&*parent_store).context(
                tx.store().host_actor.clone(),
                PrincipalKind::Host,
                id("finish-source"),
                id("agent-launcher"),
                Counter::new(tx.store().restore_epoch).unwrap(),
                Revision::new(1).unwrap(),
            );
            agents
                .complete_child(tx, &host, &assignment, act, epoch)
                .unwrap();
            Ok(())
        }
    });
    for p in profiles {
        assert!(run.block_on(p.revalidate()).is_err());
        assert!(run.block_on(p.settle_plan_review()).is_err());
        f.tx(move |_, tx| {
            assert!(p.authorize_parent(tx).is_err());
            Ok(())
        });
    }
    run.block_on(app.shutdown());
}

pub(super) fn allow_plan_source(f: &Fx, assignment: &AssignmentId) -> InvocationContext {
    let reviewer = read(&*f.store, |s| {
        let row = s.runs().assignment(assignment)?.unwrap();
        let session = s.sessions().session(&row.session_id)?.unwrap();
        let act = s
            .runs()
            .activation(row.execution_id.as_ref().unwrap())?
            .unwrap();
        Ok(devworks_core::context::HostIngress::new(&*f.store)
            .context(
                session.agent_id,
                PrincipalKind::Agent,
                id("review-source-turn"),
                id("agent-turn"),
                Counter::new(f.store.info().restore_epoch).unwrap(),
                Revision::new(1).unwrap(),
            )
            .with_session(session.id)
            .with_lineage(
                Some(ProjectId(id("project-a"))),
                Some(row.root_id),
                Some(row.id),
            )
            .with_activation(act.id, act.owner_epoch))
    });
    let info = f.store.info();
    let host = devworks_core::context::HostIngress::new(&*f.store).context(
        info.host_actor,
        PrincipalKind::Host,
        id("source-phase"),
        id("plan-review"),
        Counter::new(info.restore_epoch).unwrap(),
        Revision::new(1).unwrap(),
    );
    let source_reviewer = reviewer.clone();
    f.tx(move |_, tx| {
        request_source(tx, &reviewer).expect("native reviewer report");
        assert_eq!(host.principal(), &tx.store().host_actor);
        let (review, _) = devworks_core::services::work::plan_review::target_for_assignment(
            tx.work(),
            &reviewer.root_id().unwrap().0,
            reviewer.assignment_id().unwrap(),
        )?
        .unwrap();
        assert_eq!(review.source_views, vec![id("review-view-1")]);
        assert_eq!(review.session, *reviewer.session_id().unwrap());
        assert!(
            devworks_core::services::work::plan_review::report_in(tx.sessions(), &reviewer)?
                .needs_source
        );
        devworks_core::services::work::plan_review::enable_sources_in(tx, &host, &reviewer)
            .expect("source-phase transition");
        Ok(())
    });
    source_reviewer
}
