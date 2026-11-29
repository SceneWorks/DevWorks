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

#[test]
fn managed_profile_uses_actual_primary_and_delegated_entitled_assignment() {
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
            devworks_core::settings::service::mirror_role_instructions(tx,&host,&ConfigScope::Project(ProjectId(id("project-a"))),AgentRole::Worker,"Inspect the invoice and answer precisely.",json!({"fixture":true})).unwrap();
            let key="routing.managedAuto";
            tx.configuration().stage(NewProposal{id:id("managed-change"),scope:ConfigScope::Workspace,namespace:"settings".into(),base_revision:1,author:ActorId(id("agent-a")),
                body:json!({"entries":[{"key":key,"value":{"schema":devworks_core::settings::catalog::descriptor(key).unwrap().schema_ref(),"value":true}}]})})?;
            Ok(())
        }
    });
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
        move |_, tx| {
            let control = devworks_core::services::runs::control_of(tx.runs(), &rid("root-i"))?;
            let child = agents
                .delegate(
                    tx,
                    &coordinator,
                    &devworks_core::operations::agents::DelegateInput {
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
    let owner = ManagedAssignments::new(
        f.store.clone(),
        files.clone(),
        Arc::new(InferenceRouter::new(
            f.h.ids.clone(),
            f.h.clock(),
            Arc::new(devworks_core::ports::router::NoConnections),
        )),
        Arc::new(SqliteManagedProfiles::new(
            f.h.root.clone(),
            f.h.clock(),
            f.h.ids.clone(),
        )),
        f.h.ids.clone(),
    );
    let run = runtime();
    for (i, agent) in [primary, child].into_iter().enumerate() {
        let source = read(&*f.store, |s| {
            s.runs().agent_assignment_context(&agent.assignment_id)
        })
        .unwrap();
        let case = FrozenTrial::freeze(TrialCase {
            source: "issued assignment".into(),
            task: source.brief.clone(),
            captured_at_ms: 1,
            files: Default::default(),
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
            if i == 1 && arm == Arm::Candidate {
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
