//! Regression cases that depend on the preceding native scored capture.
use super::*;
use devworks_core::{
    authority::redact::Redactor,
    services::evals::{
        EvalService,
        rollout_capture::{self, RolloutInterchangeBundle},
    },
};
use devworks_engine::evals::EvalSupervisor;

pub(super) async fn exercise_imports(
    f: &Fx,
    app: &Runtime,
    capture: &RolloutInterchangeBundle,
    dataset: &Id,
) {
    let mut edited = capture.clone();
    edited.dataset_manifest_digest = format!("sha256:{}", "1".repeat(64));
    let original_group = edited.episodes[0].group_id.clone();
    for renamed in 0..3 {
        if renamed > 0 {
            let ep = &mut edited.episodes[0];
            ep.group_id = "external-group".into();
            ep.episode_id = "external-episode".into();
            ep.attempt_id = "external-episode-attempt".into();
            if renamed == 2 {
                for (index, turn) in ep.turns.iter_mut().enumerate() {
                    turn.attempt_id = format!("rewritten-turn-{index}");
                }
            }
        }
        let altered =
            rollout_capture::seal_rollout_bundle(edited.clone(), &Redactor::new()).unwrap();
        let result = app
            .evals()
            .persist_rollout_bundle(
                &f.user,
                project(),
                id("altered-rollout"),
                vec![project()],
                altered,
                Redactor::new(),
            )
            .await;
        assert!(
            result.is_err(),
            "recoded manifest admitted for {original_group}"
        );
    }
    struct RevokeOnWrite {
        store: Arc<dyn ApplicationStore>,
        dataset: Id,
    }
    impl ApplicationStore for RevokeOnWrite {
        fn info(&self) -> StoreInfo {
            self.store.info()
        }
        fn read(
            &self,
            options: &ReadOptions,
            work: &mut dyn FnMut(&dyn ReadSnapshot) -> Result<(), StorageError>,
        ) -> Result<(), StorageError> {
            self.store.read(options, work)
        }
        fn submit_write(
            &self,
            options: WriteOptions,
            job: Box<dyn WriteJob>,
        ) -> Result<(), StorageError> {
            let dataset = self.dataset.clone();
            write(&*self.store, move |tx| {
                tx.evals().insert_eval_evidence(&EvalEvidence {
                    project_id: project(),
                    run_id: dataset,
                    key: "optimization/training-refusal-v1".into(),
                    body: json!("owner_refused"),
                    calibration: None,
                })
            })?;
            self.store.submit_write(options, job)
        }
    }
    let reversed = EvalSupervisor::new(
        Arc::new(RevokeOnWrite {
            store: f.store.clone(),
            dataset: dataset.clone(),
        }),
        Arc::new(EvalService::new(f.h.ids.clone(), f.h.clock())),
        vec![],
    );
    assert!(
        reversed
            .persist_rollout_bundle(
                &f.user,
                project(),
                id("racing-rollout-alias"),
                vec![project()],
                capture.clone(),
                Redactor::new()
            )
            .await
            .is_err()
    );
    assert!(
        read(&*f.store, |s| rollout_capture::load_rollout_bundle(
            s.evals(),
            &project(),
            &id("racing-rollout-alias")
        ))
        .is_none()
    );
}
