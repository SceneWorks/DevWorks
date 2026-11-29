use super::auto_routing::{AutoWire, seed_auto, systemone_ports};
use super::*;
use devworks_adapters::storage::sqlite::{
    SqliteConfig, SqliteStore, managed_profiles::SqliteManagedProfiles,
};
use devworks_core::{
    protocol::provider::Digest,
    services::{
        evals::managed_profile::{Arm, ManagedEffectRef},
        router::InferenceRouter,
    },
};
use devworks_engine::trials::{
    FrozenTrial, Grade, TrialCase, native::managed_effect::ManagedResponse,
};

#[test]
fn managed_classifier_dispatch_and_replay_share_the_native_parent_charge() {
    let _serial = native_runtime_case();
    let h = Harness::new();
    let mut cfg = SqliteConfig::new(
        h.root.clone(),
        h.clock(),
        h.ids.clone(),
        ActorId(id("host")),
    );
    cfg.running_image = Some(Digest::try_from("d".repeat(64)).unwrap());
    let store = Arc::new(SqliteStore::open(cfg).unwrap());
    seed(&h);
    let f = Fx::over(h, store);
    seed_auto(&f, false);
    let wire = Arc::new(AutoWire::default());
    let ports = systemone_ports(&f, wire.clone());
    runtime().block_on(async {
        let app=boot(ports).await.unwrap();
        let owner=app.trial_executor("git".into(),Arc::new(devworks_adapters::git_transport::NativeGitTransportFiles)).unwrap();
        let human=f.user.clone().with_lineage(Some(ProjectId(id("project-a"))),None,None);
        f.tx(|_,tx|{
            let key="routing.managedAuto";
            let scope=ConfigScope::Workspace;
            let base=tx.configuration().current(&scope,"settings")?.map_or(1,|h|h.revision);
            tx.configuration().stage(NewProposal{id:id("managed-proposal"),scope,namespace:"settings".into(),base_revision:base,author:ActorId(id("agent-a")),
                body:json!({"entries":[{"key":key,"value":{"schema":devworks_core::settings::catalog::descriptor(key).unwrap().schema_ref(),"value":true}}]})})?;
            Ok(())
        });
        applied(&f.start(&f.user,"root-i",1,1));
        let activation=f.launch("managed-source");
        let agents=AgentService::new(f.h.ids.clone(),f.service.clone());
        let host=principal(&*f.store,"host",PrincipalKind::Host);
        let primary=f.tx(move|_,tx|Ok(agents.materialize_primary(tx,&host,&activation.id,activation.owner_epoch).unwrap()));
        let scope=read(&*f.store,|s|s.runs().agent_assignment_context(&primary.assignment_id)).unwrap();
        let case=FrozenTrial::freeze(TrialCase{source:"recorded assignment".into(),captured_at_ms:1,task:scope.brief,
            files:Default::default(),new_paths:Default::default(),read_only:true,checks_pass:true,review_approved:false,
            grade:Grade{expected_answer:"private grading answer".into(),accepted_answers:vec![],expected_files:Default::default(),require_delivery:false,private_resources:Default::default()}}).unwrap();
        let profiles=owner.managed_assignments(Arc::new(SqliteManagedProfiles::new(f.h.root.clone(),f.h.clock(),f.h.ids.clone())),f.h.ids.clone());
        let profile=Arc::new(profiles.open(&human,id("managed-campaign"),id("managed-proposal"),primary.assignment_id.clone(),&case,id("check"),Arm::Candidate,1).await.unwrap());
        profile.revalidate().await.expect("active parent and private assignment");
        let _=profile.classifier_context().await.expect("frozen native classifier material");
        write(profile.store().as_ref(),{let actor=profile.actor().clone();move |tx|devworks_core::services::router::auto_routing::current_authority(tx,&actor)}).expect("private native authority");
        let ctrl=ControlService::new(f.h.ids.clone());
        write(profile.store().as_ref(), {let actor=profile.actor().clone(); move |tx|{
            let assignment=tx.runs().assignment(actor.assignment_id().unwrap())?.unwrap();
            let activation=tx.runs().activation(assignment.execution_id.as_ref().unwrap())?.unwrap();
            ctrl.begin_turn(tx,&assignment.session_id,&assignment.id,&activation.id,activation.owner_epoch)?.map_err(|_|StorageError::ScopeDenied)
        }}).expect("real private native turn");
        let source=profile.capture_classifier(&Cancellation::new()).await.unwrap();
        let session=profile.actor().session_id().unwrap().clone();
        let allocator=InferenceRouter::new(f.h.ids.clone(),f.h.clock(),Arc::new(profile.selection().clone()));
        let selected=write(profile.store().as_ref(),{let local=session.clone();move|tx|{
            allocator.auto_low_candidates(tx,&local,&[format!("context:{}",source.material.byte_length.get()+16)],false,&[])?.map_err(|_|StorageError::ScopeDenied)
        }}).unwrap();
        let ref_for=|i:usize|ManagedEffectRef::Low{local_session:session.clone(),candidate_id:selected[i].model_id.clone(),candidate_revision:Revision::new(selected[i].model_revision).unwrap(),ordinal:selected[i].ordinal};
        assert!(owner.managed_effect(profile.clone(),ref_for(1),Cancellation::new()).await.is_err());
        assert_eq!(wire.requests.lock().unwrap().len(),0);
        let a=owner.managed_effect(profile.clone(),ref_for(0),Cancellation::new()).await.unwrap();
        assert!(matches!(a.response,ManagedResponse::Unusable{..}));
        let b=owner.managed_effect(profile.clone(),ref_for(1),Cancellation::new()).await.unwrap();
        assert!(matches!(&b.response,ManagedResponse::Tier{tier} if json!(tier)=="High"));
        let replay=owner.managed_effect(profile.clone(),ref_for(1),Cancellation::new()).await.unwrap();
        assert_eq!(json!(b),json!(replay));
        assert_ne!(a.attempt,b.attempt);
        let requests=wire.requests.lock().unwrap().clone();
        assert_eq!(requests.len(),2);
        assert!(!json!(requests).to_string().contains("private grading answer"));
        assert!(json!(requests).to_string().contains("Assigned role"));
        assert_eq!(read(&*f.store,|s|s.router().session_pin(&session)),None);
        app.shutdown().await;
    });
}
