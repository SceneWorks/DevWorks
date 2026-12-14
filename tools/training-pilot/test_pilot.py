#!/usr/bin/env python3
"""Unit tests for the DW-476 bounded training pilot CLI (`tools/training-pilot/pilot.py`)."""

from __future__ import annotations

import copy
import hashlib
import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any

TOOL_DIR = Path(__file__).resolve().parent
REPO_ROOT = TOOL_DIR.parent.parent
PILOT_PY = TOOL_DIR / "pilot.py"
QWEN4_CFG = TOOL_DIR / "configs" / "qwen4-35b-a3b-pilot.json"
QWEN38_CFG = TOOL_DIR / "configs" / "qwen38-27b-dry-run.json"
DW475_FIXTURE = (
    REPO_ROOT / "crates" / "devworks-engine" / "tests" / "fixtures" / "dw475_rollout_interchange_v1.json"
)

sys.path.insert(0, str(TOOL_DIR))
import pilot  # noqa: E402


def run_cli(*args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(PILOT_PY), *args],
        capture_output=True,
        text=True,
        check=False,
    )


def make_pinned_qwen38_train_bundle(cfg: dict[str, Any]) -> dict[str, Any]:
    """Extract the recorded DW-475 Qwen 3.8 episodes, bind to pinned official Qwen3.8 base, and seal."""
    raw = json.loads(DW475_FIXTURE.read_text(encoding="utf-8"))
    q38_eps = [ep for ep in raw["episodes"] if ep["policy"]["base_family"] == "qwen38_dense"]
    assert len(q38_eps) == 2
    for ep in q38_eps:
        ep["policy"]["base_model_repo"] = cfg["base"]["repo_id"]
        ep["policy"]["base_model_revision"] = cfg["base"]["revision"]
        ep["policy"]["base_config_sha256"] = cfg["base"]["config_sha256"]
        ep["policy"]["template"] = copy.deepcopy(cfg["template"])
    bundle = copy.deepcopy(raw)
    bundle["episodes"] = q38_eps
    bundle["dataset_manifest_digest"] = cfg["train_dataset_manifest_digest"]
    bundle["fixture_digest"] = pilot.compute_bundle_fixture_digest(bundle)
    return bundle


def make_disjoint_dev_bundle(cfg: dict[str, Any], train_bundle: dict[str, Any]) -> dict[str, Any]:
    """Create a genuinely disjoint development-split bundle with valid manifest & fixture digests."""
    dev = copy.deepcopy(train_bundle)
    dev["split"] = "development"
    dev["dataset_manifest_digest"] = cfg["dev_dataset_manifest_digest"]
    for idx, ep in enumerate(dev["episodes"]):
        ep["episode_id"] = f"ep-dev-holdout-{idx}"
        ep["attempt_id"] = f"att-dev-holdout-{idx}"
        ep["group_id"] = "grp-dev-holdout-01"
        ep["task"]["task_id"] = "task-dev-holdout-01"
        ep["task"]["case_identity"] = "case-dev-holdout-01"
        ep["task"]["lineage_id"] = "lineage-dev-holdout-01"
        for t_idx, turn in enumerate(ep["turns"]):
            turn["attempt_id"] = f"att-dev-holdout-{idx}-t{t_idx}"
    dev["fixture_digest"] = pilot.compute_bundle_fixture_digest(dev)
    return dev


def write_valid_peft_and_resume(
    peft_dir: Path,
    resume_dir: Path,
    cfg: dict[str, Any],
    *,
    step: int = 1,
    optimizer_step: int = 1,
    policy_version: str | None = None,
) -> tuple[dict[str, Any], dict[str, Any]]:
    acfg = {
        "peft_type": "LORA",
        "task_type": "CAUSAL_LM",
        "base_model_name_or_path": cfg["base"]["repo_id"],
        "revision": cfg["base"]["revision"],
        "r": cfg["lora"]["rank"],
        "lora_alpha": float(cfg["lora"]["alpha"]),
        "use_rslora": bool(cfg["lora"]["use_rslora"]),
        "bias": "none",
        "target_modules": list(cfg["lora"]["target_modules"]),
        "target_parameters": [],
    }
    tensors: dict[str, list[float]] = {}
    for idx, mod in enumerate(cfg["lora"]["target_modules"]):
        stem = f"base_model.model.model.language_model.layers.0.{mod}"
        tensors[f"{stem}.lora_A.weight"] = [0.01 * (idx + 1)] * 8
        tensors[f"{stem}.lora_B.weight"] = [0.002 * (idx + 1)] * 8
    pilot.atomic_write_peft_dir(
        peft_dir,
        pilot.canonical_json(acfg).encode("utf-8"),
        pilot.encode_f32_safetensors(tensors),
    )
    peft_receipt = pilot.verify_peft_dir(peft_dir, cfg)

    pv = policy_version or cfg["initial_policy_version"]
    job_digest = pilot.compute_job_identity_digest(cfg)
    resume_state = {
        "schema_version": pilot.NATIVE_RESUME_SCHEMA,
        "status": "committed",
        "job_identity_digest": job_digest,
        "base": pilot._canonical_base(cfg["base"]),
        "template": cfg["template"],
        "dataset_digest": cfg["train_dataset_manifest_digest"],
        "step": step,
        "optimizer_step": optimizer_step,
        "policy_version": pv,
        "adapter_digest": peft_receipt["adapter_digest"],
        "peft_weights_sha256": peft_receipt["weights_sha256"],
        "peft_config_sha256": peft_receipt["config_sha256"],
        "rng_state": {"seed": cfg["seed"], "step_cursor": step, "draw_counter": 16, "stream_version": "sw-rng-v1"},
        "metrics": {"loss": 0.25, "mean_reward": 0.5, "kl_divergence": 0.01, "grad_norm": 0.5, "tokens_processed": 16},
    }
    policy_state = {
        "policy_version": pv,
        "accepted_groups": 1,
        "rejected_groups": 0,
        "flat_reward_groups": 0,
        "last_committed_group_ids": ["grp-qwen38-parser-01"],
        "last_committed_episode_ids": ["ep-qwen38_dense-r0", "ep-qwen38_dense-r1"],
    }
    opt_bytes = pilot.encode_f32_safetensors({"m.w": [0.1] * 8})
    rs_bytes = pilot.canonical_json(resume_state).encode("utf-8")
    ps_bytes = pilot.canonical_json(policy_state).encode("utf-8")
    files = {
        "optimizer_state.safetensors": {"size_bytes": len(opt_bytes), "sha256": pilot.sha256_hex(opt_bytes)},
        "policy_state.json": {"size_bytes": len(ps_bytes), "sha256": pilot.sha256_hex(ps_bytes)},
        "resume_state.json": {"size_bytes": len(rs_bytes), "sha256": pilot.sha256_hex(rs_bytes)},
    }
    h = hashlib.sha256()
    h.update(f"schema_version={pilot.NATIVE_RESUME_SCHEMA}\n".encode("utf-8"))
    for fname in sorted(files):
        h.update(f"{fname} {files[fname]['size_bytes']} {files[fname]['sha256']}\n".encode("utf-8"))
    cd = "sha256:" + h.hexdigest()
    complete = {"schema_version": pilot.NATIVE_RESUME_SCHEMA, "checkpoint_digest": cd, "files": files}

    resume_dir.mkdir(parents=True, exist_ok=True)
    (resume_dir / "resume_state.json").write_bytes(rs_bytes)
    (resume_dir / "policy_state.json").write_bytes(ps_bytes)
    (resume_dir / "optimizer_state.safetensors").write_bytes(opt_bytes)
    (resume_dir / "complete.json").write_bytes(pilot.canonical_json(complete).encode("utf-8"))
    resume_receipt = pilot.verify_resume_dir(resume_dir, peft_dir, cfg)
    return peft_receipt, resume_receipt


class TrainingPilotCliTests(unittest.TestCase):
    def test_validate_pinned_qwen4_and_qwen38_configs_and_job_identity_digest(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            native_out = Path(tmp) / "qwen4_job.json"
            res4 = run_cli("validate-config", "--config", str(QWEN4_CFG), "--emit-native-job", str(native_out))
            self.assertEqual(res4.returncode, 0, res4.stderr)
            parsed4 = json.loads(res4.stdout)
            job = json.loads(native_out.read_text(encoding="utf-8"))
            self.assertEqual(job["schema_version"], "sceneworks.llm_lora_job.v1")
            self.assertEqual(job["base"]["repo_id"], "Qwen/Qwen4-35B-A3B")
            self.assertEqual(job["lora"]["target_parameters"], [])
            self.assertTrue(pilot.is_digest_ref(parsed4["job_identity_digest"]))

            # Verify deterministic IEEE-754 bit encoding in compute_job_identity_digest (-0.0 == 0.0).
            cfg4 = json.loads(QWEN4_CFG.read_text(encoding="utf-8"))
            cfg4_neg_zero = copy.deepcopy(cfg4)
            cfg4_neg_zero["optimizer"]["weight_decay"] = -0.0
            cfg4_pos_zero = copy.deepcopy(cfg4)
            cfg4_pos_zero["optimizer"]["weight_decay"] = 0.0
            self.assertEqual(
                pilot.compute_job_identity_digest(cfg4_neg_zero),
                pilot.compute_job_identity_digest(cfg4_pos_zero),
            )

            res38 = run_cli("validate-config", "--config", str(QWEN38_CFG))
            self.assertEqual(res38.returncode, 0, res38.stderr)
            parsed38 = json.loads(res38.stdout)
            self.assertEqual(parsed38["base"]["repo_id"], "Qwen/Qwen3.8-27B")
            self.assertTrue(pilot.is_digest_ref(parsed38["job_identity_digest"]))
            self.assertNotEqual(parsed4["job_identity_digest"], parsed38["job_identity_digest"])

    def test_qwen38_dry_run_batch_from_recorded_dw475_fixture_is_deterministic(self) -> None:
        cfg = json.loads(QWEN38_CFG.read_text(encoding="utf-8"))
        with tempfile.TemporaryDirectory() as tmp:
            train_path = Path(tmp) / "q38_train.json"
            train_path.write_text(json.dumps(make_pinned_qwen38_train_bundle(cfg)), encoding="utf-8")

            res_a = run_cli("dry-run-batch", "--config", str(QWEN38_CFG), "--bundle", str(train_path))
            res_b = run_cli("dry-run-batch", "--config", str(QWEN38_CFG), "--bundle", str(train_path))
            self.assertEqual(res_a.returncode, 0, res_a.stderr)
            self.assertEqual(res_b.returncode, 0, res_b.stderr)
            out_a = json.loads(res_a.stdout)
            out_b = json.loads(res_b.stdout)
            self.assertEqual(out_a["batch"]["batch_digest"], out_b["batch"]["batch_digest"])
            self.assertEqual(out_a["probe"]["counts"]["usable"], 1)
            self.assertEqual(out_a["batch"]["total_groups"], 1)
            self.assertEqual(out_a["batch"]["groups"][0]["group_id"], "grp-qwen38-parser-01")
            # Full probe group fields emitted.
            grp = out_a["probe"]["groups"][0]
            self.assertGreater(grp["trainable_tokens"], 0)
            self.assertTrue(pilot.is_digest_ref(grp["sampling_evidence_digest"]))
            self.assertEqual(len(grp["reward_evidence_digests"]), 2)

    def test_mismatched_base_family_or_revision_classified_invalid_never_skipped(self) -> None:
        # Raw DW475 fixture has both qwen38_dense (with non-pinned rev) and qwen4_moe episodes.
        # Neither may be silently skipped; both groups MUST be classified `invalid` (`policy_identity_mismatch`).
        res = run_cli("probe", "--config", str(QWEN38_CFG), "--bundle", str(DW475_FIXTURE))
        self.assertEqual(res.returncode, 0, res.stderr)
        probe = json.loads(res.stdout)
        self.assertEqual(probe["counts"]["total"], 2)
        self.assertEqual(probe["counts"]["usable"], 0)
        self.assertEqual(probe["counts"]["invalid"], 2)
        self.assertEqual(probe["rejection_breakdown"].get("policy_identity_mismatch"), 2)

    def test_refuses_sealed_final_frozen_targets_caps_and_bool_or_invalid_config_fields(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base_cfg = json.loads(QWEN4_CFG.read_text(encoding="utf-8"))

            cases: list[tuple[str, Any, str]] = [
                ("sealed", lambda c: c.__setitem__("dev_split", "sealed_final"), "sealed_final_split_forbidden"),
                ("frozen", lambda c: c["lora"]["target_modules"].append("mlp.gate"), "unsupported_or_frozen_target"),
                ("cap", lambda c: c["caps"].__setitem__("max_spend_usd", 0.01), "pre_dispatch_cap_exceeded"),
                ("bool_rank", lambda c: c["lora"].__setitem__("rank", True), "invalid_lora_spec"),
                ("bool_steps", lambda c: c["caps"].__setitem__("max_steps", True), "invalid_resource_caps"),
                ("bad_lr", lambda c: c["optimizer"].__setitem__("lr", -1e-5), "invalid_field"),
                ("bad_clip_low", lambda c: c["grpo"].__setitem__("clip_eps_low", 1.0), "invalid_field"),
                ("bad_seq_len", lambda c: c.__setitem__("max_seq_len", 1), "invalid_field"),
                ("bad_sampler_temp", lambda c: c["sampler"]["support"].__setitem__("temperature", 0.0), "invalid_field"),
                ("bad_toolchain", lambda c: c["toolchain"].__setitem__("job_schema_version", "bad.v0"), "unsupported_schema_version"),
                ("bad_template", lambda c: c["template"].__setitem__("tokenizer_sha256", "not-hex"), "invalid_digest"),
            ]
            for name, mutator, expected_code in cases:
                cfg = copy.deepcopy(base_cfg)
                mutator(cfg)
                p = Path(tmp) / f"{name}.json"
                p.write_text(json.dumps(cfg), encoding="utf-8")
                res = run_cli("validate-config", "--config", str(p))
                self.assertNotEqual(res.returncode, 0, f"case {name} must fail")
                self.assertEqual(json.loads(res.stderr)["error_code"], expected_code, f"case {name}")

    def test_zero_eligible_groups_stops_cleanly_without_peft_checkpoint(self) -> None:
        cfg = json.loads(QWEN38_CFG.read_text(encoding="utf-8"))
        with tempfile.TemporaryDirectory() as tmp:
            train_bundle = make_pinned_qwen38_train_bundle(cfg)
            dev_bundle = make_disjoint_dev_bundle(cfg, train_bundle)
            # Flatten all rewards so zero groups are usable and re-seal fixture_digest.
            for ep in train_bundle["episodes"]:
                ep["reward"]["score"] = 0.0
                ep["reward"]["passed"] = False
            train_bundle["fixture_digest"] = pilot.compute_bundle_fixture_digest(train_bundle)

            flat_train = Path(tmp) / "flat_train.json"
            flat_train.write_text(json.dumps(train_bundle), encoding="utf-8")
            dev_path = Path(tmp) / "dev.json"
            dev_path.write_text(json.dumps(dev_bundle), encoding="utf-8")

            out_dir = Path(tmp) / "out_flat"
            res = run_cli(
                "run",
                "--config",
                str(QWEN38_CFG),
                "--train-bundle",
                str(flat_train),
                "--dev-bundle",
                str(dev_path),
                "--output-dir",
                str(out_dir),
                "--backend",
                "dry-run",
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            prov = json.loads((out_dir / "provenance_manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(prov["status"]["kind"], "stopped_no_eligible_groups")
            self.assertFalse(prov["model"]["adapter_mutated"])
            self.assertIsNone(prov["model"]["selected_peft_receipt"])
            self.assertFalse((out_dir / "selected_peft").exists())
            self.assertGreater(len(prov["missing_acceptance_evidence"]), 0)
            self.assertIn("task", prov)
            self.assertIn("permission_digests", prov["rights"])
            self.assertTrue(prov["rights"]["redaction_verified"])

    def test_dry_run_pilot_writes_clean_peft_and_full_provenance(self) -> None:
        cfg = json.loads(QWEN38_CFG.read_text(encoding="utf-8"))
        with tempfile.TemporaryDirectory() as tmp:
            train_bundle = make_pinned_qwen38_train_bundle(cfg)
            dev_bundle = make_disjoint_dev_bundle(cfg, train_bundle)
            train_path = Path(tmp) / "train.json"
            dev_path = Path(tmp) / "dev.json"
            train_path.write_text(json.dumps(train_bundle), encoding="utf-8")
            dev_path.write_text(json.dumps(dev_bundle), encoding="utf-8")

            out_dir = Path(tmp) / "out_ok"
            res = run_cli(
                "run",
                "--config",
                str(QWEN38_CFG),
                "--train-bundle",
                str(train_path),
                "--dev-bundle",
                str(dev_path),
                "--output-dir",
                str(out_dir),
                "--backend",
                "dry-run",
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            peft_files = sorted(p.name for p in (out_dir / "selected_peft").iterdir())
            self.assertEqual(peft_files, ["adapter_config.json", "adapter_model.safetensors"])
            prov = json.loads((out_dir / "provenance_manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(prov["status"]["kind"], "completed_with_checkpoint")
            self.assertTrue(prov["model"]["frozen_base_unchanged"])
            self.assertTrue(prov["data"]["sealed_final_excluded"])
            self.assertEqual(prov["training"]["seed"], cfg["seed"])
            self.assertEqual(len(prov["training"]["step_ledger"]), 1)
            self.assertEqual(len(prov["training"]["dev_evaluations"]), 1)
            self.assertIn("task_ids", prov["task"])
            self.assertGreater(len(prov["task"]["task_ids"]), 0)
            self.assertIn("permission_digests", prov["rights"])
            self.assertIn("destinations", prov["rights"])
            self.assertIn("external_use_approved", prov["rights"])
            self.assertTrue(prov["rights"]["redaction_verified"])

    def test_refuses_split_contamination_and_tampered_fixture_digests(self) -> None:
        cfg = json.loads(QWEN38_CFG.read_text(encoding="utf-8"))
        with tempfile.TemporaryDirectory() as tmp:
            train_bundle = make_pinned_qwen38_train_bundle(cfg)
            train_path = Path(tmp) / "train.json"
            train_path.write_text(json.dumps(train_bundle), encoding="utf-8")

            # 1. Split contamination: dev bundle shares case_identity/lineage_id with train bundle.
            contam_dev = copy.deepcopy(train_bundle)
            contam_dev["split"] = "development"
            contam_dev["dataset_manifest_digest"] = cfg["dev_dataset_manifest_digest"]
            contam_dev["fixture_digest"] = pilot.compute_bundle_fixture_digest(contam_dev)
            contam_path = Path(tmp) / "contam_dev.json"
            contam_path.write_text(json.dumps(contam_dev), encoding="utf-8")

            res = run_cli(
                "run",
                "--config",
                str(QWEN38_CFG),
                "--train-bundle",
                str(train_path),
                "--dev-bundle",
                str(contam_path),
                "--output-dir",
                str(Path(tmp) / "out_contam"),
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertEqual(json.loads(res.stderr)["error_code"], "split_contamination")

            # 2. Tampered dev_bundle fixture_digest fails closed with integrity_violation.
            bad_dev = make_disjoint_dev_bundle(cfg, train_bundle)
            bad_dev["episodes"][0]["reward"]["score"] = 0.77  # without recomputing fixture_digest!
            bad_dev_path = Path(tmp) / "bad_dev.json"
            bad_dev_path.write_text(json.dumps(bad_dev), encoding="utf-8")
            res = run_cli(
                "run",
                "--config",
                str(QWEN38_CFG),
                "--train-bundle",
                str(train_path),
                "--dev-bundle",
                str(bad_dev_path),
                "--output-dir",
                str(Path(tmp) / "out_bad_dev"),
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertEqual(json.loads(res.stderr)["error_code"], "integrity_violation")

            # 3. Tampered train_bundle fixture_digest classifies groups as invalid (`bundle_fixture_digest_mismatch`).
            bad_train = copy.deepcopy(train_bundle)
            bad_train["episodes"][0]["reward"]["score"] = 0.42
            bad_train_path = Path(tmp) / "bad_train.json"
            bad_train_path.write_text(json.dumps(bad_train), encoding="utf-8")
            res = run_cli("probe", "--config", str(QWEN38_CFG), "--bundle", str(bad_train_path))
            self.assertEqual(res.returncode, 0, res.stderr)
            probe = json.loads(res.stdout)
            self.assertEqual(probe["counts"]["usable"], 0)
            self.assertEqual(probe["counts"]["invalid"], 1)
            self.assertEqual(probe["rejection_breakdown"].get("bundle_fixture_digest_mismatch"), 1)

    def test_verify_resume_dir_rejects_traversal_symlinks_extra_manifest_keys_and_identity_drift(self) -> None:
        cfg = json.loads(QWEN38_CFG.read_text(encoding="utf-8"))
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            peft_dir = root / "peft"
            resume_dir = root / "resume"
            write_valid_peft_and_resume(peft_dir, resume_dir, cfg)

            # 1. Parent traversal (`..`) rejected.
            with self.assertRaises(pilot.PilotError) as ctx:
                pilot.verify_resume_dir(resume_dir / ".." / "resume", peft_dir, cfg)
            self.assertEqual(ctx.exception.code, "invalid_field")

            # 2. Nested/overlapping dirs rejected.
            with self.assertRaises(pilot.PilotError) as ctx:
                pilot.verify_resume_dir(peft_dir / "nested", peft_dir, cfg)
            self.assertEqual(ctx.exception.code, "overlapping_artifact_directories")

            # 3. Symlinked resume_dir, dangling symlink, and symlinked child file rejected.
            link_resume = root / "link_resume"
            os.symlink(resume_dir, link_resume)
            with self.assertRaises(pilot.PilotError) as ctx:
                pilot.verify_resume_dir(link_resume, peft_dir, cfg)
            self.assertEqual(ctx.exception.code, "symlink_not_allowed")

            dangling = root / "dangling_resume"
            os.symlink(root / "does_not_exist", dangling)
            with self.assertRaises(pilot.PilotError) as ctx:
                pilot.verify_resume_dir(dangling, peft_dir, cfg)
            self.assertEqual(ctx.exception.code, "symlink_not_allowed")

            child_link_dir = root / "child_link_resume"
            child_link_dir.mkdir()
            for fname in ("resume_state.json", "optimizer_state.safetensors", "policy_state.json"):
                (child_link_dir / fname).write_bytes((resume_dir / fname).read_bytes())
            os.symlink(resume_dir / "complete.json", child_link_dir / "complete.json")
            with self.assertRaises(pilot.PilotError) as ctx:
                pilot.verify_resume_dir(child_link_dir, peft_dir, cfg)
            self.assertEqual(ctx.exception.code, "symlink_not_allowed")

            # 4. Arbitrary/traversal key in complete.json `files` rejected.
            bad_mf_dir = root / "bad_manifest_keys"
            bad_mf_dir.mkdir()
            for fname in ("resume_state.json", "optimizer_state.safetensors", "policy_state.json", "complete.json"):
                (bad_mf_dir / fname).write_bytes((resume_dir / fname).read_bytes())
            mf = json.loads((bad_mf_dir / "complete.json").read_text(encoding="utf-8"))
            mf["files"]["../escape.json"] = mf["files"].pop("policy_state.json")
            (bad_mf_dir / "complete.json").write_text(json.dumps(mf), encoding="utf-8")
            with self.assertRaises(pilot.PilotError) as ctx:
                pilot.verify_resume_dir(bad_mf_dir, peft_dir, cfg)
            self.assertEqual(ctx.exception.code, "corrupt_resume_state")

            # 5. Resume identity conflict when config seed changes (job_identity_digest drift).
            other_cfg = copy.deepcopy(cfg)
            other_cfg["seed"] = cfg["seed"] + 1
            with self.assertRaises(pilot.PilotError) as ctx:
                pilot.verify_resume_dir(resume_dir, peft_dir, other_cfg)
            self.assertEqual(ctx.exception.code, "resume_identity_conflict")

    def test_native_cmd_forwards_resume_flags_and_validates_returned_resume_dir(self) -> None:
        cfg = json.loads(QWEN38_CFG.read_text(encoding="utf-8"))
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            train_bundle = make_pinned_qwen38_train_bundle(cfg)
            dev_bundle = make_disjoint_dev_bundle(cfg, train_bundle)
            train_path = root / "train.json"
            dev_path = root / "dev.json"
            train_path.write_text(json.dumps(train_bundle), encoding="utf-8")
            dev_path.write_text(json.dumps(dev_bundle), encoding="utf-8")

            in_peft = root / "in_peft"
            in_resume = root / "in_resume"
            write_valid_peft_and_resume(in_peft, in_resume, cfg, step=1, optimizer_step=1)

            args_record = root / "native_cmd_args.json"
            mock_cmd = root / "mock_native_cmd.py"
            mock_cmd.write_text(
                f"""#!/usr/bin/env python3
import argparse, json, sys
from pathlib import Path
sys.path.insert(0, {str(TOOL_DIR)!r})
import pilot
import test_pilot

p = argparse.ArgumentParser()
p.add_argument("--job-spec", required=True)
p.add_argument("--batch", required=True)
p.add_argument("--peft-output-dir", required=True)
p.add_argument("--resume-output-dir", required=True)
p.add_argument("--max-gpu-seconds", required=True)
p.add_argument("--max-spend-usd", required=True)
p.add_argument("--resume-dir")
p.add_argument("--resume-peft-dir")
args = p.parse_args()
Path({str(args_record)!r}).write_text(json.dumps(vars(args)), encoding="utf-8")
cfg = json.loads(Path({str(QWEN38_CFG)!r}).read_text(encoding="utf-8"))
test_pilot.write_valid_peft_and_resume(
    Path(args.peft_output_dir),
    Path(args.resume_output_dir),
    cfg,
    step=2,
    optimizer_step=2,
)
""",
                encoding="utf-8",
            )
            mock_cmd.chmod(mock_cmd.stat().st_mode | stat.S_IXUSR)

            out_dir = root / "out_native"
            res = run_cli(
                "run",
                "--config",
                str(QWEN38_CFG),
                "--train-bundle",
                str(train_path),
                "--dev-bundle",
                str(dev_path),
                "--output-dir",
                str(out_dir),
                "--resume-dir",
                str(in_resume),
                "--resume-peft-dir",
                str(in_peft),
                "--backend",
                "native-cmd",
                "--backend-cmd",
                str(mock_cmd),
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            recorded = json.loads(args_record.read_text(encoding="utf-8"))
            self.assertEqual(recorded["resume_dir"], str(in_resume))
            self.assertEqual(recorded["resume_peft_dir"], str(in_peft))
            prov = json.loads((out_dir / "provenance_manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(prov["training"]["steps_completed"], 2)
            self.assertIsNotNone(prov["training"]["final_resume_receipt"])
            self.assertEqual(prov["training"]["final_resume_receipt"]["step"], 2)


if __name__ == "__main__":
    unittest.main()
