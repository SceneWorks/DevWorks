use super::*;
use devworks_core::protocol::{EventId, Id};
use devworks_core::services::evals::failure_review::{Assessment, FailureSelection};
use devworks_core::services::evals::monitor::{Adoption, RollbackProposal, rollback_proposal};
use serde_json::Value;

pub(super) fn seed_revisions(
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

fn setup_at_adoption(
    h: &Harness,
    store: &dyn ApplicationStore,
    confounded: bool,
) -> InvocationContext {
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
    ctx
}
fn setup(h: &Harness, store: &dyn ApplicationStore, confounded: bool) -> InvocationContext {
    let ctx = setup_at_adoption(h, store, confounded);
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
        // Help publication advances the global commit sequence during the eval review's
        // read/write fence. Exercise that fence without the unrelated startup publisher.
        ports.use_cases.register(
            "help.generate_capability_docs",
            None,
            Some(Arc::new(UnusedHelpGeneration)),
        );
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
            let review = |assessment| app.evals().review_failing_instance(
                &ctx, project.clone(), subject().subject, selection.clone(), sample.fingerprint.clone(),
                assessment, "I inspected the exact recorded message against the check and expected greeting.".into(),
            );
            let first = review(if name == "after-2" { Assessment::GraderDefect } else { Assessment::ObservedBehavior }).await.unwrap();
            if name == "after-0" {
                let active = || read(&*store, |read| {
                    read.configuration().current(
                        &ConfigScope::Project(project.clone()),
                        &format!("eval.failure.assessment.{}", sample.fingerprint.as_str()),
                    ).map(Option::unwrap)
                });
                let original = active();
                let defect = review(Assessment::GraderDefect).await.unwrap();
                let replaced = active();
                assert_eq!(replaced.body["review"], json!(defect.id));
                assert!(replaced.revision > original.revision);
                assert_eq!(review(Assessment::ObservedBehavior).await.unwrap().id, first.id);
                let reactivated = active();
                assert_eq!(reactivated.body["review"], json!(first.id));
                assert!(reactivated.revision > replaced.revision);
                assert_eq!(review(Assessment::ObservedBehavior).await.unwrap().id, first.id);
                assert_eq!(active().revision, reactivated.revision);
            }
            reviews.push(first.id);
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
        let cases=UseCases::new().with_knowledge(app.knowledge().clone()).with_evals(Arc::new(EvalService::new(h.ids.clone(),h.clock())));
        let schemas=devworks_engine::providers::schemas::RegisteredSchemas::new(store.clone(),cases,None,app.artifacts().clone());
        let alias=schemas.selected_builtins(&agent).unwrap().into_iter().find(|t|t.wire_name=="draft_eval_improvements").expect("scoped native draft tool");
        let args=json!({"reviews":reviews[..2],"general":{"kind":"Skill","name":"Example skill","edit":"Verify the greeting agreement before accepting it.","rationale":"The same evidence supports a cross-project instruction."},"local":{"kind":"Convention","name":"greeting","edit":"This project accepts hello.","rationale":"This wording belongs to the reviewed project."}});
        let outputs=schemas.dispatch_native_alias(app.turn_engine(),&agent,&alias.capability_id,&alias.input_schema,&Default::default(),&args).unwrap();
        for key in ["general","local"] {assert_eq!(outputs[key]["receipt"]["decision"]["kind"],"Applied","{outputs}");}
        let mut group_args=args.clone();
        group_args.as_object_mut().unwrap().remove("reviews");
        group_args["failureGroup"]=json!(group);
        let grouped=schemas.dispatch_native_alias(app.turn_engine(),&agent,&alias.capability_id,&alias.input_schema,&Default::default(),&group_args).unwrap();
        for key in ["general","local"] {assert_eq!(grouped[key]["receipt"]["decision"]["kind"],"Applied","{grouped}");}
        let denied=bind(vec!["knowledge".into()],Some(read(&*store,|s|Ok(s.authority().principal(agent.principal())?.unwrap().revision))));
        assert!(schemas.selected_builtins(&agent).unwrap().iter().all(|t|t.wire_name!="draft_eval_improvements"));
        assert!(schemas.dispatch_native_alias(app.turn_engine(),&agent,&alias.capability_id,&alias.input_schema,&Default::default(),&args).is_err());
        bind(vec!["knowledge".into(),"evals".into()],Some(denied.revision));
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
            revision.origin["suite"]["measures"]=json!([subject().subject,{"kind":"LessonRule","name":"rule"}]);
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
        let mut receipt=read(&*store,|read|devworks_core::services::evals::trial::load_receipt(read.evals(),&project,&fresh[0].candidate_run)).unwrap();
        let rule=json!({"id":"rule","scope":{"kind":"Project","projectId":project},"value":"Use the project test target.","lesson":{"ruleState":"Effective"},"lifecycle":"Active"});
        let rule_revision=SubjectRevision{revision:revision(1),content:Digest::try_from(devworks_core::services::evals::adoption::knowledge::rule_content(&rule)).unwrap()};
        receipt.id=id("validated-local-rule");
        receipt.subject=id("rule");
        receipt.subject_revision=rule_revision;
        receipt.verified_subject=Some(EvalSubjectRef{kind:EvalSubjectKind::LessonRule,name:BoundedText("rule".into())});
        receipt.skill_evidence=None;
        let local_project=project.clone();
        let local_run=receipt.id.clone();
        write(&*store,move|tx|{
            tx.knowledge().put_knowledge_history(&StoredHistory{target_id:id("rule"),revision:1,target_kind:"Claim".into(),change:"Recorded".into(),author:ActorId(id("host")),at_ms:T0,write_id:id("rule-write"),lifecycle:"Active".into(),snapshot:rule})?;
            tx.evals().insert_eval_evidence(&EvalEvidence{run_id:receipt.id.clone(),project_id:local_project,key:"trial/receipt".into(),body:json!(receipt),calibration:None})
        }).unwrap();
        let request_local=|edit:&str|{
            let mut request=make_validated();
            request.general_validation.push((project.clone(),fresh[0].candidate_run.clone()));
            request.local=CandidateDraft{subject:EvalSubjectRef{kind:EvalSubjectKind::LessonRule,name:BoundedText("rule".into())},source_id:None,candidate:None,edit:edit.into(),rationale:"The project selects its own test target.".into()};
            request.local_validation.push((project.clone(),local_run.clone()));
            request
        };
        let mismatch=app.draft_eval_improvements(&ctx,request_local("A substituted project instruction.")).err().unwrap();
        assert!(mismatch.to_string().contains("Validated project instruction bytes differ"),"{mismatch}");
        let accepted=app.draft_eval_improvements(&ctx,request_local("Use the project test target.")).unwrap();
        assert_eq!(json!(accepted[1].as_ref().unwrap())["receipt"]["decision"]["kind"],"Applied");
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
        let first = app.eval_regression(&ctx,&recommendation.0).unwrap()["rollback"].clone();
        save(AgentRole::CodeReviewer,"Keep this independently edited review policy.","reviewer");
        assert!(app.confirm_eval_rollback(&ctx,&recommendation.0,&first).is_err());
        let current = app.eval_regression(&ctx,&recommendation.0).unwrap()["rollback"].clone();
        assert_ne!(first,current);
        let reply=app.confirm_eval_rollback(&ctx,&recommendation.0,&current).unwrap().unwrap();
        assert!(matches!(&reply,devworks_core::protocol::CommandReply::Recorded{receipt,..} if matches!(receipt.decision,devworks_core::protocol::results::DomainDecision::Applied{..})),"{reply:?}");
        let after=read(&*store,|r|Ok(model::effective_values(&model::current_chain(r.configuration(),&owned)?)));
        assert_eq!(after[AgentRole::Worker.instructions_key()],before[AgentRole::Worker.instructions_key()]);
        assert_eq!(after[AgentRole::CodeReviewer.instructions_key()],json!("Keep this independently edited review policy."));
        save(AgentRole::Worker,"Second adopted worker policy.","worker-second");
        let stale=stage("stale-reviewed-worker");
        let old = app.eval_regression(&ctx,&stale.0).unwrap()["rollback"].clone();
        save(AgentRole::Worker,"Keep this later worker edit.","worker-later");
        assert_eq!(app.eval_regression(&ctx,&stale.0).unwrap()["rollback"]["state"],"conflict");
        assert!(app.confirm_eval_rollback(&ctx,&stale.0,&old).is_err());
        app.shutdown().await;
    });
}

pub(crate) fn activate_automatic_suite(
    tx: &mut dyn WriteTransaction,
    snapshot: &EvalSuiteSnapshot,
) -> Result<Digest, StorageError> {
    let check = &snapshot.checks.0[0].id;
    let mut def = definition(snapshot, ComparisonDesign::Production);
    def.metrics[0].check_id = check.clone();
    seed_revisions(
        tx,
        InstructionKind::Suite,
        snapshot.id.as_str(),
        &snapshot.name.0,
        ConfigScope::Workspace,
        vec![(
            digest("active suite"),
            json!({"suite":{"comparison":{"metrics":def.metrics,"targetMetric":check},"measures":[subject().subject],"checks":snapshot.checks,"exceptions":[]}}),
        )],
    )?;
    let item = tx.instructions().instruction_item(&snapshot.id)?.unwrap();
    let rev = tx
        .instructions()
        .instruction_revision(&item.id, 1)?
        .unwrap();
    devworks_core::services::evals::measurement::resolve(&item, &rev)?
        .unwrap()
        .measurement
        .binding()
}

#[test]
fn opted_in_automatic_failures_enter_spot_check_before_any_adoption() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        seed_work(&*store);
        let ctx = comparison_context(&*store);
        let snapshot = suite();
        let subject = subject().subject;
        let check = snapshot.checks.0[0].id.clone();
        let project = ProjectId(id("project"));
        let binding = {
            let ctx = ctx.clone();
            write(&*store, move |tx| {
                tx.decisions().bind_notification_user(ctx.principal())?;
                activate_automatic_suite(tx, &snapshot)
            })
            .unwrap()
        };
        for name in ["ordinary-a", "ordinary-b"] {
            recorded_session(&*store, name, false, 1, 1);
        }
        let disabled = EvalSupervisor::new(
            store.clone(),
            Arc::new(EvalService::new(h.ids.clone(), h.clock())),
            vec![],
        );
        disabled.tick().await.unwrap();
        assert!(reports(&*store, "ordinary-a").is_empty());
        disabled.drain().await;
        let enabled = supervisor(&h, store.clone());
        enabled.tick().await.unwrap();
        let sources = reports(&*store, "ordinary-a");
        assert_eq!(sources[0].report["nativeGradingReceipt"], json!(binding));
        let key = devworks_core::fingerprint::canonical_digest(&json!([
            "recurring-eval-failure",
            project,
            binding,
            check
        ]))
        .unwrap();
        let event = read(&*store, |s| s.history().event(&EventId(id(&key)))).unwrap();
        assert_eq!(event.kind, "RecurringEvalFailuresObserved");
        let chosen = serde_json::from_value(event.payload["samples"][0].clone()).unwrap();
        let inspected = enabled
            .inspect_failing_instance(&ctx, project, subject, chosen)
            .await
            .unwrap();
        assert_eq!(inspected.source["content"][0]["text"], "goodbye");
        enabled.drain().await;
    });
}

#[test]
fn a_local_validation_receipt_requires_the_same_project_rule_edit() {
    use devworks_core::services::evals::{
        adoption::knowledge::rule_content,
        failure_review::{CandidateDraft, local_edit_matches},
    };
    let h = Harness::new();
    let store = h.open();
    seed_work(&*store);
    let project = ProjectId(id("project"));
    let snapshot = json!({"id":"rule","scope":{"kind":"Project","projectId":"project"},"value":"Use the project test target.","lesson":{"ruleState":"Effective"},"lifecycle":"Active"});
    let candidate = SubjectRevision {
        revision: revision(1),
        content: Digest::try_from(rule_content(&snapshot)).unwrap(),
    };
    write(&*store, move |tx| {
        tx.knowledge().put_knowledge_history(&StoredHistory {
            target_id: id("rule"),
            revision: 1,
            target_kind: "Claim".into(),
            change: "Recorded".into(),
            author: ActorId(id("host")),
            at_ms: T0,
            write_id: id("test-rule-write"),
            lifecycle: "Active".into(),
            snapshot,
        })
    })
    .unwrap();
    let mut draft = CandidateDraft {
        subject: EvalSubjectRef {
            kind: EvalSubjectKind::LessonRule,
            name: BoundedText("rule".into()),
        },
        source_id: Some(id("rule")),
        candidate: Some(candidate.clone()),
        edit: "Use the project test target.".into(),
        rationale: "Project rule".into(),
    };
    assert!(read(&*store, |s| local_edit_matches(
        s,
        &project,
        &draft,
        &id("rule"),
        &candidate
    )));
    draft.edit = "Substituted after validation.".into();
    assert!(!read(&*store, |s| local_edit_matches(
        s,
        &project,
        &draft,
        &id("rule"),
        &candidate
    )));
}

#[test]
fn official_native_tool_outcomes_bind_empty_provenance_to_the_exact_call() {
    use devworks_core::{
        protocol::provider::{CompleteToolCall, ToolOutcome},
        services::evals::production_tools,
    };
    let h = Harness::new();
    let store = h.open();
    seed_work(&*store);
    let session = recorded_session(&*store, "tool-provenance", true, 1, 1);
    let retained_session = session.clone();
    let messages = write(&*store,move|tx|{
        let argument=json!({"artifactId":"arguments","versionId":"version","sha256":digest("{}"),"byteLength":"2","mediaType":"application/json"});
        let mut messages = vec![json!({"role":"User","content":[{"kind":"Text","text":"Continue after the history reads"}]})];
        for (index,(capability,operation,failure)) in [
            ("devworks-query/history.events","history.events",false),
            ("devworks-query/issues.list","issues.list",false),
            ("devworks-command/issues.edit","issues.edit",true),
            ("mcp/unverified","history.events",false),
            ("devworks-query/issues.list","history.events",false),
            ("devworks-query/history.events","history.events",false),
            ("devworks-query/history.events","history.events",false),
        ].into_iter().enumerate(){
            let n=index as i64+2;
            let native=format!("call-{n}");
            let key=json!({"attemptId":"attempt","nativeCallId":native,"ordinal":n.to_string()});
            let call:CompleteToolCall=serde_json::from_value(json!({"call":key,"capabilityId":capability,"inputSchema":{"schemaId":"native/schema","revision":"1","sha256":digest("schema")},"arguments":argument,"nativeItem":argument})).unwrap();
            tx.sessions().insert_entry(&StoredEntry{session_id:session.id.clone(),sequence:n,entry_id:id(&native),batch_id:id("batch"),context_epoch:0,actor:session.agent_id.clone(),kind:"ToolCallRecorded".into(),created_at_ms:T0,body:json!({"kind":"ToolCallRecorded","toolCall":call})})?;
            tx.sessions().insert_tool_call(&StoredToolCall{session_id:session.id.clone(),attempt_id:id("attempt"),native_call_id:native.clone(),ordinal:n,capability_id:capability.into(),call_sequence:n,response_sequence:None,outcome:None,operation_id:None})?;
            let answer=json!({"kind":"Result","protocol":"1.0-draft.1","queryId":"q","stamp":{"storeId":"store","restoreEpoch":"1","sequence":"1","policyRevision":"1","scopeRevision":"1"},"result":{"kind":operation,"value":{"items":[],"hasMore":false}}});
            let outcome=if failure {ToolOutcome::Failed{code:id("domain_InvalidArgument")}}else{ToolOutcome::Completed{artifacts:vec![]}};
            let bytes=if failure{serde_json::to_vec(&outcome).unwrap()}else{serde_json::to_vec(&answer).unwrap()};
            production_tools::record(tx,&session.id,&call.call,&outcome,(!failure).then_some(bytes.as_slice()))?;
            let binding=canonical_digest(&json!(["native-tool-call-arguments",native,argument])).unwrap();
            let actual=tx.history().event(&production_tools::event_id(&session.id,&binding,&sha256_hex(&bytes)))?;
            let has_witness = !(3..5).contains(&index);
            assert_eq!(actual.as_ref().map(|e|e.payload["sources"].clone()),has_witness.then(||json!([])),"{capability}");
            let mut blocks=vec![json!({"kind":"Text","text":std::str::from_utf8(&bytes).unwrap()})];
            let op=devworks_core::protocol::OperationId(id("operation"));
            if failure {
                let mut linked=tx.sessions().tool_call(&session.id,&call.call.attempt_id.0,&native)?.unwrap();
                linked.operation_id=Some(op.clone());
                let record=OperationRecord{id:op.clone(),root_id:None,assignment_id:None,capability:operation.into(),schema_version:1,args_digest:String::new(),payload:json!({}),state:devworks_core::protocol::OperationState::ObservedComplete,revision:2,created_at_ms:T0,attempts:vec![]};
                for remote in [json!(null),json!("opaque remote output")] {
                    let rendered=format!("Tool operation update: {}",json!({"operationId":op,"revision":2,"state":record.state,"untrustedRemoteContent":remote}));
                    production_tools::record_operation_status(tx,&session.id,&linked,&record,&rendered)?;
                    assert_eq!(tx.history().event(&production_tools::event_id(&session.id,&binding,&sha256_hex(rendered.as_bytes())))?.is_some(),remote.is_null());
                    if remote.is_null(){blocks.push(json!({"kind":"Text","text":rendered}));}
                }
            }
            let context=serde_json::from_value(json!({"version":1,"instructions":[],"messages":[{"role":"Assistant","content":[{"kind":"ToolCall","callId":native,"wireName":operation,"arguments":argument}]},{"role":"User","content":[{"kind":"ToolResult","callId":native,"operationId":if failure{Some(&op)}else{None},"isError":failure,"content":blocks}]}],"parameters":{}})).unwrap();
            if index >= 5 {
                messages.extend(serde_json::to_value(&context).unwrap()["messages"].as_array().unwrap().iter().cloned());
            }
            let projection=devworks_core::services::evals::skill_delivery::RecordedProviderContext::from_material(&context);
            assert!(projection.instruction_sources_complete);
            assert_eq!(projection.tool_results.len(),blocks.len());
            for (call,digest) in projection.tool_results {
                assert_eq!(call,binding);
                assert_eq!(tx.history().event(&production_tools::event_id(&session.id,&call,&digest))?.is_some(),has_witness);
            }
        }
        Ok(messages)
    }).unwrap();
    assert_projected_sources(&*store, &retained_session, messages);
}

fn assert_projected_sources(
    store: &dyn ApplicationStore,
    session: &StoredSession,
    messages: Vec<Value>,
) {
    use devworks_core::protocol::provider::{
        ArtifactRef, EndpointProfile, NativeBinding, SchemaRef,
    };
    use devworks_core::providers::{
        ProviderError, RequestIdentity,
        capabilities::{Capabilities, Support},
        context_policy::ContextPolicy,
        encode::{PreparationLimits, prepare_with_context_policy},
        materialize::Materials,
        recording::SkillEligibility,
    };
    use devworks_core::services::{
        evals::production::prepared_sources, router::accounting::AttemptSelection,
    };

    struct Continuation(Vec<u8>);
    impl Materials for Continuation {
        fn artifact(&self, reference: &ArtifactRef, _: u64) -> Result<Vec<u8>, ProviderError> {
            match reference.artifact_id.as_str() {
                "context" => Ok(self.0.clone()),
                "arguments" => Ok(b"{}".to_vec()),
                _ => Err(ProviderError::MaterialUnavailable),
            }
        }
        fn schema(&self, _: &SchemaRef) -> Result<Value, ProviderError> {
            Err(ProviderError::MaterialUnavailable)
        }
    }
    let bytes = serde_json::to_vec(
        &json!({"version":1,"instructions":[],"messages":messages,"parameters":{}}),
    )
    .unwrap();
    let context = json!({"artifactId":"context","versionId":"context-version","sha256":sha256_hex(&bytes),"byteLength":bytes.len().to_string(),"mediaType":"application/json"});
    let request = serde_json::from_value(json!({
        "protocol":"1.0-draft.1","requestId":"request","purpose":"Conversation",
        "attribution":{"kind":"Workspace","sessionId":session.id},"authorityRevision":"1","controlGeneration":"1","instructionRevision":"1","cancellationRevision":"1",
        "options":{"selection":{"kind":"Model","modelId":"model"},"deadlineMs":30000},
        "input":{"kind":"Generation","sessionId":session.id,"context":context,"contextEpoch":"0","tools":[],"responseHeadroomTokens":"1024","requiresImages":false,"requiresParallelTools":false}
    })).unwrap();
    let binding = NativeBinding {
        connection_id: id("connection"),
        account_revision: Revision::new(1).unwrap(),
        endpoint_profile: EndpointProfile::OpenAiResponses,
        model_id: id("model"),
        context_epoch: Counter::new(0).unwrap(),
    };
    let mut caps = Capabilities::unknown(binding.clone());
    caps.tools = Support::Supported;
    let prepared = prepare_with_context_policy(
        RequestIdentity {
            request_id: id("request"),
            attempt_id: devworks_core::protocol::AttemptId(id("attempt")),
            binding,
            upstream_model: "test-model".into(),
        },
        &request,
        &caps,
        &Continuation(bytes),
        None,
        &PreparationLimits {
            context_bytes: 32_768,
            artifact_bytes: 32_768,
            request_bytes: 32_768,
        },
        &ContextPolicy {
            retrievable_references: true,
            ..Default::default()
        },
    )
    .unwrap();
    let delivery = prepared.recorded_context.unwrap();
    assert_eq!(delivery.context_delivery.as_ref().unwrap().references, 1);
    assert!(
        String::from_utf8(prepared.body)
            .unwrap()
            .contains("sameAsResult")
    );
    assert_eq!(delivery.tool_results.len(), 2);
    let attempt = StoredInferenceAttempt {
        attempt_id: id("attempt"),
        request_id: id("request"),
        operation_id: devworks_core::protocol::OperationId(id("operation")),
        attempt_number: 1,
        project_id: session.project_id.clone(),
        feature_id: None,
        work_id: None,
        assignment_id: None,
        execution_root_id: None,
        execution_id: None,
        session_id: Some(session.id.clone()),
        job_run_id: None,
        actor_id: session.agent_id.clone(),
        role: "test".into(),
        purpose: "Conversation".into(),
        catalog_model_id: id("model"),
        connection_id: id("connection"),
        endpoint_profile: "OpenAiResponses".into(),
        access_mode: "ApiKey".into(),
        provider_model_id: Some("test-model".into()),
        pricing_snapshot: Value::Null,
        state: AttemptState::Dispatched,
        revision: 1,
        created_at_ms: T0,
    };
    let route = digest("route");
    let tools = digest("tools");
    let sources = read(store, |db| {
        prepared_sources(
            db,
            &attempt,
            None,
            &delivery,
            None,
            &[],
            Some(&SkillEligibility::from_selection(
                session.project_id.clone(),
                None,
            )),
            route.as_str(),
            tools.as_str(),
            &[],
            &AttemptSelection::TierClassifier {
                model_revision: 1,
                account_revision: 1,
                required_capabilities: vec![],
            },
        )
    });
    let sources =
        sources.expect("The projected continuation must resolve both original broker witnesses");
    assert!(
        !sources.iter().any(|s| s.kind == "eval.policy"),
        "an unguarded turn records no execution policy"
    );
}

#[test]
fn unrelated_complete_work_is_excluded_but_missing_eligible_evidence_stays_visible() {
    for missing in [false, true] {
        let h = Harness::new();
        runtime().block_on(async {
            let store = h.open();
            setup(&h, &*store, false);
            // Unrelated work spans multiple SQLite pages before either eligible population.
            for n in 0..if missing { 2 } else { 130 } {
                let arm = 1 + n % 2;
                recorded_session_with_skill(
                    &*store,
                    &format!("000-unrelated-{n}"),
                    arm == 1,
                    arm,
                    1,
                    true,
                    "another-skill",
                    true,
                    "UserMessage",
                );
            }
            if missing {
                recorded_session_with_skill(
                    &*store,
                    "eligible-unknown",
                    false,
                    2,
                    1,
                    true,
                    "skill",
                    false,
                    "UserMessage",
                );
            }
            let monitor = EvalSupervisor::new(
                store.clone(),
                Arc::new(EvalService::new(h.ids.clone(), h.clock())),
                vec![],
            );
            monitor.tick().await.unwrap();
            let alerts = regressions(&*store);
            assert_eq!(alerts.len(), usize::from(!missing));
            if !missing {
                let result = &alerts[0].payload["comparison"];
                for arm in ["baseline", "candidate"] {
                    let rows = result[arm]["reports"].as_array().unwrap();
                    assert_eq!(rows.len(), 12);
                    assert!(rows.iter().all(|r| !r.to_string().contains("unrelated-")));
                }
            }
            monitor.drain().await;
        });
    }
}

#[path = "optimization_monitor.rs"]
mod optimization_monitor;
