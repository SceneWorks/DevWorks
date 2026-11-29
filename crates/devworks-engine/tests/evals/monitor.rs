use super::*;
use devworks_core::protocol::{EventId, Id};
use devworks_core::services::evals::failure_review::{Assessment, FailureSelection};
use devworks_core::services::evals::monitor::{Adoption, RollbackProposal, rollback_proposal};
use serde_json::Value;

fn seed_revisions(
    tx: &mut dyn WriteTransaction,
    kind: InstructionKind,
    key: &str,
    name: &str,
    scope: ConfigScope,
    revisions: Vec<(Digest, Value)>,
) -> Result<(), StorageError> {
    let mut item = StoredInstructionItem {
        id: id(key),
        kind,
        name: name.into(),
        scope,
        origin: InstructionOrigin::Harness,
        root_path: Some("instructions".into()),
        source_path: Some(name.into()),
        latest_revision: 0,
        active_revision: None,
        enabled: true,
        materialized_digest: None,
        observed_digest: None,
        present: true,
        version: 1,
        created_at_ms: T0,
        updated_at_ms: T0,
        confined_project: None,
    };
    tx.instructions().insert_instruction_item(&item)?;
    for (index, (digest, origin)) in revisions.into_iter().enumerate() {
        let revision = 1 + index as i64;
        tx.instructions().insert_instruction_revision(&StoredInstructionRevision{instruction_id:item.id.clone(),revision,content:json!({"artifactId":"text","versionId":"version","byteLength":"0","mediaType":"text/plain","sha256":digest}),content_digest:digest.as_str().into(),state:InstructionRevisionState::Approved,author:ActorId(id("host")),origin,resources:json!([]),applicability:vec![],approval_id:None,created_at_ms:T0,decided_at_ms:Some(T0),confined_project:None})?;
        item.version += 1;
        item.active_revision = Some(revision);
        item.latest_revision = revision;
        tx.instructions().update_instruction_item(&item)?;
    }
    Ok(())
}

fn setup(h: &Harness, store: &dyn ApplicationStore, confounded: bool) -> InvocationContext {
    seed_work(store);
    let ctx = comparison_context(store);
    h.advance(2);
    write(store,|tx|{
        let def=definition(&suite(),ComparisonDesign::Production);
        let suite=suite();
        let project=ProjectId(id("project"));
        tx.decisions().bind_notification_user(&ActorId(id("comparison-owner")))?;
        seed_revisions(tx,InstructionKind::Suite,"suite",&suite.name.0,ConfigScope::Workspace,vec![(digest("suite content"),json!({"suite":{"comparison":{"metrics":def.metrics,"targetMetric":"check"},"measures":[subject().subject],"checks":suite.checks,"exceptions":[]}}))])?;
        seed_revisions(tx,InstructionKind::Skill,"skill","Example skill",ConfigScope::Project(project.clone()),vec![(subject().baseline.content,json!({})),(subject().candidate.content,json!({}))])?;
        tx.history().append(NewEvent{id:EventId(id("adopted")),actor:ActorId(id("host")),project_id:Some(project),root_id:None,operation_id:None,aggregate_kind:"eval_adoption".into(),aggregate_id:"skill".into(),aggregate_revision:2,kind:"EvalSubjectAdopted".into(),payload:json!({"scope":"project:project","subject":subject()})})?;
        Ok(())
    }).unwrap();
    for n in 0..12 {
        recorded_session(store, &format!("base-{n}"), true, 1, 1);
        recorded_session(
            store,
            &format!("after-{n}"),
            false,
            2,
            if confounded { 2 } else { 1 },
        );
    }
    h.advance(5);
    ctx
}
fn regressions(store: &dyn ApplicationStore) -> Vec<EventRecord> {
    read(store, |r| {
        Ok(r.history()
            .page(
                &EventFilter::Aggregate {
                    kind: "eval_regression".into(),
                    id: "skill".into(),
                },
                0,
                50,
            )?
            .events)
    })
}

#[test]
fn monitor_qualifies_native_grades_notifies_once_and_preserves_active_revision() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        let ctx = setup(&h, &*store, false);
        // No injected suites: the production monitor resolves activated definitions itself.
        let monitor = EvalSupervisor::new(
            store.clone(),
            Arc::new(EvalService::new(h.ids.clone(), h.clock())),
            vec![],
        );
        monitor.tick().await.unwrap();
        let events = regressions(&*store);
        assert_eq!(events.len(), 1);
        let row = &events[0];
        assert_eq!(row.payload["rollback"]["operation"], "skills.rollback");
        assert_eq!(
            row.payload["rollback"]["arguments"]["expectedRevision"],
            "2"
        );
        assert_eq!(row.payload["rollback"]["arguments"]["targetRevision"], "1");
        assert_eq!(
            row.payload["comparison"]["candidate"]["reports"]
                .as_array()
                .unwrap()
                .len(),
            12
        );
        read(&*store, |s| {
            assert_eq!(
                s.instructions()
                    .instruction_item(&id("skill"))?
                    .unwrap()
                    .active_revision,
                Some(2)
            );
            assert!(
                s.decisions()
                    .notification_by_source(
                        ctx.principal(),
                        &format!("eval-regression-{}", row.id.0.as_str())
                    )?
                    .is_some()
            );
            Ok(())
        });
        let failure = |name: &str| {
            let report = reports(&*store, name).into_iter().next().unwrap();
            FailureSelection {
                source: WorkSource::Session {
                    session_id: id(name),
                },
                report: report.id,
                check: id("check"),
                step: Some(EvalStepSource {
                    session_id: id(name),
                    sequence: bounded(1),
                    entry_id: id(&format!("entry-{name}")),
                    kind: BoundedText("UserMessage".into()),
                }),
            }
        };
        let selected = failure("after-0");
        let project = ProjectId(id("project"));
        let sample = monitor
            .inspect_failing_instance(&ctx, project.clone(), subject().subject, selected.clone())
            .await
            .unwrap();
        assert_eq!(sample.rule, "recorded text");
        assert_eq!(sample.source["content"][0]["text"], "goodbye");
        let review = monitor
            .review_failing_instance(
                &ctx,
                project.clone(),
                subject().subject,
                selected,
                sample.fingerprint,
                Assessment::GraderDefect,
                "This transcript is a user message; this rule cannot establish agent behavior."
                    .into(),
            )
            .await
            .unwrap();
        assert_eq!(review.assessment, Assessment::GraderDefect);
        assert!(
            monitor
                .inspect_failing_instance(&ctx, project, subject().subject, failure("base-0"))
                .await
                .is_err()
        );
        monitor.drain().await;
        drop(monitor);
        drop(store);
        let reopened = h.open();
        let monitor = EvalSupervisor::new(
            reopened.clone(),
            Arc::new(EvalService::new(h.ids.clone(), h.clock())),
            vec![],
        );
        monitor.tick().await.unwrap();
        assert_eq!(regressions(&*reopened).len(), 1);
        write(&*reopened, |tx| {
            let mut item = tx.instructions().instruction_item(&id("skill"))?.unwrap();
            item.version += 1;
            item.enabled = false;
            tx.instructions().update_instruction_item(&item)?;
            let adoption =
                Adoption::from_event(tx.history().event(&EventId(id("adopted")))?.unwrap())?
                    .unwrap();
            assert!(matches!(
                rollback_proposal(tx, &adoption)?,
                RollbackProposal::Conflict { .. }
            ));
            Ok(())
        })
        .unwrap();
        monitor.drain().await;
    });
}

#[test]
fn monitor_discloses_confounded_production_without_a_regression_notice() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        setup(&h, &*store, true);
        let monitor = EvalSupervisor::new(
            store.clone(),
            Arc::new(EvalService::new(h.ids.clone(), h.clock())),
            vec![],
        );
        monitor.tick().await.unwrap();
        assert!(regressions(&*store).is_empty());
        let observations = read(&*store, |s| {
            s.history().page(
                &EventFilter::Aggregate {
                    kind: "eval_monitor".into(),
                    id: "skill".into(),
                },
                0,
                20,
            )
        })
        .events;
        assert_eq!(observations.len(), 1);
        assert!(
            observations[0].payload["comparison"]["metrics"][0]["limitations"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty())
        );
        monitor.drain().await;
    });
}

#[test]
fn monitor_drafts_two_scoped_knowledge_proposals_only_for_confirmed_distinct_failures() {
    use devworks_core::services::evals::failure_review::CandidateDraft;
    use devworks_engine::evals::failures::ImprovementDrafts;
    let h = Harness::new();
    runtime().block_on(async {
        let store=h.open();
        let ctx=setup(&h,&*store,false);
        struct NativeAuthority(Arc<dyn ApplicationStore>,Arc<dyn devworks_core::ports::Clock>);
        impl devworks_core::ports::AuthorityPort for NativeAuthority {
            fn authorize(&self,ctx:&InvocationContext,req:&devworks_core::ports::AuthorityRequest<'_>)->Result<devworks_core::ports::Authorization,devworks_core::ports::AuthorityDenial>{
                devworks_core::authority::HostAuthority{store:&*self.0,clock:&*self.1,protected_branches:&[]}.authorize(ctx,req)
            }
        }
        let mut ports=composition(&h,store.clone(),vec![]);
        ports.authority=Arc::new(NativeAuthority(store.clone(),h.clock()));
        let app=boot(ports).await.unwrap();
        app.evals().tick().await.unwrap();
        let project=ProjectId(id("project"));
        let binding = read(&*store, |read| {
            let suites = devworks_core::services::evals::monitor::applicable_suites(read, &ConfigScope::Project(project.clone()), &subject().subject)?;
            suites[0].measurement.binding()
        });
        let group = devworks_core::fingerprint::canonical_digest(&json!(["recurring-eval-failure",project,binding,"check"])).unwrap();
        let detail = app.eval_regression(&ctx, &id(&group)).unwrap();
        let inspected = detail["inspected"].as_array().unwrap();
        assert_eq!(inspected.len(), 2);
        assert_ne!(inspected[0]["fingerprint"], inspected[1]["fingerprint"]);
        assert!(inspected.iter().all(|sample| sample["source"].is_object() && sample["selection"]["step"]["entryId"].is_string()));
        let mut reviews=Vec::new();
        for name in ["after-0","after-1","after-2"] {
            let report=reports(&*store,name).into_iter().next().unwrap();
            let selection=FailureSelection{source:WorkSource::Session{session_id:id(name)},report:report.id,
                check:id("check"),step:Some(EvalStepSource{session_id:id(name),sequence:bounded(1),entry_id:id(&format!("entry-{name}")),kind:BoundedText("UserMessage".into())})};
            let sample=app.evals().inspect_failing_instance(&ctx,project.clone(),subject().subject,selection.clone()).await.unwrap();
            reviews.push(app.evals().review_failing_instance(&ctx,project.clone(),subject().subject,selection,sample.fingerprint,
                if name=="after-2"{Assessment::GraderDefect}else{Assessment::ObservedBehavior},
                "I inspected the exact recorded message against the check and expected greeting.".into()).await.unwrap().id);
        }
        let make=|ids:Vec<Id>|ImprovementDrafts{
            project:project.clone(),reviews:ids,
            general:CandidateDraft{subject:subject().subject,source_id:Some(id("skill")),candidate:Some(subject().candidate),
                edit:"Verify the greeting agreement before accepting it.".into(),rationale:"Checking agreements applies across projects.".into()},
            local:CandidateDraft{subject:EvalSubjectRef{kind:EvalSubjectKind::Convention,name:BoundedText("greeting".into())},
                source_id:Some(id("convention")),candidate:Some(subject().candidate),edit:"This project accepts hello.".into(),rationale:"The literal is a local convention.".into()},
            general_validation:vec![],local_validation:vec![]};
        assert!(app.draft_eval_improvements(&ctx,make(vec![reviews[0].clone(),reviews[0].clone()])).is_err());
        assert!(app.draft_eval_improvements(&ctx,make(vec![reviews[0].clone(),reviews[2].clone()])).is_err());
        for outcome in app.draft_eval_improvements(&ctx,make(reviews[..2].to_vec())).unwrap(){
            let reply=outcome.unwrap();
            assert!(matches!(reply,devworks_core::protocol::CommandReply::Recorded{ref receipt,..}
                if matches!(receipt.decision,devworks_core::protocol::results::DomainDecision::Applied{..})),"{reply:?}");
        }
        let agent=principal(&*store,"project-drafter",PrincipalKind::Agent).with_lineage(Some(project.clone()),None,None);
        let writer=ctx.clone();
        let bind=|families:Vec<String>,expected|{
            let actor=agent.principal().clone();
            let project=project.clone();
            let owner=writer.clone();
            write(&*store,move|tx| devworks_core::authority::service::bind_principal(tx,&owner,NewPrincipalBinding{
                actor,kind:PrincipalKind::Agent,role:Some(devworks_core::settings::catalog::AgentRole::FeatureCoordinator),project_id:Some(project),tool_families:Some(families),bound_by:owner.principal().clone()
            },expected).map_err(|e|StorageError::InvalidRecord(format!("{e:?}")))).unwrap()
        };
        let limited=bind(vec!["knowledge".into()],None);
        assert!(app.draft_eval_improvements(&agent,make(reviews[..2].to_vec())).is_err());
        bind(vec!["knowledge".into(),"evals".into()],Some(limited.revision));
        let mut agent_drafts=make(reviews[..2].to_vec());
        agent_drafts.general.rationale="The same evidence supports a cross-project instruction.".into();
        agent_drafts.local.rationale="This wording belongs to the reviewed project.".into();
        for command in app.draft_eval_improvements(&agent,agent_drafts).unwrap(){
            let reply=command.unwrap();
            assert!(matches!(&reply,devworks_core::protocol::CommandReply::Recorded{receipt,..} if matches!(receipt.decision,devworks_core::protocol::results::DomainDecision::Applied{..})),"{reply:?}");
        }
        // A newly active suite actually holds a case from a different project. Validate
        // the general edit there under the exact current suite and preserve the case origin.
        let cases=super::native_sources::cases(1);
        let case=cases[0].clone();
        write(&*store,move |tx|{
            let check=suite();
            let metrics=definition(&check,ComparisonDesign::Production).metrics;
            let declared=json!({"suite":{"comparison":{"metrics":metrics,"targetMetric":"check","caseProjects":{"cases/held-out.json":{"project":"held-out-origin","caseIdentity":case.case_identity,"snapshot":case.snapshot,"fixture":case.fixture,"checkId":"check","scorerDigest":case.trial_measurement}}},"measures":[subject().subject],"checks":check.checks,"exceptions":[]}});
            seed_revisions(tx,InstructionKind::Suite,"validation","Held-out validation",ConfigScope::Workspace,vec![(digest("initial suite"),declared.clone())])?;
            let mut item=tx.instructions().instruction_item(&id("validation"))?.unwrap();
            let mut latest=tx.instructions().instruction_revision(&item.id,1)?.unwrap();
            latest.revision=2;
            latest.content_digest=digest("actual approved case").as_str().to_owned();
            latest.resources=json!([{"path":"cases/held-out.json","sha256":case.snapshot}]);
            tx.instructions().insert_instruction_revision(&latest)?;
            item.version+=1;item.active_revision=Some(2);item.latest_revision=2;
            tx.instructions().update_instruction_item(&item)?;
            Ok(())
        }).unwrap();
        let make_validated=||{
            let mut request=make(reviews[..2].to_vec());
            request.general.edit="revision-2".into();
            request
        };
        assert!(app.draft_eval_improvements(&ctx,make_validated()).is_err());
        let binding=read(&*store,|read|{
            let owned=devworks_core::services::evals::monitor::applicable_suites(read,&ConfigScope::Project(project.clone()),&subject().subject)?;
            owned.into_iter().find(|suite|suite.snapshot.id==id("validation")).unwrap().measurement.binding()
        });
        let pairs=super::native_sources::bound_native_receipts(&*store,&project,&cases,binding,Some("native preparation".into()),[false,true],Some(subject().baseline));
        let mut validated=make_validated();
        validated.general_validation.push((project.clone(),pairs[0].candidate_run.clone()));
        let result=app.draft_eval_improvements(&ctx,validated).unwrap();
        let reply=result.into_iter().next().unwrap().unwrap();
        let record=serde_json::to_value(&reply).unwrap();
        let claim=record["receipt"]["decision"]["result"]["value"]["claimIds"][0].as_str().unwrap_or_else(|| panic!("{record}"));
        let stored=read(&*store,|r|r.knowledge().knowledge_history_at(&id(claim),1)).unwrap();
        assert_eq!(stored.snapshot["valueJson"]["caseValidation"]["status"],"validated_on_other_project");
        assert_eq!(stored.snapshot["valueJson"]["caseValidation"]["projects"],json!(["held-out-origin"]));
        let current_project=project.clone();
        let binding=write(&*store,move|tx|{
            let mut item=tx.instructions().instruction_item(&id("validation"))?.unwrap();
            let mut revision=tx.instructions().instruction_revision(&item.id,2)?.unwrap();
            revision.revision=3;
            revision.content_digest=digest("motivating project case").as_str().to_owned();
            revision.origin["suite"]["comparison"]["caseProjects"]["cases/held-out.json"]["project"]=json!(current_project);
            tx.instructions().insert_instruction_revision(&revision)?;
            item.version+=1;item.active_revision=Some(3);item.latest_revision=3;
            tx.instructions().update_instruction_item(&item)?;
            devworks_core::services::evals::measurement::resolve(&item,&revision)?.unwrap().measurement.binding()
        }).unwrap();
        let mut stale_validation=make_validated();
        stale_validation.general_validation.push((project.clone(),pairs[0].candidate_run.clone()));
        assert!(app.draft_eval_improvements(&ctx,stale_validation).is_err());
        assert!(app.draft_eval_improvements(&ctx,make_validated()).is_err());
        let fresh=super::native_sources::bound_native_receipts(&*store,&project,&cases,binding,Some("new native preparation".into()),[true,true],Some(subject().baseline));
        let mut local_only=make_validated();
        local_only.general_validation.push((project.clone(),fresh[0].candidate_run.clone()));
        let local_result=app.draft_eval_improvements(&ctx,local_only).unwrap();
        let record=json!(local_result.into_iter().next().unwrap().unwrap());
        let local_claim=record["receipt"]["decision"]["result"]["value"]["claimIds"][0].as_str().unwrap();
        let stored=read(&*store,|r|r.knowledge().knowledge_history_at(&id(local_claim),1)).unwrap();
        assert_eq!(stored.snapshot["valueJson"]["caseValidation"]["status"],"validated_only_on_motivating_project");
        assert_eq!(stored.snapshot["valueJson"]["caseValidation"]["projects"],json!([project]));
        app.shutdown().await;
    });
}

#[test]
fn monitor_confirmed_role_rollback_preserves_later_settings_through_the_native_owner() {
    use devworks_core::{
        services::{
            approvals::requests,
            notifications::{self, NotificationDraft},
        },
        settings::{
            catalog::{AgentRole, descriptor},
            model,
        },
    };
    let h = Harness::new();
    runtime().block_on(async {
        let store=h.open();
        seed_work(&*store);
        let ctx=principal(&*store,"comparison-owner",PrincipalKind::Human);
        let mut ports=composition(&h,store.clone(),vec![]);
        ports.application.settings=Some(devworks_engine::SettingsPorts{roles:Arc::new(devworks_core::authority::HostRoles{store:store.clone()}),paths:Arc::new(devworks_adapters::paths::FsPathProbe)});
        let app=boot(ports).await.unwrap();
        let owned=ConfigScope::Workspace;
        let before=read(&*store,|r|Ok(model::effective_values(&model::current_chain(r.configuration(),&owned)?)));
        let save=|role:AgentRole,text:&str,request:&str|{
            let revision=read(&*store,|r|Ok(model::current_chain(r.configuration(),&owned)?[0].revision));
            let key=role.instructions_key();
            let args=json!({"scope":{"kind":"Workspace"},"expectedRevision":revision.to_string(),"entries":[{"key":key,"value":{"schema":descriptor(key).unwrap().schema_ref(),"value":text}}]});
            let binding=devworks_core::registry::find("settings.save_revision").unwrap().revisions.iter().max().unwrap().0;
            let frame=requests::frame("settings.save_revision",binding,&args,request).unwrap();
            let reply=app.command(&ctx,"settings.save_revision",frame.to_string().as_bytes()).unwrap();
            assert!(matches!(&reply,devworks_core::protocol::CommandReply::Recorded{receipt,..} if matches!(receipt.decision,devworks_core::protocol::results::DomainDecision::Applied{..})),"{reply:?}");
        };
        save(AgentRole::Worker,"Adopt the candidate worker instructions.","worker");
        save(AgentRole::CodeReviewer,"Keep this independently edited review policy.","reviewer");
        let stage=|key:&str|{
            let event=EventId(id(key));let copy=event.clone();
            write(&*store,move|tx|{
                let scope=ConfigScope::Workspace;
                let source=devworks_core::services::instructions::role_item_id(AgentRole::Worker,&scope);
                let change=Adoption::from_event(tx.evals().current_eval_adoption(&source,&scope)?.unwrap())?.unwrap();
                let rollback=rollback_proposal(tx,&change)?;
                assert!(matches!(&rollback,RollbackProposal::Review{operation,arguments} if operation=="settings.save_revision" && arguments["entries"].as_array().unwrap().len()==1),"{rollback:?}");
                let actor=tx.store().host_actor.clone();
                tx.history().append(NewEvent{id:copy.clone(),actor,project_id:None,root_id:None,operation_id:None,aggregate_kind:"eval_regression".into(),aggregate_id:source.as_str().into(),aggregate_revision:change.subject.candidate.revision.get(),kind:"EvalRegressionObserved".into(),payload:json!({"adoption":change.event.id,"rollback":rollback})})?;
                tx.decisions().bind_notification_user(&ActorId(id("comparison-owner")))?;
                notifications::publish(tx,&NotificationDraft{source:format!("eval-regression-{}",copy.0.as_str()),category:notifications::FAILURE.into(),decision_id:None,project_id:None,root_id:None,title:"Review measured role rollback".into(),body:"Fixture regression".into(),links:vec![],requires_input:true,priority:1})
            }).unwrap();
            event
        };
        let recommendation=stage("reviewed-worker-regression");
        let reply=app.confirm_eval_rollback(&ctx,&recommendation.0).unwrap().unwrap();
        assert!(matches!(&reply,devworks_core::protocol::CommandReply::Recorded{receipt,..} if matches!(receipt.decision,devworks_core::protocol::results::DomainDecision::Applied{..})),"{reply:?}");
        let after=read(&*store,|r|Ok(model::effective_values(&model::current_chain(r.configuration(),&owned)?)));
        assert_eq!(after[AgentRole::Worker.instructions_key()],before[AgentRole::Worker.instructions_key()]);
        assert_eq!(after[AgentRole::CodeReviewer.instructions_key()],json!("Keep this independently edited review policy."));
        save(AgentRole::Worker,"Second adopted worker policy.","worker-second");
        let stale=stage("stale-reviewed-worker");
        save(AgentRole::Worker,"Keep this later worker edit.","worker-later");
        assert!(app.confirm_eval_rollback(&ctx,&stale.0).is_err());
        app.shutdown().await;
    });
}
