//! A real model binding, accounting journal and evidence store, driven entirely by a
//! scripted provider stream. Only the isolated workspace runs real local Git.
use super::*;
use devworks_core::{
    fingerprint::sha256_hex,
    protocol::{DomainErrorCode, ProjectId},
    services::evals::trial::{load_receipt, load_step},
};
use devworks_engine::trials::{
    FrozenTrial, Grade, TrialCase,
    native::{NativeTrials, SubjectField, TrialArm},
};

#[test]
fn isolated_native_trials_record_accounted_results_and_scoped_steps_and_replay_without_sending() {
    runtime().block_on(async {
        let f = Fx::new("CompatibleChat", Script::sse(""), false);
        seed_root(f.store.as_ref(), "work");
        let project = ProjectId(id("project-a"));
        let owner = principal(f.store.as_ref(), "trial-owner", PrincipalKind::Human).with_lineage(
            Some(project.clone()),
            None,
            None,
        );
        let directory = std::env::var_os("PATH").unwrap();
        let git = std::env::split_paths(&directory)
            .map(|p| p.join(if cfg!(windows) { "git.exe" } else { "git" }))
            .find(|p| p.is_file())
            .unwrap();
        let executor = || NativeTrials::new(
            f.store.clone(),
            f.artifacts.clone(),
            f.driver.clone(),
            Arc::new(InferenceRouter::new(
                f.h.ids.clone(),
                f.h.clock(),
                f.connections.clone(),
            )),
            git.clone(),
            Arc::new(devworks_adapters::git_transport::NativeGitTransportFiles),
            Arc::new(devworks_adapters::process::NativeProcessHost),
        );
        let service=executor();
        let case = FrozenTrial::freeze(TrialCase {
            task: "Reply to this public task.".into(),
            source: "frozen work record".into(),
            captured_at_ms: 123,
            files: Default::default(),
            source_files: Default::default(),
            new_paths: Default::default(),
            read_only: true,
            checks_pass: true,
            review_approved: true,
            grade: Grade {
                expected_answer: "private expected answer".into(),
                accepted_answers: vec!["accepted public response".into()],
                expected_files: Default::default(),
                require_delivery: false,
                private_resources: Default::default(),
            },
        })
        .unwrap();
        for capture in 1..=8 {
            let mut duplicate = case.private_snapshot().clone();
            duplicate.source = format!("capture-{capture}");
            duplicate.captured_at_ms += capture;
            let duplicate = FrozenTrial::freeze(duplicate).unwrap();
            assert_ne!(duplicate.identity(), case.identity());
            assert_eq!(duplicate.case_identity(), case.case_identity());
        }
        let arm = TrialArm {
            id: id("baseline"),
            subject: id("role"),
            revision: Revision::new(1).unwrap(),
            subject_field: SubjectField::Instructions,
            instructions: "Answer in the requested JSON format.".into(),
            model: id("model"),
            max_tokens: 256,
            temperature: None,
            check_id: id("completion"),
            measurement_binding: None,
        };
        service.begin(&owner, arm.clone(), &case, 2).await.unwrap();
        let mut changed = arm.clone();
        changed.instructions.push('!');
        assert!(service.begin(&owner, changed, &case, 2).await.is_err());
        let stream=|action:serde_json::Value,stop:&str|format!("data: {}\n\ndata: [DONE]\n\n",json!({"choices":[{"index":0,"delta":{"content":action.to_string()},"finish_reason":stop}]})).into_bytes();
        let answer=json!({"answer":"accepted public response"});
        let gate=Arc::new((Mutex::new(false),std::sync::Condvar::new()));
        let closing={
            let mut script=f.http.lock().unwrap();
            script.repeat_body=Some(stream(json!({"operation":"git.inspect","arguments":{"repositoryId":"repo","worktreeId":"work"}}),"stop"));
            script.close_gate=Some(gate.clone());script.closing.clone()
        };
        let duplicate=executor();
        let cancel=Cancellation::new();
        let owner_run=service.repetition(&owner,&arm.id,1,Cancellation::new());
        let overlapping=async{
            closing.notified().await;
            let mut cancelled=Box::pin(duplicate.repetition(&owner,&arm.id,1,cancel.clone()));
            let mut waiting=Box::pin(duplicate.repetition(&owner,&arm.id,1,Cancellation::new()));
            let wait=std::time::Duration::from_millis(50);
            tokio::select!{answer=&mut cancelled=>panic!("duplicate settled while owner in flight: {answer:?}"),answer=&mut waiting=>panic!("duplicate raced: {answer:?}"),_=tokio::time::sleep(wait)=>{}}
            cancel.cancel();
            assert!(matches!(cancelled.await,Err(StorageError::Cancelled)));
            {
                let mut script=f.http.lock().unwrap();
                assert_eq!(script.requests.lock().unwrap().len(),1);
                script.repeat_body=Some(stream(answer.clone(),"stop"));
                script.close_gate=None;
            }
            *gate.0.lock().unwrap()=true;
            gate.1.notify_all();
            waiting.await.unwrap()
        };
        let (original,other)=tokio::join!(owner_run,overlapping);
        let original=original.unwrap();assert_eq!(original.passed,Some(true));assert_eq!(original.steps,other.steps);assert_eq!(original.steps.len(),2);
        let first_step=read(f.store.as_ref(),|r|load_step(r.evals(),&project,&original.id,&original.steps[0])).unwrap();
        let git_result:devworks_core::protocol::results::DomainQueryReply=serde_json::from_value(first_step.observation).unwrap();
        assert!(matches!(git_result,devworks_core::protocol::results::DomainQueryReply::Result{result:devworks_core::protocol::results::OperationResult::GitInspect{value},..} if value.repository_id==id("repo") && !value.dirty));
        let result = service
            .run(&owner, &arm.id, Cancellation::new())
            .await
            .unwrap();
        assert_eq!(
            (result.scored, result.pass_share, result.every_run_passed),
            (2, Some(1.0), Some(true)),
            "{result:?}"
        );
        let other_project = ProjectId(id("unrelated"));
        let [first, second] = result.receipts.as_slice() else {
            panic!("expected two repetitions")
        };
        assert_ne!(first.id, second.id);
        assert_eq!(first.settings, second.settings);
        assert_eq!(first.snapshot.as_str(), case.identity());
        assert_eq!(first.subject_field, SubjectField::Instructions);
        assert_eq!(first.fixture, case.fixture_digest());
        assert_eq!(first.measurement, case.measurement_digest(&arm.check_id));
        assert!(first.isolation_verified);
        for receipt in &result.receipts {
            let step = read(f.store.as_ref(), |s| {
                assert!(load_receipt(s.evals(), &other_project, &receipt.id)?.is_none());
                assert!(load_receipt(s.evals(), &project, &receipt.id)?.is_some());
                let wrong = if receipt.id == first.id {
                    &second.id
                } else {
                    &first.id
                };
                assert!(load_step(s.evals(), &project, wrong, &receipt.steps[0])?.is_none());
                load_step(s.evals(), &project, &receipt.id, receipt.steps.last().unwrap())
            })
            .unwrap();
            assert_eq!(step.visible_output(), Some("accepted public response"));
            let inference = step.inference.unwrap();
            assert_eq!(inference.upstream, "fixture-model");
            assert_eq!(inference.model, arm.model);
            assert_eq!(
                read(f.store.as_ref(), |s| s
                    .usage()
                    .inference_attempt(&inference.attempt))
                .unwrap()
                .request_id,
                inference.request
            );
        }
        let replay = service
            .repetition(&owner, &arm.id, 1, Cancellation::new())
            .await
            .unwrap();
        assert_eq!(replay.steps, first.steps);
        {
            let http = f.http.lock().unwrap();
            let requests = http.requests.lock().unwrap();
            assert_eq!(requests.len(), 3);
            for request in requests.iter() {
                let text = std::str::from_utf8(request.body.as_deref().unwrap()).unwrap();
                assert!(text.contains("Reply to this public task."));
                assert!(!text.contains("private expected answer"));
                assert!(!text.contains("accepted public response"));
            }
            let continuation=std::str::from_utf8(requests[1].body.as_deref().unwrap()).unwrap();
            assert!(continuation.contains("ObservedComplete"));
        }
        // Only an owner-backed arm may claim it exercised the actual immutable skill.
        assert!(first.verified_subject.is_none());
        use devworks_core::services::instructions::{InstructionService,SkillAccess,SkillRoots};
        let folder=f.h.root.join("instruction-eval");
        std::fs::create_dir_all(folder.join("test-skill")).unwrap();
        std::fs::write(folder.join("test-skill/SKILL.md"),"Read the local style guide.").unwrap();
        let resource=folder.join("test-skill/guide.md");
        std::fs::write(&resource,"Original resource.").unwrap();
        let binary = b"binary skill fixture sentinel\x00\xff";
        std::fs::write(folder.join("test-skill/payload.bin"), binary).unwrap();
        let instructions=Arc::new(InstructionService::new(f.store.clone(),f.artifacts.clone(),SkillAccess{
            source:Arc::new(NativeSourceTree::new()),files:Arc::new(devworks_adapters::fs::skills::NativeSkillFiles::new(&folder)),
            roots:SkillRoots{shared:None,harness:folder},suites:None},f.h.ids.clone(),
            Arc::new(devworks_core::authority::service::HostRoles{store:f.store.clone()}),f.h.clock()));
        instructions.sync().unwrap();
        let skill=read(&*f.store,|s|s.instructions().instruction_items(&InstructionFilter{kind:Some(InstructionKind::Skill),scopes:vec![],name:Some("test-skill".into())},None,2)).remove(0);
        let bound=executor().with_instructions(instructions.clone());
        let mut proven=arm.clone(); proven.subject=skill.id.clone(); proven.id=id("owned-skill");
        proven.instructions="Untrusted caller prompt".into();
        let run_bound=|a:TrialArm|{
            let bound=&bound;let owner=&owner;let case=&case;let skill=skill.id.clone();
            let fixture=&f;
            async move {
                let revision = read(&*fixture.store, |read| read.instructions().instruction_revision(&skill, a.revision.get())).unwrap();
                let art = &revision.content;
                let resource = &revision.resources[0]["artifact"];
                let read_artifact = |value: &Value| json!({"operation":"artifacts.read","arguments":{"query":{"kind":"Read","artifactId":value["artifactId"],"versionId":value["versionId"]},"limit":1}});
                fixture.http.lock().unwrap().replies = VecDeque::from([
                    stream(json!({"operation":"skills.read","arguments":{"instructionId":skill,"revision":a.revision}}), "stop"),
                    stream(read_artifact(art), "stop"),
                    stream(json!({"operation":"skills.resources","arguments":{"instructionId":skill,"revision":a.revision,"page":{"limit":10}}}), "stop"),
                    stream(read_artifact(resource), "stop"),
                    stream(json!({"answer":"accepted public response"}), "stop"),
                ]);
                bound.begin_instruction(owner,a.clone(),skill,case,1,None).await.unwrap();
                bound.repetition(owner,&a.id,1,Cancellation::new()).await.unwrap()
            }
        };
        // The F12 transport prefers a repeating reply to its queue. Suspend the
        // generic answering provider while the immutable skill is exercised.
        let fallback = f.http.lock().unwrap().repeat_body.take();
        let old=run_bound(proven.clone()).await;
        assert_eq!(old.verified_subject.as_ref().unwrap().name.0,"test-skill");
        assert_eq!(old.subject_revision.content.as_str(),read(&*f.store,|s|s.instructions().instruction_revision(&skill.id,1)).unwrap().content_digest);
        std::fs::write(&resource,"Updated resource, identical instructions.").unwrap();
        instructions.sync().unwrap();
        proven.id=id("owned-skill-revision-two");proven.revision=Revision::new(2).unwrap();
        let requests = f.http.lock().unwrap().requests.clone();
        let start = requests.lock().unwrap().len();
        let new=run_bound(proven).await;
        assert_ne!(old.subject_revision.content,new.subject_revision.content);
        assert_eq!(old.configuration.instructions_digest,new.configuration.instructions_digest);
        let retained=instructions.trial_instruction(&owner,&skill.id,&skill.id,1).unwrap();
        assert_eq!(retained.resources[0].bytes,b"Original resource.");
        let captured=instructions.trial_instruction(&owner,&skill.id,&skill.id,2).unwrap();
        assert_eq!(captured.resources[0].bytes,b"Updated resource, identical instructions.");
        {
            let inspect = requests.lock().unwrap();
            let captured = &inspect[start..];
            assert_eq!(captured.len(), 5);
            let opening = std::str::from_utf8(captured[0].body.as_deref().unwrap()).unwrap();
            let actual = std::str::from_utf8(captured[4].body.as_deref().unwrap()).unwrap();
            assert!(opening.contains("Available skills") && !opening.contains("Read the local style guide."));
            assert!(actual.contains("Available skills") && actual.contains("Read the local style guide.") && actual.contains("Updated resource"));
            assert!(!actual.contains("instruction/guide.md"));
            assert!(!actual.contains("Untrusted caller prompt"));
        }
        assert!(matches!(new.skill_evidence, Some(devworks_core::services::evals::trial::TrialSkillEvidence::Read { .. })));
        assert!(matches!(old.skill_evidence, Some(devworks_core::services::evals::trial::TrialSkillEvidence::Read { .. })));

        let mut binary_arm = arm.clone();
        binary_arm.id = id("owned-skill-binary");
        binary_arm.subject = skill.id.clone();
        binary_arm.revision = Revision::new(2).unwrap();
        let current = read(&*f.store, |read| read.instructions().instruction_revision(&skill.id, 2)).unwrap();
        let approved = current.resources.as_array().unwrap().iter().find(|resource| resource["path"] == "payload.bin").unwrap();
        let reference: ArtifactRef = serde_json::from_value(approved["artifact"].clone()).unwrap();
        assert_eq!(reference.sha256.as_str(), sha256_hex(binary));
        let read_binary = json!({"operation":"artifacts.read","arguments":{"query":{"kind":"Read","artifactId":reference.artifact_id,"versionId":reference.version_id},"limit":1}});
        f.http.lock().unwrap().replies = VecDeque::from([
            stream(read_binary.clone(), "stop"),
            stream(json!({"operation":"skills.resources","arguments":{"instructionId":skill.id,"revision":binary_arm.revision,"page":{"limit":10}}}), "stop"),
            stream(read_binary, "stop"),
            stream(json!({"operation":"artifacts.read_stream","arguments":{}}), "stop"),
            stream(answer.clone(), "stop"),
        ]);
        bound.begin_instruction(&owner,binary_arm.clone(),skill.id.clone(),&case,1,None).await.unwrap();
        let receipt = bound.repetition(&owner,&binary_arm.id,1,Cancellation::new()).await.unwrap();
        let step = |index: usize| read(&*f.store, |snapshot| load_step(snapshot.evals(), &project, &receipt.id, &receipt.steps[index])).unwrap();
        use devworks_core::protocol::{records::ArtifactReadContent, results::{DomainQueryReply, OperationResult}};
        let denied: DomainQueryReply = serde_json::from_value(step(0).observation).unwrap();
        assert!(matches!(denied, DomainQueryReply::Rejected { fault, .. } if fault.code == DomainErrorCode::NotFound));
        let advertised = step(1).observation;
        assert!(advertised["result"]["value"]["items"].as_array().unwrap().iter().any(|resource| resource["artifact"] == json!(reference)));
        let access = step(2);
        let reply: DomainQueryReply = serde_json::from_value(access.observation).unwrap();
        let DomainQueryReply::Result { result: OperationResult::ArtifactsRead {
            value: ArtifactReadContent::Binary { artifact, stream_id, first_byte, byte_length, expires_at_ms, .. },
        }, .. } = reply else { panic!("expected a native binary handle"); };
        assert_eq!(artifact, reference);
        assert_eq!(first_byte.get(), 0);
        assert_eq!(byte_length.get(), binary.len() as i64);
        assert_eq!(expires_at_ms.get(), 123 + devworks_core::services::artifacts::lifecycle::STREAM_LIFETIME_MS);
        assert!(access.resolved.contains(&json!({"artifact":reference.artifact_id})));
        assert_eq!(step(3).observation["error"], "tool unavailable");
        assert_eq!(receipt.skill_evidence, Some(devworks_core::services::evals::trial::TrialSkillEvidence::Unread { instruction_id: skill.id.clone() }));
        assert!(receipt.passed.is_none());
        // The recorded provider sees the typed handle and no bytes. Trial handles cannot
        // be redeemed against the live store, even by the human who authorized the trial.
        {
            let requests = requests.lock().unwrap();
            let continuation = std::str::from_utf8(requests.last().unwrap().body.as_deref().unwrap()).unwrap();
            assert!(continuation.contains("Binary") && continuation.contains(stream_id.as_str()));
            assert!(!continuation.contains("binary skill fixture sentinel"));
        }
        let authority = devworks_core::authority::HostAuthority {
            store: &*f.store, clock: &*f.h.clock(), protected_branches: &[],
        };
        assert!(matches!(
            f.artifacts.open_stream(&authority, &*f.store, &owner, &stream_id),
            Err(devworks_core::services::artifacts::lifecycle::StreamRefusal::NotFound)
        ));

        f.http.lock().unwrap().repeat_body = fallback;
        let logical = skill.id.clone();
        let live_folder = resource.parent().unwrap();
        std::fs::rename(live_folder, live_folder.with_file_name(".captured-skill-fixture")).unwrap();
        let existing = read(&*f.store, |s| s.instructions().instruction_item(&logical)).unwrap();
        let mut staged = existing.clone();
        staged.active_revision = None;
        staged.present = false;
        staged.version += 1;
        write(&*f.store, move |tx| tx.instructions().update_instruction_item(&staged)).unwrap();
        let (scope, change) = instructions.instruction_trial_change(&owner, &logical, 2).unwrap();
        let mut empty_arm = arm.clone();
        empty_arm.id = id("skill-absent");
        empty_arm.subject = logical.clone();
        empty_arm.revision = change.baseline.as_ref().unwrap().revision.clone();
        let proposal = |candidate| devworks_engine::trials::native::ProposalTrial { scope: scope.clone(), change: change.clone(), candidate };
        bound.begin_instruction(&owner, empty_arm.clone(), logical.clone(), &case, 1, Some(proposal(false))).await.unwrap();
        let absent = bound.repetition(&owner, &empty_arm.id, 1, Cancellation::new()).await.unwrap();
        assert_eq!(absent.skill_evidence, Some(devworks_core::services::evals::trial::TrialSkillEvidence::Absent));
        assert_eq!(&absent.subject_revision, change.baseline.as_ref().unwrap());
        assert_eq!(absent.configuration.instructions_digest, new.configuration.instructions_digest);
        assert_eq!(absent.passed, Some(true));

        let mut unread_arm = empty_arm;
        unread_arm.id = id("skill-present-but-unread");
        unread_arm.revision = change.candidate.revision.clone();
        bound.begin_instruction(&owner, unread_arm.clone(), logical.clone(), &case, 1, Some(proposal(true))).await.unwrap();
        let unread = bound.repetition(&owner, &unread_arm.id, 1, Cancellation::new()).await.unwrap();
        assert_eq!(unread.passed, None);
        assert!(matches!(unread.skill_evidence, Some(devworks_core::services::evals::trial::TrialSkillEvidence::Unread { .. })));
        assert_eq!(absent.settings.other, unread.settings.other);
        let mut inactive = read(&*f.store, |s| s.instructions().instruction_item(&logical)).unwrap();
        inactive.enabled = false;
        inactive.version += 1;
        write(&*f.store, move |tx| tx.instructions().update_instruction_item(&inactive)).unwrap();
        unread_arm.id = id("disabled-skill-proposal");
        assert!(bound.begin_instruction(&owner, unread_arm, logical, &case, 1, Some(proposal(true))).await.is_err());

        check_effective_role_baseline(&f, &instructions, &owner, &project);
        check_tier_proposal(&f, &owner, &project, &service, &arm, &case).await;
        let mut limited=arm;
        limited.id=id("limited");
        service.begin(&owner,limited.clone(),&case,1).await.unwrap();
        f.http.lock().unwrap().repeat_body=Some(stream(answer,"length"));
        let truncated=service.repetition(&owner,&limited.id,1,Cancellation::new()).await.unwrap();
        assert_eq!(truncated.score,None);
        assert!(truncated.unavailable.as_ref().unwrap().contains("output limit"));
        let step=read(f.store.as_ref(),|s|load_step(s.evals(),&project,&truncated.id,&truncated.steps[0])).unwrap();
        assert!(step.visible_output().is_none());
        let binding=step.inference.unwrap();
        assert_eq!(binding.model,limited.model);assert_eq!(binding.request,step.id);
        assert_eq!(read(f.store.as_ref(),|s|s.usage().inference_attempt(&binding.attempt)).unwrap().request_id,step.id);
    });
}

fn check_effective_role_baseline(
    fx: &Fx,
    instructions: &devworks_core::services::instructions::InstructionService,
    owner: &InvocationContext,
    project: &ProjectId,
) {
    use devworks_core::protocol::{
        records::{SchemaValue, SettingAssignment},
        support::{BoundedText, DynamicJson},
    };
    use devworks_core::services::settings::apply_human_assignments;
    use devworks_core::settings::catalog::{AgentRole, descriptor};
    let role = AgentRole::Worker;
    let save = |text: &'static str| {
        let owner = owner.clone();
        write(&*fx.store, move |tx| {
            apply_human_assignments(
                tx,
                &owner,
                &ConfigScope::Workspace,
                &[SettingAssignment {
                    key: BoundedText(role.instructions_key().into()),
                    value: SchemaValue {
                        schema: descriptor(role.instructions_key()).unwrap().schema_ref(),
                        value: DynamicJson(json!(text)),
                    },
                }],
                json!({"kind":"Saved"}),
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
    };
    save("Inherited worker instructions before direct edit");
    instructions.sync().unwrap();
    let scope = ConfigScope::Project(project.clone());
    let logical = devworks_core::services::instructions::role_item_id(role, &scope);
    let scoped = scope.clone();
    let id = logical.clone();
    write(&*fx.store, move |tx| {
        let mut item = StoredInstructionItem {
            id: id.clone(),
            kind: InstructionKind::Role,
            name: role.as_str().into(),
            scope: scoped,
            origin: InstructionOrigin::Role,
            root_path: None,
            source_path: None,
            latest_revision: 0,
            active_revision: None,
            enabled: true,
            materialized_digest: None,
            observed_digest: None,
            present: true,
            version: 1,
            created_at_ms: 0,
            updated_at_ms: 0,
            confined_project: None,
        };
        tx.instructions().insert_instruction_item(&item)?;
        let candidate = StoredInstructionRevision {
            instruction_id: id,
            revision: 1,
            content: json!({}),
            content_digest: sha256_hex(b"candidate role"),
            state: InstructionRevisionState::Proposed,
            author: tx.store().host_actor.clone(),
            origin: json!({}),
            resources: json!([]),
            applicability: vec![],
            approval_id: None,
            created_at_ms: 0,
            decided_at_ms: None,
            confined_project: None,
        };
        tx.instructions().insert_instruction_revision(&candidate)?;
        item.latest_revision = 1;
        item.version = 2;
        tx.instructions().update_instruction_item(&item)
    })
    .unwrap();
    let (_, initial) = instructions
        .instruction_trial_change(owner, &logical, 1)
        .unwrap();
    let before = instructions
        .proposal_trial_instruction(owner, &scope, &initial, false)
        .unwrap();
    assert_eq!(
        before.text,
        "Inherited worker instructions before direct edit"
    );
    save("Inherited worker instructions after direct edit");
    assert!(
        instructions
            .proposal_trial_instruction(owner, &scope, &initial, false)
            .is_err()
    );
    let (_, current) = instructions
        .instruction_trial_change(owner, &logical, 1)
        .unwrap();
    let after = instructions
        .proposal_trial_instruction(owner, &scope, &current, false)
        .unwrap();
    assert_eq!(
        after.text,
        "Inherited worker instructions after direct edit"
    );
    assert_ne!(before.digest, after.digest);
    assert_eq!(
        Some(after.digest),
        current.baseline.map(|revision| revision.content)
    );
}

/// Exercise both policies with native pool selection and inference accounting.
async fn check_tier_proposal(
    fx: &Fx,
    owner: &InvocationContext,
    project: &ProjectId,
    service: &NativeTrials,
    arm: &TrialArm,
    case: &FrozenTrial,
) {
    use devworks_core::protocol::{
        records::{SchemaValue, SettingAssignment},
        support::{BoundedText, DynamicJson},
    };
    use devworks_core::services::evals::adoption::settings::trial_value;
    use devworks_core::services::settings::{apply_human_assignments, stage_proposal};
    use devworks_core::settings::{catalog::descriptor, model::current_layer};
    const KEY: &str = "routing.tierHigh.members";
    let writer = owner.clone();
    let roles = devworks_core::authority::service::HostRoles {
        store: fx.store.clone(),
    };
    let proposal = write(fx.store.as_ref(), move |tx| {
        let assignment = |models| SettingAssignment {
            key: BoundedText(KEY.into()),
            value: SchemaValue {
                schema: descriptor(KEY).unwrap().schema_ref(),
                value: DynamicJson(models),
            },
        };
        let scope = ConfigScope::Workspace;
        apply_human_assignments(
            tx,
            &writer,
            &scope,
            &[assignment(json!(["model"]))],
            json!({"kind":"Saved"}),
        )
        .unwrap();
        let mut second = tx.router().route_model(&id("model"))?.unwrap();
        second.id = id("alternate-model");
        second.position += 1;
        tx.router().put_route_model(&second, None)?;
        let at = current_layer(tx.configuration(), &scope)?.revision;
        Ok(stage_proposal(
            tx,
            &writer,
            &roles,
            &scope,
            at,
            &[assignment(json!(["alternate-model", "model"]))],
        )
        .unwrap()
        .id)
    })
    .unwrap();
    let (_, change, _) = read(&*fx.store, |s| trial_value(s, owner, &proposal, KEY, true));
    let cursor = || read(&*fx.store, |s| s.router().tier_cursor("High"));
    let initial = cursor();
    for (candidate, label, models) in [
        (false, "existing-tier", ["model", "model"]),
        (true, "proposed-tier", ["alternate-model", "model"]),
    ] {
        let revision = if candidate {
            &change.candidate
        } else {
            change.baseline.as_ref().unwrap()
        };
        let policy = TrialArm {
            id: id(label),
            subject: change.source_id.clone(),
            subject_field: SubjectField::Model,
            revision: revision.revision.clone(),
            // The proposed tier must supply the selected model independently.
            model: id("unavailable-caller-input"),
            ..arm.clone()
        };
        service
            .begin_settings_tier(
                owner,
                policy.clone(),
                proposal.clone(),
                KEY.into(),
                candidate,
                case,
                2,
            )
            .await
            .unwrap();
        let result = service
            .run(owner, &policy.id, Cancellation::new())
            .await
            .unwrap();
        assert_eq!(result.receipts.len(), models.len());
        for (receipt, model) in result.receipts.iter().zip(models) {
            assert_eq!(receipt.passed, Some(true), "{receipt:?}");
            assert_eq!(receipt.configuration.requested_model, id(model));
            assert_eq!(receipt.subject_revision, *revision);
            assert_eq!(receipt.verified_subject.as_ref().unwrap().name.0, KEY);
            assert!(receipt.proposal_preparation.is_some());
            let step = read(&*fx.store, |s| {
                load_step(s.evals(), project, &receipt.id, &receipt.steps[0])
            })
            .unwrap();
            assert_eq!(step.inference.unwrap().model, id(model));
        }
    }
    assert_eq!(cursor(), initial);
}
