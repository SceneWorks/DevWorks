//! A real model binding, accounting journal and evidence store, driven entirely by a
//! scripted provider stream. Only the isolated workspace runs real local Git.
use super::*;
use devworks_core::{
    protocol::ProjectId,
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
        let service = NativeTrials::new(
            f.store.clone(),
            f.artifacts.clone(),
            f.driver.clone(),
            Arc::new(InferenceRouter::new(
                f.h.ids.clone(),
                f.h.clock(),
                f.connections.clone(),
            )),
            git,
            Arc::new(devworks_adapters::git_transport::NativeGitTransportFiles),
        );
        let case = FrozenTrial::freeze(TrialCase {
            task: "Reply to this public task.".into(),
            source: "frozen work record".into(),
            captured_at_ms: 123,
            files: Default::default(),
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
        };
        service.begin(&owner, arm.clone(), &case, 2).await.unwrap();
        let mut changed = arm.clone();
        changed.instructions.push('!');
        assert!(service.begin(&owner, changed, &case, 2).await.is_err());
        let action = json!({"answer":"accepted public response"}).to_string();
        f.http.lock().unwrap().repeat_body = Some(
            format!(
                "data: {}\n\ndata: [DONE]\n\n",
                json!({"choices":[{"index":0,"delta":{"content":action},"finish_reason":"stop"}]})
            )
            .into_bytes(),
        );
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
                load_step(s.evals(), &project, &receipt.id, &receipt.steps[0])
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
        let http = f.http.lock().unwrap();
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            let text = std::str::from_utf8(request.body.as_deref().unwrap()).unwrap();
            assert!(text.contains("Reply to this public task."));
            assert!(!text.contains("private expected answer"));
            assert!(!text.contains("accepted public response"));
        }
    });
}
