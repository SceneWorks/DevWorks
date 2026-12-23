//! Candidate contract proof. The capture command is exclusively for the manual real-weights lane.
use core_llm::training as native;
use devworks_adapters::local_inference::catalog::RUNTIME_COMMIT;
use devworks_core::{
    authority::redact::Redactor,
    services::evals::training_pilot::{PilotRunConfig, RolloutInterchangeBundle},
};
use devworks_engine::evals::training_pilot::{NativeInferenceProcessBackend, glimmer::Approval};
use serde_json::{Value, json};
use std::{env, fs, io, path::Path};

#[cfg(all(
    feature = "glimmer-proof",
    any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64", target_env = "msvc")
    )
))]
#[path = "glimmer_bridge/capture.rs"]
mod capture;

#[path = "glimmer_bridge/evidence.rs"]
mod evidence;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const CONFIG: &str = include_str!("../../../tools/training-pilot/configs/glimmer-reference.json");
const ROLLOUT: &str = include_str!("../../../tools/training-pilot/glimmer-reference-rollout.json");

struct Group {
    config: PilotRunConfig,
    bundle: RolloutInterchangeBundle,
    approval: Approval,
    backend: &'static str,
    device: Value,
    witnesses: Option<Value>,
}

fn reference() -> Result<Group> {
    let config: PilotRunConfig = serde_json::from_str(CONFIG)?;
    let bundle: RolloutInterchangeBundle = serde_json::from_str(ROLLOUT)?;
    // Synthetic rows are approved only for this transport test. The checked-in
    // fixture pin covers every attempt, score, ID, support value and permission.
    if bundle.fixture_digest
        != "sha256:717d7d334133103c5fa5da06b5ddeddd4475eccc75fc75a451050f30d3e419c5"
        || config.job_identity_digest()?
            != "sha256:a958c8085805622283bd2f2a220e2122188aa2259f14051db79ccbdcf47652c9"
    {
        return Err("reference pins differ".into());
    }
    bundle.verify_fixture_digest()?;
    let approval = Approval {
        policy: serde_json::from_value(serde_json::to_value(&bundle.episodes[0].policy)?)?,
        permissions: serde_json::from_value(serde_json::to_value(&bundle.permissions)?)?,
        manifest: config.train_dataset_manifest_digest.clone(),
        bundle_digest: serde_json::from_str::<native::RolloutInterchangeBundle>(ROLLOUT)?
            .canonical_digest()?,
        job_digest: config.job_identity_digest()?,
    };
    Ok(Group {
        config,
        bundle,
        approval,
        backend: "portable",
        device: Value::Null,
        witnesses: None,
    })
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    // A validator child reads only typed files and the parent's out-of-band
    // grant. It never loads weights, authorizes data or publishes a receipt.
    if let [j, job, g, group] = args.as_slice()
        && j == "--job-spec"
        && g == "--group-input"
    {
        let approval: Approval = serde_json::from_reader(io::stdin().lock())?;
        let report = approval.validate(
            &serde_json::from_slice(&fs::read(job)?)?,
            &serde_json::from_slice(&fs::read(group)?)?,
        )?;
        serde_json::to_writer(io::stdout().lock(), &report)?;
        return Ok(());
    }
    if let [mode, out, id] = args.as_slice()
        && mode == "verify"
    {
        let verdict = evidence::verify(Path::new(out), id)?;
        serde_json::to_writer(io::stdout().lock(), &verdict)?;
        return Ok(());
    }
    #[cfg(all(
        feature = "glimmer-proof",
        target_os = "macos",
        target_arch = "aarch64"
    ))]
    if let [mode, root] = args.as_slice()
        && mode == "memory"
    {
        serde_json::to_writer(io::stdout().lock(), &capture::memory(root)?)?;
        return Ok(());
    }
    if let Some(out) = args.get(if args.first().is_some_and(|mode| mode == "reference") {
        1
    } else {
        2
    }) && Path::new(out).try_exists()?
    {
        return Err("an unused output directory is required for each draw".into());
    }
    let (mut group, out, mode, id) = match args.as_slice() {
        [mode, out] if mode == "reference" => (reference()?, out, mode, "reference"),
        #[cfg(all(
            feature = "glimmer-proof",
            any(
                all(target_os = "macos", target_arch = "aarch64"),
                all(target_os = "windows", target_arch = "x86_64", target_env = "msvc")
            )
        ))]
        [mode, root, out, id, rest @ ..] => {
            let training = match (mode.as_str(), rest) {
                ("capture", []) => None,
                ("draw" | "draw-staged-mlx", [group, policy @ ..]) => Some((group.as_str(), policy)),
                _ => return Err("expected capture ROOT OUT RUN_ID or draw[-staged-mlx] ROOT OUT JOB_ID GROUP_ID POLICY [PEFT RESUME CHECKPOINT_DIGEST ADAPTER_DIGEST]".into()),
            };
            (
                capture::draw(root, id, mode, training)?,
                out,
                mode,
                id.as_str(),
            )
        }
        _ => return Err("expected reference OUT or capture BF16_ROOT OUT RUN_ID".into()),
    };
    group.config.validate(&Redactor::new())?;
    if group.config.toolchain.backend_revision != RUNTIME_COMMIT {
        return Err("stale candidate".into());
    }
    let out = Path::new(out);
    fs::create_dir(out)?;
    let bridge = NativeInferenceProcessBackend::new(
        group.backend,
        env::current_exe()?,
        vec![],
        group.config.base.config_sha256.clone(),
    );
    let mut report = bridge.transport_glimmer_group(
        out,
        &group.config.to_native_training_job_spec()?,
        &group.bundle,
        &group.approval,
    )?;
    if let Some(witnesses) = group.witnesses.take() {
        use std::io::Write;
        evidence::copy_load_evidence(&mut report, &witnesses);
        let bytes = serde_json::to_vec(&witnesses)?;
        fs::File::create_new(out.join("witnesses.json"))?.write_all(&bytes)?;
        report["witness_digest"] =
            json!(devworks_core::services::evals::rollout_capture::sha256_digest_ref(&bytes));
    }
    report["schema_version"] = json!("devworks.glimmer_bridge.v1");
    report["mode"] = json!(mode);
    report["backend"] = json!(group.backend);
    report["device"] = group.device;
    report["runtime_commit"] = json!(RUNTIME_COMMIT);
    report["run_id"] = json!(id);
    serde_json::to_writer_pretty(fs::File::create_new(out.join("receipt.json"))?, &report)?;
    if matches!(mode.as_str(), "draw" | "draw-staged-mlx") {
        // The trusted trainer consumes the fresh child's pipe after a successful exit.
        // Never persist or reload the grant as part of a bundle.
        serde_json::to_writer(io::stdout().lock(), &group.approval)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use devworks_core::services::{
        evals::{
            rollout_capture::{BaseModelFamily, seal_rollout_bundle},
            training_pilot::{GLIMMER_PILOT_TARGET_MODULES, probe_and_build_grpo_batch},
        },
        router::qualified_adapter::ServingMatrixSource,
    };
    use devworks_engine::evals::rollout_capture::CoreLlmPromptVerifier;

    #[test]
    fn glimmer_contract_matches_pinned_renderer_targets_job_and_probabilities() -> Result<()> {
        let group = reference()?;
        let config = group.config;
        let bundle = group.bundle;
        let job = config.to_native_training_job_spec()?;
        assert_eq!(config.toolchain.backend_revision, RUNTIME_COMMIT);
        assert_eq!(config.template.glimmer_date()?, "2026-09-02");
        assert_eq!(
            serde_json::to_value(&config.template)?,
            serde_json::to_value(native::TemplateIdentity::official_glimmer("2026-09-02")?)?
        );
        assert!(CoreLlmPromptVerifier::for_glimmer_json("{}", &config.template).is_err());
        let report = group.approval.validate(&job, &bundle)?;
        assert_eq!(
            report["bundle_digest"],
            "sha256:651e76cd0b2a22e5a2ab76fb8a673cc6de1550367f46a450278e040bd9c32c6b"
        );
        assert_eq!(report["attempts"], json!(["attempt-0", "attempt-1"]));
        assert_eq!(report["trainable_tokens"], 30);
        assert_eq!(report["flat_reward"], false);
        let targets = report["targets"].as_array().unwrap();
        assert_eq!(targets.len(), 8);
        for projection in GLIMMER_PILOT_TARGET_MODULES {
            assert!(targets.iter().any(|t| t["projection"] == projection));
        }
        let mut all = job.lora;
        all.target_modules = GLIMMER_PILOT_TARGET_MODULES.map(String::from).into();
        let native_lora: native::LoraTrainingSpec =
            serde_json::from_value(serde_json::to_value(all)?)?;
        assert_eq!(native_lora.resolve_glimmer_target_specs()?.len(), 416);
        let probe = probe_and_build_grpo_batch(
            &config,
            std::slice::from_ref(&bundle),
            &bundle.episodes[0].policy,
            &Redactor::new(),
        )?;
        assert_eq!(probe.batch.groups[0].advantages, [1., -1.]);
        assert!(
            serde_json::to_value(ServingMatrixSource::for_family(BaseModelFamily::Glimmer))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn glimmer_limits_and_override_matches_follow_native_resolver() -> Result<()> {
        let mut config = reference()?.config;
        config.max_seq_len = 1_048_577;
        assert!(config.validate(&Redactor::new()).is_err());
        config.max_seq_len -= 1;
        config.validate(&Redactor::new())?;
        for rank in [true, false] {
            for key in [
                "noop",
                "[",
                r"^model\.language_model\.layers\.1\.self_attn\.q_proj",
            ] {
                let mut changed = config.clone();
                if rank {
                    changed.lora.rank_pattern.insert(key.into(), 1);
                } else {
                    changed.lora.alpha_pattern.insert(key.into(), 1.);
                }
                for expanded in [false, true] {
                    if expanded {
                        changed.lora.target_modules.push("self_attn.q_proj".into());
                    }
                    let lora: native::LoraTrainingSpec =
                        serde_json::from_value(serde_json::to_value(&changed.lora)?)?;
                    let admitted = lora.resolve_glimmer_target_specs().is_ok();
                    assert_eq!(admitted, expanded && key.starts_with('^'));
                    assert_eq!(changed.validate(&Redactor::new()).is_ok(), admitted);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn glimmer_rejects_resealed_reconstructions_denied_or_stale_evidence() -> Result<()> {
        let group = reference()?;
        let job = group.config.to_native_training_job_spec()?;
        let approval = group.approval;
        let mut bundle = group.bundle.clone();
        bundle.episodes[0].turns[0].processed_logprobs[0] -= 0.25;
        bundle = seal_rollout_bundle(bundle, &Redactor::new())?;
        assert!(approval.validate(&job, &bundle).is_err());
        let mut bundle = group.bundle.clone();
        bundle.episodes[0].reward.score = 0.375;
        bundle = seal_rollout_bundle(bundle, &Redactor::new())?;
        assert!(approval.validate(&job, &bundle).is_err());
        let mut stale = job.clone();
        stale.lora.rank += 1;
        assert!(approval.validate(&stale, &group.bundle).is_err());
        let mut bundle = group.bundle.clone();
        bundle.permissions.training_authorized = false;
        assert!(seal_rollout_bundle(bundle, &Redactor::new()).is_err());
        for invalid in [
            core_llm::glimmer::IMAGE_TOKEN_ID,
            core_llm::glimmer::VIDEO_TOKEN_ID,
            core_llm::glimmer::VOCAB_SIZE as u32,
        ] {
            let mut bundle = group.bundle.clone();
            bundle.episodes[0].turns[0].prompt_token_ids[0] = invalid;
            assert!(seal_rollout_bundle(bundle, &Redactor::new()).is_err());
        }
        let mut approval = approval;
        approval.policy.policy_version.push_str("-stale");
        assert!(approval.validate(&job, &group.bundle).is_err());
        Ok(())
    }
}
