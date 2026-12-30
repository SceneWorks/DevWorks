//! Private DW-699 producer. Only draw may issue training permission on stdout.
use core_llm::training as native;
use devworks_core::services::evals::{
    rollout_capture::{
        DataPermissionBinding, DatasetSplit, PolicyIdentity, RolloutDestination, RolloutEpisode,
        RolloutTurn, TaskIdentity, nano, seal_rollout_bundle,
    },
    training_pilot::TrainingBaseSpec,
};
use devworks_core::{
    authority::redact::Redactor,
    services::evals::{
        rollout_capture::{RolloutInterchangeBundle, nano::DrawGrant, sha256_digest_ref},
        training_pilot::PilotRunConfig,
    },
};

use devworks_engine::evals::training_pilot::{NativeInferenceProcessBackend, nano::Approval};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{env, fs, io, path::Path};

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "windows", target_arch = "x86_64", target_env = "msvc")
))]
#[path = "nano_bridge/draw.rs"]
mod draw;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "windows", target_arch = "x86_64", target_env = "msvc")
))]
#[path = "nano_bridge/qualification.rs"]
mod qualification;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> std::process::ExitCode {
    // Data-dependent provider and grading diagnostics can contain resolved
    // prompts or replies. Only the parent receives the private success pipe.
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(_) => {
            eprintln!("Nano group refused");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args == ["candidate-revision"] {
        serde_json::to_writer(io::stdout().lock(), candidate_revision()?)?;
        return Ok(());
    }
    if let [cmd, job] = args.as_slice()
        && cmd == "job"
    {
        let contract = Contract::new(job, candidate_revision()?)?;
        serde_json::to_writer(
            io::stdout().lock(),
            &contract.config.to_native_training_job_spec()?,
        )?;
        return Ok(());
    }
    if let [j, job, g, group] = args.as_slice()
        && j == "--job-spec"
        && g == "--group-input"
    {
        let approval: Approval = serde_json::from_reader(io::stdin().lock())?;
        let receipt = approval.validate(
            &serde_json::from_slice(&fs::read(job)?)?,
            &serde_json::from_slice(&fs::read(group)?)?,
        )?;
        serde_json::to_writer(io::stdout().lock(), &receipt)?;
        return Ok(());
    }
    match args.as_slice() {
        [cmd, out] if cmd == "fixture" => fixture(Path::new(out), None),
        [cmd, out, peft] if cmd == "fixture-reference" => fixture(Path::new(out), Some(peft)),
        [cmd, out, peft @ ..] if cmd == "reference" && peft.len() <= 1 => {
            // An older candidate exposes rendering before native interchange.
            // Surface this specific blocker separately from all other errors.
            if !native_wire_supported() {
                eprintln!("candidate trainer does not recognize the Nano family");
                std::process::exit(3);
            }
            reference(Path::new(out), peft.first().map(String::as_str))
        }
        #[cfg(any(
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "windows", target_arch = "x86_64", target_env = "msvc")
        ))]
        [cmd, root, out, job, revision, device] if cmd == "qualify" => {
            qualification::run(root, Path::new(out), job, revision, device)
        }
        #[cfg(any(
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "windows", target_arch = "x86_64", target_env = "msvc")
        ))]
        [cmd, root, out, job, group, policy @ ..] if matches!(cmd.as_str(), "draw" | "verify") => {
            draw::run(cmd, root, Path::new(out), job, group, policy)
        }
        _ => Err("expected reference OUT, draw/verify ROOT OUT JOB GROUP POLICY or qualify ROOT OUT JOB REVISION DEVICE".into()),
    }
}

fn create_private(out: &Path) -> Result<()> {
    let mut dir = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dir.mode(0o700);
    }
    dir.create(out)?;
    Ok(())
}

/// Evidence pins live only in the controller's private producer pipe. A
/// reference receipt never gets this wrapper or becomes a trainer grant.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LiveGrant {
    approval: Approval,
    receipt_digest: String,
    witness_digest: String,
}

fn check_bytes(
    receipt_digest: &str,
    witness_digest: &str,
    receipt: &[u8],
    witnesses: &[u8],
) -> Result<()> {
    if receipt_digest != sha256_digest_ref(receipt)
        || witness_digest != sha256_digest_ref(witnesses)
    {
        return Err("evidence differs from the private dispatch pipe".into());
    }
    Ok(())
}

fn transport(
    out: &Path,
    config: &PilotRunConfig,
    bundle: &RolloutInterchangeBundle,
    approval: &Approval,
    backend: &str,
    witnesses: Option<Value>,
) -> Result<Option<(String, String)>> {
    let bridge = NativeInferenceProcessBackend::new(
        backend,
        env::current_exe()?,
        vec![],
        config.base.config_sha256.clone(),
    );
    let mut receipt = bridge.transport_nano_group(
        out,
        &config.to_native_training_job_spec()?,
        bundle,
        approval,
    )?;
    enrich_receipt(&mut receipt, config, backend, witnesses.as_ref())?;
    write_evidence(out, &receipt, witnesses.as_ref())
}

// Compute both pins from the producer's own buffers, never from the files.
fn write_evidence(
    out: &Path,
    receipt: &Value,
    witnesses: Option<&Value>,
) -> Result<Option<(String, String)>> {
    use std::io::Write;
    let receipt_bytes = serde_json::to_vec_pretty(receipt)?;
    let pins = if let Some(witnesses) = witnesses {
        let bytes = serde_json::to_vec(witnesses)?;
        fs::File::create_new(out.join("witnesses.json"))?.write_all(&bytes)?;
        Some((sha256_digest_ref(&receipt_bytes), sha256_digest_ref(&bytes)))
    } else {
        None
    };
    fs::File::create_new(out.join("receipt.json"))?.write_all(&receipt_bytes)?;
    Ok(pins)
}

fn enrich_receipt(
    receipt: &mut Value,
    config: &PilotRunConfig,
    backend: &str,
    witnesses: Option<&Value>,
) -> Result<()> {
    if let Some(witnesses) = witnesses {
        receipt["witness_digest"] = json!(sha256_digest_ref(&serde_json::to_vec(witnesses)?));
        receipt["device"] = witnesses["device"].clone();
        receipt["pid"] = witnesses["pid"].clone();
    }
    receipt["schema_version"] = json!("devworks.nano_bridge.v1");
    receipt["backend"] = json!(backend);
    if backend == "portable" {
        receipt["fixture_producer_revision"] = json!(config.producer_revision);
    } else {
        receipt["runtime_commit"] = json!(config.toolchain.backend_revision);
    }
    Ok(())
}

struct Contract {
    config: PilotRunConfig,
    policy: PolicyIdentity,
    task: native::DevWorksGrpoTaskSpec,
    identity: TaskIdentity,
    permissions: DataPermissionBinding,
}

fn candidate_revision() -> Result<&'static str> {
    let revision = option_env!("DW_NANO_RUNTIME_COMMIT").ok_or("missing candidate revision")?;
    if revision.len() != 40
        || !revision
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        || revision.bytes().all(|b| b == b'0')
        || revision == devworks_adapters::local_inference::catalog::RUNTIME_COMMIT
    {
        return Err("invalid or published candidate identity".into());
    }
    Ok(revision)
}

fn check_id(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 96
        || !value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        return Err("invalid job or group".into());
    }
    Ok(())
}

impl Contract {
    /// Serving-only proof of a previously committed deterministic PEFT.
    /// A learned update still needs the separately pinned optimizer resume.
    fn bind_reference(&mut self, peft: &str, pin: &str) -> Result<core_llm::LlmAdapterSpec> {
        use core_llm::adapter::nemochonk::{reference, validate_peft_adapter};
        if pin != reference::DIGEST || self.policy.adapter_digest.is_some() {
            return Err("unapproved or already bound reference".into());
        }
        let spec = core_llm::LlmAdapterSpec::from_source(peft)
            .with_expected_digest(pin)
            .with_expected_base_model(&self.policy.base_model_repo)
            .with_expected_base_config_sha256(&self.policy.base_config_sha256);
        let checked = validate_peft_adapter(&spec)?;
        if checked.identity.adapter_digest != pin {
            return Err("reference adapter identity changed".into());
        }
        self.policy.policy_version =
            native::next_grpo_policy_version(&self.config.initial_policy_version, 1);
        self.policy.adapter_digest = Some(pin.into());
        nano::validate_policy(&self.policy)?;
        Ok(spec)
    }

    fn new(job: &str, revision: &str) -> Result<Self> {
        check_id(job)?;
        let task = native::DevWorksGrpoTaskSpec::qwen4_json_patch_task();
        let identity = serde_json::from_value(serde_json::to_value(task.to_task_identity())?)?;
        let base = TrainingBaseSpec::official_nemo_chonk_nano();
        let policy = PolicyIdentity {
            policy_version: "base".into(),
            base_family: base.family,
            base_model_repo: base.repo_id.clone(),
            base_model_revision: base.revision.clone(),
            base_config_sha256: base.config_sha256.clone(),
            adapter_digest: None,
            template: nano::template(),
        };
        let sampling = core_llm::nemochonk::capabilities()
            .model_sampling_defaults
            .ok_or("missing provider sampling defaults")?
            .thinking;
        let scope = json!({
            "sampling":native::SamplingSupport::from_sampling(&sampling, None),
            "task": identity, "purpose": "dw-699-disposable-parser-v1",
            "split": "training", "destination": "local_native_training",
            "rights": ["resolved_prompts","sampled_tokens","rewards","derived_artifacts"],
            "template":policy.template, "runtime":revision,
        });
        let manifest = sha256_digest_ref(&serde_json::to_vec(&scope)?);
        let permissions = DataPermissionBinding {
            training_authorized: true,
            derived_data_authorized: true,
            destination: RolloutDestination::LocalNativeTraining,
            external_use_approved: false,
            denied_or_quarantined: false,
            permission_digest: sha256_digest_ref(format!("dw-699/local/v1/{manifest}").as_bytes()),
        };
        let producer_revision = if revision == "dw-699-synthetic-v1" {
            revision.into()
        } else {
            sha256_digest_ref(
                concat!(
                    include_str!("nano_bridge.rs"),
                    include_str!("nano_bridge/draw.rs"),
                    include_str!("nano_bridge/qualification.rs"),
                    include_str!("../src/evals/training_pilot/nano.rs"),
                )
                .as_bytes(),
            )
        };
        let mut config = PilotRunConfig::for_base_model(
            "dw-699-nano",
            job,
            producer_revision,
            base,
            policy.template.clone(),
            manifest,
            sha256_digest_ref(b"dw-699/no-development-data"),
            "base",
        );
        config.toolchain.backend_revision = revision.into();
        config.sampler.support = serde_json::from_value(serde_json::to_value(
            native::SamplingSupport::from_sampling(&sampling, None),
        )?)?;
        config.grpo.group_size = 2;
        config.grouping.attempts_per_case = 2;
        config.grouping.min_group_size = 2;
        config.caps.max_steps = 2;
        config.max_seq_len = 4096;
        config.validate(&Redactor::new())?;
        Ok(Self {
            config,
            policy,
            task,
            identity,
            permissions,
        })
    }

    fn score(
        &self,
        group: &str,
        index: usize,
        turn: RolloutTurn,
        answer: &str,
    ) -> Result<RolloutEpisode> {
        devworks_core::services::evals::rollout_capture::assert_canonical_redaction_clean(
            answer,
            &Redactor::new(),
        )?;
        if turn.attempt_id != format!("{group}-draw-{index}") {
            return Err("draw was not dispatched for this attempt".into());
        }
        let witness = native::grade_devworks_episode_in_throwaway_workspace(
            &self.task,
            answer,
            &turn.sampled_token_ids,
        )?;
        Ok(RolloutEpisode {
            episode_id: format!("{group}-episode-{index}"),
            attempt_id: format!("{group}-attempt-{index}"),
            group_id: group.into(),
            retry_index: index.try_into()?,
            task: self.identity.clone(),
            policy: self.policy.clone(),
            turns: vec![turn],
            reward: serde_json::from_value(serde_json::to_value(witness.to_reward_record())?)?,
        })
    }

    fn seal(&self, group: &str, episodes: Vec<RolloutEpisode>) -> Result<RolloutInterchangeBundle> {
        let cfg = &self.config;
        let grant = DrawGrant {
            group_id: group,
            dataset_manifest_digest: &cfg.train_dataset_manifest_digest,
            permissions: &self.permissions,
            task: &self.identity,
            policy: &self.policy,
            sampling: &cfg.sampler.support,
            group_size: cfg.grpo.group_size,
        };
        let bundle = seal_rollout_bundle(
            RolloutInterchangeBundle {
                schema_version: native::ROLLOUT_INTERCHANGE_SCHEMA_VERSION.into(),
                producer_repo: "SceneWorks/DevWorks".into(),
                producer_revision: cfg.producer_revision.clone(),
                dataset_manifest_digest: cfg.train_dataset_manifest_digest.clone(),
                fixture_digest: String::new(),
                split: DatasetSplit::Training,
                permissions: self.permissions.clone(),
                episodes,
            },
            &Redactor::new(),
        )?;
        grant.verify(&bundle)?;
        Ok(bundle)
    }

    fn authorize(
        &self,
        group: &str,
        episodes: Vec<RolloutEpisode>,
    ) -> Result<(RolloutInterchangeBundle, Approval)> {
        let bundle = self.seal(group, episodes)?;
        let cfg = &self.config;
        let approval = Approval {
            manifest: cfg.train_dataset_manifest_digest.clone(),
            bundle_digest: serde_json::from_value::<native::RolloutInterchangeBundle>(
                serde_json::to_value(&bundle)?,
            )?
            .canonical_digest()?,
            job_digest: cfg.job_identity_digest()?,
            policy: self.policy.clone(),
            permissions: self.permissions.clone(),
        };
        Ok((bundle, approval))
    }
}

// Deliberately synthetic sampler rows exercise permission, score, and job
// interchange only. The CLI never sends a grant for this fixture to a trainer.
fn synthetic(reference: Option<&str>) -> Result<(Contract, &'static str, Vec<RolloutEpisode>)> {
    let mut contract = Contract::new("nano-reference", "dw-699-synthetic-v1")?;
    let (group, token) = match reference {
        Some(peft) => {
            contract.bind_reference(peft, core_llm::adapter::nemochonk::reference::DIGEST)?;
            ("nano-synthetic-reference", 2700)
        }
        None => ("nano-synthetic", 1700),
    };
    let mut episodes = Vec::new();
    for (i, answer) in [
        r#"{"file":"src/parser.rs","symbol":"parse_i32","fix":"trim","tests":[" 42 ","-7"]}"#,
        "{}",
    ]
    .iter()
    .enumerate()
    {
        let turn: RolloutTurn = serde_json::from_value(json!({
            "turn_index":0, "context_epoch":0, "attempt_id":format!("{group}-draw-{i}"),
            "policy_version":contract.policy.policy_version, "prompt_token_ids":[1,3,25415,4],
            "sampled_token_ids":[token + i,2], "processed_logprobs":[-0.75,-0.5],
            "sampling_support":contract.config.sampler.support, "action_mask":[0,0,0,0,1,1],
            "tool_receipts":[], "finish_reason":"stop",
        }))?;
        episodes.push(contract.score(group, i, turn, answer)?);
    }
    Ok((contract, group, episodes))
}

/// Export deterministic DevWorks rows before the native family lands. No
/// permission pipe, mutable training state, or upstream receipt is produced.
fn fixture(out: &Path, reference: Option<&str>) -> Result<()> {
    let (contract, id, episodes) = synthetic(reference)?;
    let group = contract.seal(id, episodes)?;
    let job = contract.config.to_native_training_job_spec()?;
    create_private(out)?;
    serde_json::to_writer(fs::File::create_new(out.join("job.json"))?, &job)?;
    serde_json::to_writer(
        fs::File::create_new(out.join("rollout.json"))?,
        &serde_json::to_value(group)?,
    )?;
    Ok(())
}

fn native_wire_supported() -> bool {
    let family = TrainingBaseSpec::official_nemo_chonk_nano().family;
    serde_json::from_value::<native::TrainingBaseFamily>(json!(family)).is_ok()
}

fn reference(out: &Path, peft: Option<&str>) -> Result<()> {
    let (contract, id, episodes) = synthetic(peft)?;
    let (bundle, approval) = contract.authorize(id, episodes)?;
    let config = contract.config;
    create_private(out)?;
    transport(out, &config, &bundle, &approval, "portable", None)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_edits_cannot_replace_the_producers_placement_or_sampler_pins() -> Result<()> {
        let (contract, _, _) = synthetic(None)?;
        let traces = |device: Value| {
            let mut summary = device.clone();
            summary["observations"] = json!(2);
            json!({
                "device":summary, "pid":42,
                "samplers":[{"device":device,"sampler":"device"},{"device":device,"sampler":"device"}],
            })
        };
        let mut rows = traces(json!({"backend":"mlx","device":"metal",
            "source":"mlx-selected-stream","compute_capability":null}));
        let receipt = |backend: &str, witnesses: &Value| -> Result<Vec<u8>> {
            let mut report = json!({"group_id":"challenge-A"});
            enrich_receipt(&mut report, &contract.config, backend, Some(witnesses))?;
            Ok(serde_json::to_vec_pretty(&report)?)
        };
        let original = receipt("mlx-llama", &rows)?;
        let observed = serde_json::to_vec(&rows)?;
        let producer_receipt = sha256_digest_ref(&original);
        let producer_witness = sha256_digest_ref(&observed);
        let check = |r: &[u8], w: &[u8]| check_bytes(&producer_receipt, &producer_witness, r, w);
        check(&original, &observed)?;
        let forged = traces(
            json!({"source":"cuda-current-context","backend":"candle-cuda",
            "device":"cuda:0","compute_capability":[12,0]}),
        );
        let altered = serde_json::to_vec(&forged)?;
        let rewritten = receipt("candle-llama", &forged)?;
        assert!(check(&rewritten, &altered).is_err());
        assert!(check(&rewritten, &observed).is_err());
        rows["samplers"][0]["sampler"] = json!("host:penalty");
        let altered = serde_json::to_vec(&rows)?;
        assert!(check(&original, &altered).is_err());
        assert!(check(&receipt("mlx-llama", &rows)?, &altered).is_err());
        assert!(check(&[], &observed).is_err());
        assert!(check(&original, &[]).is_err());
        Ok(())
    }

    #[test]
    fn grant_requires_unchanged_scope_fresh_draws_and_active_policy() -> Result<()> {
        let (mut contract, group, rows) = synthetic(None)?;
        contract.config.to_native_training_job_spec()?;
        let sealed = contract.seal(group, rows.clone())?;
        sealed.verify_fixture_digest()?;
        assert_ne!(
            sealed.episodes[0].reward.score,
            sealed.episodes[1].reward.score
        );
        assert!(contract.seal("different", rows.clone()).is_err());
        let mut reused = rows.clone();
        reused[1].turns[0]
            .attempt_id
            .clone_from(&rows[0].turns[0].attempt_id);
        assert!(contract.seal(group, reused).is_err());
        let mut stale = rows.clone();
        stale[1].turns[0].sampling_support.temperature *= 0.5;
        assert!(contract.seal(group, stale).is_err());
        let mut invalid = rows.clone();
        invalid[0].turns[0].processed_logprobs[0] = f32::NAN;
        assert!(contract.seal(group, invalid).is_err());
        let mut invalid = rows.clone();
        invalid[0].turns[0].action_mask[0] = 1;
        assert!(contract.seal(group, invalid).is_err());
        let mut invalid = rows.clone();
        invalid[0].turns[0].sampled_token_ids.pop();
        assert!(contract.seal(group, invalid).is_err());
        contract.policy.policy_version = "base-step-1".into();
        contract.policy.adapter_digest = Some(sha256_digest_ref(b"independent fixture"));
        assert!(contract.seal(group, rows).is_err());
        for bad in ["", "../old", "space group", "job/old", "name:secret"] {
            assert!(check_id(bad).is_err());
        }
        Ok(())
    }

    #[test]
    fn reference_requires_a_reviewed_pin_and_validated_bytes_before_policy_change() -> Result<()> {
        let (mut contract, _, _) = synthetic(None)?;
        let policy = contract.policy.clone();
        assert!(
            contract
                .bind_reference("missing", &sha256_digest_ref(b"stale"))
                .is_err()
        );
        assert!(
            contract
                .bind_reference("", core_llm::adapter::nemochonk::reference::DIGEST)
                .is_err()
        );
        assert_eq!(contract.policy, policy);
        Ok(())
    }

    #[test]
    fn native_admission_refuses_unknown_family_and_stale_or_resealed_rows() -> Result<()> {
        let (contract, group, episodes) = synthetic(None)?;
        let admitted = contract.authorize(group, episodes);
        // SW-7713 can render Nano before SW-7720 extends the trainer enum.
        // Require a typed refusal on that candidate. Once the enum exists,
        // admission and every negative assertion below are mandatory.
        if !native_wire_supported() {
            let Err(refusal) = admitted else {
                return Err("consumer granted an unknown family".into());
            };
            let unsupported = refusal
                .downcast_ref::<serde_json::Error>()
                .ok_or("unexpected upstream error")?;
            assert!(unsupported.is_data());
            assert!(
                unsupported
                    .to_string()
                    .contains(contract.config.base.family.as_str())
            );
            return Ok(());
        }
        let (original, mut approval) = admitted?;
        let config = contract.config;
        let mut job = config.to_native_training_job_spec()?;
        let receipt = approval.validate(&job, &original)?;
        assert_eq!(receipt["trainable_tokens"], 4);
        assert_eq!(receipt["flat_reward"], false);
        let mut changed = original.clone();
        changed.episodes[0].turns[0].processed_logprobs[0] -= 0.25;
        let resealed = seal_rollout_bundle(changed, &Redactor::new())?;
        assert!(approval.validate(&job, &resealed).is_err());
        let mut changed = original.clone();
        changed.episodes[0].reward.score = 0.375;
        let resealed = seal_rollout_bundle(changed, &Redactor::new())?;
        assert!(approval.validate(&job, &resealed).is_err());
        let mut changed = original.clone();
        changed.permissions.derived_data_authorized = false;
        assert!(approval.validate(&job, &changed).is_err());
        job.seed ^= 1;
        assert!(approval.validate(&job, &original).is_err());
        job.seed ^= 1;
        approval.policy.policy_version = "base-step-1".into();
        assert!(approval.validate(&job, &original).is_err());
        Ok(())
    }
}
