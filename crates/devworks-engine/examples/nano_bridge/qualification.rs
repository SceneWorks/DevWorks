//! Pre-release, serving-only process proof. The draw pipe never leaves this parent.
use super::*;
use core_llm::adapter::nemochonk::reference;
use std::io::Write;
use std::process::{Command, Stdio};

/// Check the private verifier's result against dispatch, before reading a score.
fn bind(
    grant: &LiveGrant,
    verified: &Value,
    pid: u32,
    device: &str,
    group: &str,
    contract: &Contract,
) -> Result<()> {
    let attempts: Vec<_> = (0..contract.config.grpo.group_size)
        .map(|i| format!("{group}-draw-{i}"))
        .collect();
    if verified["pid"] != pid
        || verified["device"]["backend"] != device
        || verified["group_id"] != group
        || verified["attempts"] != json!(attempts)
        || verified["policy"] != json!(contract.policy)
        || verified["job_digest"] != contract.config.job_identity_digest()?
        || verified["bundle_digest"] != grant.approval.bundle_digest
        || verified["witness_digest"] != grant.witness_digest
        || verified["receipt_digest"] != grant.receipt_digest
        || grant.approval.policy != contract.policy
        || grant.approval.permissions != contract.permissions
    {
        return Err("live dispatch and verifier disagree".into());
    }
    Ok(())
}

fn sample_pair_member(
    root: &str,
    out: &Path,
    contract: &Contract,
    device: &str,
    policy: &[&str],
) -> Result<Value> {
    let mut nonce = [0u8; 32];
    getrandom::fill(&mut nonce).map_err(|_| "draw ID unavailable")?;
    let group = devworks_core::fingerprint::sha256_hex(&nonce);
    let exe = env::current_exe()?;
    let args = [
        root,
        out.to_str().ok_or("invalid proof path")?,
        &contract.config.job_id,
        &group,
    ];
    let child = Command::new(&exe)
        .arg("draw")
        .args(args)
        .args(policy)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let pid = child.id();
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err("live draw refused".into());
    }
    let grant: LiveGrant = serde_json::from_slice(&output.stdout)?;
    let mut verifier = Command::new(exe)
        .arg("verify")
        .args(args)
        .args(policy)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let sent = verifier
        .stdin
        .take()
        .ok_or("verification pipe closed")?
        .write_all(&output.stdout);
    let checked = verifier.wait_with_output()?;
    sent?;
    if !checked.status.success() {
        return Err("native verification refused".into());
    }
    let verified = serde_json::from_slice(&checked.stdout)?;
    bind(&grant, &verified, pid, device, &group, contract)?;
    let read = |name| fs::read(out.join(name));
    let receipt = read("receipt.json")?;
    check_bytes(
        &grant.receipt_digest,
        &grant.witness_digest,
        &receipt,
        &read("witnesses.json")?,
    )?;
    let job = contract.config.to_native_training_job_spec()?;
    let rows = serde_json::from_slice(&read("rollout.json")?)?;
    let expected = grant.approval.validate(&job, &rows)?;
    if read("job.json")? != serde_json::to_vec(&job)?
        || expected["group_id"] != group
        || expected["attempts"] != verified["attempts"]
        || expected["job_digest"] != verified["job_digest"]
    {
        return Err("group changed before qualification".into());
    }
    Ok(json!({
        "receipt_digest":grant.receipt_digest,"witness_digest":grant.witness_digest,
        "bundle_digest":grant.approval.bundle_digest, "job_digest":expected["job_digest"],
        "campaign_group": group, "observations":contract.config.grpo.group_size,
        "pid":pid, "device":verified["device"], "adapter_digest":contract.policy.adapter_digest,
        "trainable_tokens":expected["trainable_tokens"],"flat_reward":expected["flat_reward"],
        "policy_version":contract.policy.policy_version,
    }))
}

pub(super) fn run(root: &str, out: &Path, job: &str, revision: &str, device: &str) -> Result<()> {
    if !matches!(device, "mlx" | "candle-cuda") || candidate_revision()? != revision {
        return Err("wrong runtime or backend for live qualification".into());
    }
    if (cfg!(target_os = "macos") && device != "mlx")
        || (cfg!(target_os = "windows") && device != "candle-cuda")
    {
        return Err("campaign is assigned to another platform".into());
    }
    let mut contract = Contract::new(job, revision)?;
    create_private(out)?;
    let peft = out.join("reference-peft");
    reference::write(&peft)?;
    let path = peft.to_str().ok_or("non-UTF8 adapter path")?;
    let base = sample_pair_member(root, &out.join("base"), &contract, device, &["base"])?;
    contract.bind_reference(path, reference::DIGEST)?;
    let adapted = sample_pair_member(
        root,
        &out.join("reference"),
        &contract,
        device,
        &["reference", path, reference::DIGEST],
    )?;
    if base["job_digest"] != adapted["job_digest"]
        || base["campaign_group"] == adapted["campaign_group"]
        || base["bundle_digest"] == adapted["bundle_digest"]
    {
        return Err("mismatched or repeated sample group".into());
    }
    serde_json::to_writer(
        io::stdout().lock(),
        &json!({
            "runtime_commit":revision, "training_grant":false, "base":base, "reference":adapted
        }),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_requires_its_own_producer_process_and_observation_pins() -> Result<()> {
        let (contract, group, rows) = synthetic(None)?;
        let (_, approval) = contract.authorize(group, rows)?;
        let grant = LiveGrant {
            approval,
            receipt_digest: sha256_digest_ref(b"test-receipt"),
            witness_digest: sha256_digest_ref(b"test-witnesses"),
        };
        let verified = json!({
            "pid":17,"device":{"backend":"mlx"},"group_id":group,
            "attempts":[format!("{group}-draw-0"),format!("{group}-draw-1")],
            "policy":contract.policy, "job_digest":grant.approval.job_digest,
            "bundle_digest":grant.approval.bundle_digest, "receipt_digest":grant.receipt_digest,
            "witness_digest":grant.witness_digest
        });
        bind(&grant, &verified, 17, "mlx", group, &contract)?;
        assert!(bind(&grant, &verified, 18, "mlx", group, &contract).is_err());
        assert!(bind(&grant, &verified, 17, "candle-cuda", group, &contract).is_err());
        assert!(bind(&grant, &verified, 17, "mlx", "stale", &contract).is_err());
        for key in [
            "attempts",
            "job_digest",
            "bundle_digest",
            "witness_digest",
            "receipt_digest",
            "policy",
        ] {
            let mut changed = verified.clone();
            changed[key] = Value::Null;
            assert!(
                bind(&grant, &changed, 17, "mlx", group, &contract).is_err(),
                "{key}"
            );
        }
        Ok(())
    }
}
