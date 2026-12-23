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
    consumed_gpu_seconds: int = 0,
    consumed_spend_usd: float = 0.0,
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
        stem = pilot._canonical_target_tensor_stem(mod)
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
        "consumed_gpu_seconds": consumed_gpu_seconds,
        "consumed_spend_usd": float(consumed_spend_usd),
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
    def test_glimmer_reference_job_and_exact_projection_map(self) -> None:
        cfg = json.loads((TOOL_DIR / "configs" / "glimmer-reference.json").read_text())
        group = json.loads((TOOL_DIR / "glimmer-reference-rollout.json").read_text())
        pilot.validate_config(cfg)
        self.assertEqual(
            pilot.compute_job_identity_digest(cfg),
            "sha256:a958c8085805622283bd2f2a220e2122188aa2259f14051db79ccbdcf47652c9",
        )
        probe, batch = pilot.probe_and_build_batch(cfg, [group])
        self.assertEqual(probe["counts"]["usable"], 1)
        self.assertEqual(batch["total_trainable_tokens"], 30)
        self.assertEqual(batch["groups"][0]["advantages"], [1.0, -1.0])
        for section, key, bad in (
            ("base", "proof_base", True),
            ("base", "revision", "stale"),
            ("template", "renderer_revision", "stale@2026-09-02"),
            ("toolchain", "peft_format_version", "peft-0.21"),
            ("lora", "target_modules", ["q_proj"]),
            ("lora", "target_modules", ["model.language_model.layers.52.mlp.gate_proj"]),
        ):
            changed = copy.deepcopy(cfg)
            changed[section][key] = bad
            with self.subTest(field=key, value=bad), self.assertRaises(pilot.PilotError):
                pilot.validate_config(changed)
        group["episodes"][0]["turns"][0]["prompt_token_ids"][0] = 200092
        group["fixture_digest"] = pilot.compute_bundle_fixture_digest(group)
        self.assertEqual(pilot.probe_and_build_batch(cfg, [group])[0]["counts"]["invalid"], 1)


    def test_glimmer_policy_is_pinned_across_groups(self) -> None:
        cfg = json.loads((TOOL_DIR / "configs" / "glimmer-reference.json").read_text())
        group = json.loads((TOOL_DIR / "glimmer-reference-rollout.json").read_text())
        for changes in ({"adapter_digest": "oops"}, {"adapter_digest": "sha256:" + "f" * 64},
                        {"unexpected": True}, {"base_model_repo": cfg["base"]["repo_id"].lower()}):
            changed = copy.deepcopy(group)
            for episode in changed["episodes"]:
                for field in ("episode_id", "attempt_id", "group_id"):
                    episode[field] += "-other"
                episode["turns"][0]["attempt_id"] += "-other"
                episode["policy"].update(changes)
            changed["fixture_digest"] = pilot.compute_bundle_fixture_digest(changed)
            with self.subTest(changes=changes):
                probe, batch = pilot.probe_and_build_batch(cfg, [changed, group])
                self.assertEqual(probe["counts"]["invalid"], 1)
                self.assertEqual(probe["counts"]["usable"], 1)
                self.assertEqual(batch["groups"][0]["group_id"], group["episodes"][0]["group_id"])

    def test_glimmer_limits_and_selected_pattern_matches(self) -> None:
        cfg = json.loads((TOOL_DIR / "configs" / "glimmer-reference.json").read_text())
        cfg["max_seq_len"] = 1_048_577
        with self.assertRaises(pilot.PilotError):
            pilot.validate_config(cfg)
        cfg["max_seq_len"] = 1_048_576
        pilot.validate_config(cfg)
        for field in ("rank_pattern", "alpha_pattern"):
            changed = copy.deepcopy(cfg)
            for pattern in ("noop", "[", r"^model\.language_model\.layers\.1\.self_attn\.q_proj"):
                changed["lora"][field] = {pattern: 1}
                with self.subTest(field=field, pattern=pattern), self.assertRaises(pilot.PilotError):
                    pilot.validate_config(changed)
            changed["lora"]["target_modules"].append("self_attn.q_proj")
            pilot.validate_config(changed)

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
            # Input dev_bundle historical mean score is 0.5 (scores 0.0 and 1.0); the mock
            # native dev-eval returns a regressing candidate score 0.17 to prove pilot.py
            # records the checkpoint's measured score rather than input fixture rewards.
            historical_dev_mean = sum(float(ep["reward"]["score"]) for ep in dev_bundle["episodes"]) / len(
                dev_bundle["episodes"]
            )
            self.assertAlmostEqual(historical_dev_mean, 0.5)

            train_path = root / "train.json"
            dev_path = root / "dev.json"
            train_path.write_text(json.dumps(train_bundle), encoding="utf-8")
            dev_path.write_text(json.dumps(dev_bundle), encoding="utf-8")

            in_peft = root / "in_peft"
            in_resume = root / "in_resume"
            write_valid_peft_and_resume(
                in_peft,
                in_resume,
                cfg,
                step=1,
                optimizer_step=1,
                consumed_gpu_seconds=60,
                consumed_spend_usd=0.10,
            )

            calls_record = root / "native_cmd_calls.jsonl"
            mock_cmd = self._write_mock_native_cmd(
                root / "mock_native_cmd.py",
                calls_record=calls_record,
                step_gpu_seconds=145,
                step_spend_usd=0.325,
                dev_mean_score=0.17,
                dev_pass_rate=0.0,
            )

            out_dir = root / "out_native"
            # Pre-seed stale step and dev-eval response files to verify pilot.py clears both before spawn.
            (out_dir / "resume").mkdir(parents=True, exist_ok=True)
            (out_dir / "resume" / "step-2-response.json").write_text("STALE_STEP", encoding="utf-8")
            (out_dir / "candidates" / "step-0002").mkdir(parents=True, exist_ok=True)
            (out_dir / "candidates" / "step-0002" / "step-2-dev-eval-response.json").write_text(
                "STALE_DEV_EVAL", encoding="utf-8"
            )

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
            calls = [json.loads(line) for line in calls_record.read_text(encoding="utf-8").splitlines() if line]
            self.assertEqual([c["mode"] for c in calls], ["step", "dev-eval"])
            self.assertEqual(calls[0]["resume_state_dir"], str(in_resume))
            self.assertEqual(calls[0]["resume_peft_dir"], str(in_peft))
            self.assertEqual(calls[0]["step"], 2)
            self.assertEqual(calls[0]["optimizer_step"], 2)
            self.assertEqual(calls[0]["consumed_gpu_seconds_so_far"], 60)
            self.assertAlmostEqual(calls[0]["consumed_spend_usd_so_far"], 0.10)
            self.assertEqual(calls[0]["max_gpu_seconds"], cfg["caps"]["max_gpu_seconds"] - 60)
            self.assertAlmostEqual(calls[0]["max_spend_usd"], cfg["caps"]["max_spend_usd"] - 0.10, places=5)
            self.assertEqual(calls[1]["step"], 2)

            prov = json.loads((out_dir / "provenance_manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(prov["status"]["kind"], "completed_with_checkpoint")
            self.assertEqual(prov["training"]["steps_completed"], 2)
            self.assertEqual(prov["training"]["consumed_gpu_seconds"], 205)
            self.assertAlmostEqual(prov["training"]["consumed_spend_usd"], 0.425)
            self.assertEqual(len(prov["training"]["step_ledger"]), 1)
            step_rec = prov["training"]["step_ledger"][0]
            self.assertEqual(step_rec["step"], 2)
            self.assertEqual(step_rec["step_gpu_seconds"], 145)
            self.assertAlmostEqual(step_rec["step_spend_usd"], 0.325)
            self.assertAlmostEqual(step_rec["total_loss"], 0.235)
            self.assertAlmostEqual(step_rec["grad_norm"], 0.48)
            self.assertGreater(step_rec["trainable_tokens"], 0)
            self.assertIsNotNone(prov["training"]["final_resume_receipt"])
            self.assertEqual(prov["training"]["final_resume_receipt"]["step"], 2)

            # Measured dev evaluation MUST reflect the native dev-eval result (0.17), NOT historical 0.5!
            self.assertEqual(len(prov["training"]["dev_evaluations"]), 1)
            dev_eval = prov["training"]["dev_evaluations"][0]
            self.assertAlmostEqual(dev_eval["mean_dev_score"], 0.17)
            self.assertAlmostEqual(dev_eval["pass_rate"], 0.0)
            self.assertEqual(dev_eval["adapter_digest"], prov["model"]["selected_peft_receipt"]["adapter_digest"])
            self.assertEqual(prov["training"]["selected_candidate_step"], 2)

    def _write_mock_native_cmd(
        self,
        path: Path,
        *,
        calls_record: Path,
        step_gpu_seconds: int = 120,
        step_spend_usd: float = 0.25,
        dev_mean_score: float = 0.83,
        dev_pass_rate: float = 1.0,
        tamper_dev_adapter_digest: str | None = None,
        tamper_dev_split: str | None = None,
        mutate_frozen_base: bool = False,
    ) -> Path:
        path.write_text(
            f"""#!/usr/bin/env python3
import argparse, hashlib, json, sys
from pathlib import Path
sys.path.insert(0, {str(TOOL_DIR)!r})
import pilot
import test_pilot

CALLS = Path({str(calls_record)!r})
CFG_PATH = Path({str(QWEN38_CFG)!r})
FROZEN_BEFORE = "sha256:" + hashlib.sha256(b"mock-frozen-base-v1").hexdigest()
FROZEN_AFTER = (
    "sha256:" + hashlib.sha256(b"mock-frozen-base-TAMPERED").hexdigest()
    if {mutate_frozen_base!r}
    else FROZEN_BEFORE
)

def log_call(obj):
    with CALLS.open("a", encoding="utf-8") as f:
        f.write(json.dumps(obj) + "\\n")

def handle_dev_eval(argv):
    p = argparse.ArgumentParser()
    p.add_argument("--job-spec", required=True)
    p.add_argument("--peft-dir", required=True)
    p.add_argument("--dev-bundle", required=True)
    p.add_argument("--step", type=int, required=True)
    p.add_argument("--output-json", required=True)
    args = p.parse_args(argv)
    assert not Path(args.output_json).exists(), "stale dev-eval output file must be removed before spawn"
    log_call({{"mode": "dev-eval", "step": args.step, "peft_dir": args.peft_dir}})

    peft_dir = Path(args.peft_dir)
    cfg_sha = pilot.sha256_hex((peft_dir / "adapter_config.json").read_bytes())
    w_sha = pilot.sha256_hex((peft_dir / "adapter_model.safetensors").read_bytes())
    adapter_digest = {tamper_dev_adapter_digest!r} or (
        "sha256:" + pilot.sha256_hex(f"config_sha256={{cfg_sha}}\\nweights_sha256={{w_sha}}\\n".encode("utf-8"))
    )
    dev_bundle = json.loads(Path(args.dev_bundle).read_text(encoding="utf-8"))
    split_val = {tamper_dev_split!r} or "development"
    payload = {{
        "step": args.step,
        "split": split_val,
        "dev_dataset_manifest_digest": dev_bundle["dataset_manifest_digest"],
        "dev_bundle_fixture_digest": dev_bundle["fixture_digest"],
        "adapter_digest": adapter_digest,
        "mean_dev_score": {dev_mean_score!r},
        "pass_rate": {dev_pass_rate!r},
        "evaluated_episodes": len(dev_bundle["episodes"]),
    }}
    eval_digest = "sha256:" + pilot.sha256_hex(pilot.jcs_canonicalize(payload).encode("utf-8"))
    Path(args.output_json).write_text(json.dumps(dict(payload, evaluation_digest=eval_digest)), encoding="utf-8")

def handle_step(argv):
    p = argparse.ArgumentParser()
    p.add_argument("--job-spec", required=True)
    p.add_argument("--group-input", required=True)
    p.add_argument("--peft-output-dir", required=True)
    p.add_argument("--resume-output-dir", required=True)
    p.add_argument("--response-out", required=True)
    p.add_argument("--step", type=int, required=True)
    p.add_argument("--optimizer-step", type=int, required=True)
    p.add_argument("--behavior-policy-version", required=True)
    p.add_argument("--post-step-policy-version", required=True)
    p.add_argument("--rng-draw-counter", type=int, required=True)
    p.add_argument("--accepted-groups-so-far", type=int, required=True)
    p.add_argument("--rejected-groups-so-far", type=int, required=True)
    p.add_argument("--flat-reward-groups-so-far", type=int, required=True)
    p.add_argument("--consumed-gpu-seconds-so-far", type=int, required=True)
    p.add_argument("--consumed-spend-usd-so-far", type=float, required=True)
    p.add_argument("--max-gpu-seconds", type=int, required=True)
    p.add_argument("--max-spend-usd", type=float, required=True)
    p.add_argument("--resume-peft-dir")
    p.add_argument("--resume-state-dir")
    args = p.parse_args(argv)
    assert not Path(args.response_out).exists(), "stale step response file must be removed before spawn"
    log_call(dict(mode="step", **vars(args)))

    cfg = json.loads(CFG_PATH.read_text(encoding="utf-8"))
    group = json.loads(Path(args.group_input).read_text(encoding="utf-8"))
    peft_receipt, resume_receipt = test_pilot.write_valid_peft_and_resume(
        Path(args.peft_output_dir),
        Path(args.resume_output_dir),
        cfg,
        step=args.step,
        optimizer_step=args.optimizer_step,
        policy_version=args.post_step_policy_version,
        consumed_gpu_seconds=args.consumed_gpu_seconds_so_far + {step_gpu_seconds!r},
        consumed_spend_usd=args.consumed_spend_usd_so_far + {step_spend_usd!r},
    )
    mutated = []
    for mod in cfg["lora"]["target_modules"]:
        stem = f"base_model.model.model.language_model.layers.0.{{mod}}"
        mutated.extend([f"{{stem}}.lora_A.weight", f"{{stem}}.lora_B.weight"])
    trainable_tokens = sum(t["trainable_token_count"] for ep in group["episodes"] for t in ep["turns"])
    resp = {{
        "policy_loss": 0.22,
        "kl_penalty": 0.015,
        "total_loss": 0.235,
        "grad_norm": 0.48,
        "trainable_tokens": trainable_tokens,
        "mutated_tensor_keys": mutated,
        "frozen_base_digest_before": FROZEN_BEFORE,
        "frozen_base_digest_after": FROZEN_AFTER,
        "step_gpu_seconds": {step_gpu_seconds!r},
        "step_spend_usd": {step_spend_usd!r},
        "peft_receipt": peft_receipt,
        "resume_receipt": {{
            "resume_dir": resume_receipt["resume_dir"],
            "checkpoint_digest": resume_receipt["checkpoint_digest"],
            "job_identity_digest": resume_receipt["job_identity_digest"],
            "adapter_digest": resume_receipt["adapter_digest"],
            "step": resume_receipt["step"],
            "optimizer_step": resume_receipt["optimizer_step"],
        }},
        "rng_draw_counter_after": args.rng_draw_counter + trainable_tokens,
    }}
    Path(args.response_out).write_text(json.dumps(resp), encoding="utf-8")

if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "dev-eval":
        handle_dev_eval(sys.argv[2:])
    else:
        handle_step(sys.argv[1:])
""",
            encoding="utf-8",
        )
        path.chmod(path.stat().st_mode | stat.S_IXUSR)
        return path

    def test_native_cmd_refuses_tampered_dev_eval_adapter_digest_sealed_final_and_frozen_base_drift(self) -> None:
        cfg = json.loads(QWEN38_CFG.read_text(encoding="utf-8"))
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            train_bundle = make_pinned_qwen38_train_bundle(cfg)
            dev_bundle = make_disjoint_dev_bundle(cfg, train_bundle)
            train_path = root / "train.json"
            dev_path = root / "dev.json"
            train_path.write_text(json.dumps(train_bundle), encoding="utf-8")
            dev_path.write_text(json.dumps(dev_bundle), encoding="utf-8")

            # 1. Tampered adapter_digest from dev-eval MUST fail closed with integrity_violation.
            bad_digest_cmd = self._write_mock_native_cmd(
                root / "mock_bad_digest.py",
                calls_record=root / "calls_bad_digest.jsonl",
                tamper_dev_adapter_digest="sha256:" + "0" * 64,
            )
            res_digest = run_cli(
                "run",
                "--config",
                str(QWEN38_CFG),
                "--train-bundle",
                str(train_path),
                "--dev-bundle",
                str(dev_path),
                "--output-dir",
                str(root / "out_bad_digest"),
                "--backend",
                "native-cmd",
                "--backend-cmd",
                str(bad_digest_cmd),
            )
            self.assertNotEqual(res_digest.returncode, 0)
            self.assertEqual(json.loads(res_digest.stderr)["error_code"], "integrity_violation")

            # 2. SealedFinal split reported by dev-eval MUST fail closed with sealed_final_split_forbidden.
            sealed_cmd = self._write_mock_native_cmd(
                root / "mock_sealed_eval.py",
                calls_record=root / "calls_sealed.jsonl",
                tamper_dev_split="sealed_final",
            )
            res_sealed = run_cli(
                "run",
                "--config",
                str(QWEN38_CFG),
                "--train-bundle",
                str(train_path),
                "--dev-bundle",
                str(dev_path),
                "--output-dir",
                str(root / "out_sealed_eval"),
                "--backend",
                "native-cmd",
                "--backend-cmd",
                str(sealed_cmd),
            )
            self.assertNotEqual(res_sealed.returncode, 0)
            self.assertEqual(json.loads(res_sealed.stderr)["error_code"], "sealed_final_split_forbidden")

            # 3. Frozen base mutation reported by step telemetry MUST fail closed with frozen_base_mutated.
            frozen_cmd = self._write_mock_native_cmd(
                root / "mock_frozen_mut.py",
                calls_record=root / "calls_frozen.jsonl",
                mutate_frozen_base=True,
            )
            res_frozen = run_cli(
                "run",
                "--config",
                str(QWEN38_CFG),
                "--train-bundle",
                str(train_path),
                "--dev-bundle",
                str(dev_path),
                "--output-dir",
                str(root / "out_frozen_mut"),
                "--backend",
                "native-cmd",
                "--backend-cmd",
                str(frozen_cmd),
            )
            self.assertNotEqual(res_frozen.returncode, 0)
            self.assertEqual(json.loads(res_frozen.stderr)["error_code"], "frozen_base_mutated")

            # 4. Post-step GPU cap breach reports stopped_cap_exhausted with exact measured GPU seconds.
            cap_cfg = copy.deepcopy(cfg)
            cap_cfg["caps"]["estimated_gpu_seconds_per_step"] = 100
            cap_cfg["caps"]["max_gpu_seconds"] = 150
            cap_cfg_path = root / "cap_cfg.json"
            cap_cfg_path.write_text(json.dumps(cap_cfg), encoding="utf-8")
            cap_cmd = self._write_mock_native_cmd(
                root / "mock_cap_breach.py",
                calls_record=root / "calls_cap.jsonl",
                step_gpu_seconds=200,
                step_spend_usd=0.25,
                dev_mean_score=0.61,
                dev_pass_rate=0.5,
            )
            # Re-point CFG_PATH in mock_cap_breach.py to cap_cfg_path so resume job_identity_digest matches!
            cap_cmd.write_text(
                cap_cmd.read_text(encoding="utf-8").replace(str(QWEN38_CFG), str(cap_cfg_path)),
                encoding="utf-8",
            )
            out_cap = root / "out_cap"
            res_cap = run_cli(
                "run",
                "--config",
                str(cap_cfg_path),
                "--train-bundle",
                str(train_path),
                "--dev-bundle",
                str(dev_path),
                "--output-dir",
                str(out_cap),
                "--backend",
                "native-cmd",
                "--backend-cmd",
                str(cap_cmd),
            )
            self.assertEqual(res_cap.returncode, 0, res_cap.stderr)
            prov_cap = json.loads((out_cap / "provenance_manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(prov_cap["status"]["kind"], "stopped_cap_exhausted")
            self.assertEqual(prov_cap["status"]["cap"], "max_gpu_seconds")
            self.assertEqual(prov_cap["training"]["consumed_gpu_seconds"], 200)
            self.assertAlmostEqual(prov_cap["training"]["consumed_spend_usd"], 0.25)

    def test_shared_dataset_manifest_allows_disjoint_partitions_and_refuses_overlap(self) -> None:
        cfg = json.loads(QWEN38_CFG.read_text(encoding="utf-8"))
        shared_manifest = cfg["train_dataset_manifest_digest"]
        cfg["dev_dataset_manifest_digest"] = shared_manifest
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cfg_path = root / "shared_cfg.json"
            cfg_path.write_text(json.dumps(cfg), encoding="utf-8")

            # 1. validate-config succeeds with shared train/dev dataset_manifest_digest.
            res_val = run_cli("validate-config", "--config", str(cfg_path))
            self.assertEqual(res_val.returncode, 0, res_val.stderr)

            # 2. Disjoint Training and Development bundles bound to the SAME manifest succeed.
            train_bundle = make_pinned_qwen38_train_bundle(cfg)
            dev_bundle = make_disjoint_dev_bundle(cfg, train_bundle)
            self.assertEqual(train_bundle["dataset_manifest_digest"], dev_bundle["dataset_manifest_digest"])
            train_path = root / "train.json"
            dev_path = root / "dev.json"
            train_path.write_text(json.dumps(train_bundle), encoding="utf-8")
            dev_path.write_text(json.dumps(dev_bundle), encoding="utf-8")

            out_ok = root / "out_shared_ok"
            res_ok = run_cli(
                "run",
                "--config",
                str(cfg_path),
                "--train-bundle",
                str(train_path),
                "--dev-bundle",
                str(dev_path),
                "--output-dir",
                str(out_ok),
            )
            self.assertEqual(res_ok.returncode, 0, res_ok.stderr)
            prov = json.loads((out_ok / "provenance_manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(prov["data"]["train_dataset_manifest_digest"], shared_manifest)
            self.assertEqual(prov["data"]["dev_dataset_manifest_digest"], shared_manifest)

            # 3. Overlapping lineage_id under the shared manifest STILL fails with split_contamination.
            overlap_dev = copy.deepcopy(dev_bundle)
            for ep in overlap_dev["episodes"]:
                ep["task"]["lineage_id"] = train_bundle["episodes"][0]["task"]["lineage_id"]
            overlap_dev["fixture_digest"] = pilot.compute_bundle_fixture_digest(overlap_dev)
            overlap_path = root / "overlap_dev.json"
            overlap_path.write_text(json.dumps(overlap_dev), encoding="utf-8")
            res_ov = run_cli(
                "run",
                "--config",
                str(cfg_path),
                "--train-bundle",
                str(train_path),
                "--dev-bundle",
                str(overlap_path),
                "--output-dir",
                str(root / "out_shared_overlap"),
            )
            self.assertNotEqual(res_ov.returncode, 0)
            self.assertEqual(json.loads(res_ov.stderr)["error_code"], "split_contamination")

    def test_resume_restores_cumulative_resource_usage_and_refuses_insufficient_or_missing_budget(self) -> None:
        cfg = json.loads(QWEN38_CFG.read_text(encoding="utf-8"))
        cfg["caps"]["max_gpu_seconds"] = 180
        cfg["caps"]["estimated_gpu_seconds_per_step"] = 120
        cfg["caps"]["max_steps"] = 4
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cfg_path = root / "resume_cap_cfg.json"
            cfg_path.write_text(json.dumps(cfg), encoding="utf-8")

            train_bundle = make_pinned_qwen38_train_bundle(cfg)
            dev_bundle = make_disjoint_dev_bundle(cfg, train_bundle)
            train_path = root / "train.json"
            dev_path = root / "dev.json"
            train_path.write_text(json.dumps(train_bundle), encoding="utf-8")
            dev_path.write_text(json.dumps(dev_bundle), encoding="utf-8")

            in_peft = root / "in_peft"
            in_resume = root / "in_resume"
            write_valid_peft_and_resume(
                in_peft,
                in_resume,
                cfg,
                step=1,
                optimizer_step=1,
                consumed_gpu_seconds=120,
                consumed_spend_usd=0.25,
            )

            # 1. Prior 120s + 120s estimate = 240s > 180s cap -> MUST fail closed BEFORE dispatch.
            calls_record = root / "calls_refused.jsonl"
            mock_cmd = self._write_mock_native_cmd(
                root / "mock_refused.py",
                calls_record=calls_record,
                step_gpu_seconds=120,
                step_spend_usd=0.25,
            )
            mock_cmd.write_text(
                mock_cmd.read_text(encoding="utf-8").replace(str(QWEN38_CFG), str(cfg_path)),
                encoding="utf-8",
            )
            res = run_cli(
                "run",
                "--config",
                str(cfg_path),
                "--train-bundle",
                str(train_path),
                "--dev-bundle",
                str(dev_path),
                "--output-dir",
                str(root / "out_refused"),
                "--resume-dir",
                str(in_resume),
                "--resume-peft-dir",
                str(in_peft),
                "--backend",
                "native-cmd",
                "--backend-cmd",
                str(mock_cmd),
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertEqual(json.loads(res.stderr)["error_code"], "pre_dispatch_cap_exceeded")
            self.assertFalse(calls_record.exists(), "backend must not be invoked when resumed cap is insufficient")

            # 2. Multi-group resumed run where prior 120s leaves budget for 1 more step (cap=300s, est=120s):
            # dispatches step 2 (cum=240s), then stops before group 2 with stopped_cap_exhausted.
            cfg_two = copy.deepcopy(cfg)
            cfg_two["caps"]["max_gpu_seconds"] = 300
            cfg_two_path = root / "resume_cap_300_cfg.json"
            cfg_two_path.write_text(json.dumps(cfg_two), encoding="utf-8")

            in_peft_two = root / "in_peft_two"
            in_resume_two = root / "in_resume_two"
            write_valid_peft_and_resume(
                in_peft_two,
                in_resume_two,
                cfg_two,
                step=1,
                optimizer_step=1,
                consumed_gpu_seconds=120,
                consumed_spend_usd=0.25,
            )

            # Build 2 distinct usable training groups.
            two_group_bundle = copy.deepcopy(train_bundle)
            second_eps = copy.deepcopy(train_bundle["episodes"])
            for idx, ep in enumerate(second_eps):
                ep["episode_id"] = f"ep-qwen38-g2-{idx}"
                ep["attempt_id"] = f"att-qwen38-g2-{idx}"
                ep["group_id"] = "grp-qwen38-parser-02"
                ep["task"]["task_id"] = "task-qwen38-parser-02"
                ep["task"]["case_identity"] = "case-qwen38-parser-02"
                ep["task"]["lineage_id"] = "lineage-qwen38-parser-02"
                for t_idx, t in enumerate(ep["turns"]):
                    t["attempt_id"] = f"att-qwen38-g2-{idx}-t{t_idx}"
            two_group_bundle["episodes"].extend(second_eps)
            two_group_bundle["fixture_digest"] = pilot.compute_bundle_fixture_digest(two_group_bundle)
            two_group_path = root / "train_two_groups.json"
            two_group_path.write_text(json.dumps(two_group_bundle), encoding="utf-8")

            calls_two = root / "calls_two.jsonl"
            mock_two = self._write_mock_native_cmd(
                root / "mock_two.py",
                calls_record=calls_two,
                step_gpu_seconds=120,
                step_spend_usd=0.25,
            )
            mock_two.write_text(
                mock_two.read_text(encoding="utf-8").replace(str(QWEN38_CFG), str(cfg_two_path)),
                encoding="utf-8",
            )
            out_two = root / "out_two"
            res_two = run_cli(
                "run",
                "--config",
                str(cfg_two_path),
                "--train-bundle",
                str(two_group_path),
                "--dev-bundle",
                str(dev_path),
                "--output-dir",
                str(out_two),
                "--resume-dir",
                str(in_resume_two),
                "--resume-peft-dir",
                str(in_peft_two),
                "--backend",
                "native-cmd",
                "--backend-cmd",
                str(mock_two),
            )
            self.assertEqual(res_two.returncode, 0, res_two.stderr)
            prov_two = json.loads((out_two / "provenance_manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(prov_two["status"]["kind"], "stopped_cap_exhausted")
            self.assertEqual(prov_two["status"]["cap"], "max_gpu_seconds")
            self.assertEqual(prov_two["training"]["steps_completed"], 2)
            self.assertEqual(prov_two["training"]["consumed_gpu_seconds"], 240)
            self.assertAlmostEqual(prov_two["training"]["consumed_spend_usd"], 0.50)

            # 3. Missing consumed_gpu_seconds in resume_state.json (re-signed) MUST fail closed.
            missing_dir = root / "resume_missing_accounting"
            missing_dir.mkdir()
            for fname in ("resume_state.json", "optimizer_state.safetensors", "policy_state.json", "complete.json"):
                (missing_dir / fname).write_bytes((in_resume / fname).read_bytes())
            rs = json.loads((missing_dir / "resume_state.json").read_text(encoding="utf-8"))
            del rs["consumed_gpu_seconds"]
            rs_bytes = pilot.canonical_json(rs).encode("utf-8")
            (missing_dir / "resume_state.json").write_bytes(rs_bytes)
            mf = json.loads((missing_dir / "complete.json").read_text(encoding="utf-8"))
            mf["files"]["resume_state.json"] = {
                "size_bytes": len(rs_bytes),
                "sha256": pilot.sha256_hex(rs_bytes),
            }
            h = hashlib.sha256()
            h.update(f"schema_version={mf['schema_version']}\n".encode("utf-8"))
            for fname in sorted(mf["files"]):
                h.update(f"{fname} {mf['files'][fname]['size_bytes']} {mf['files'][fname]['sha256']}\n".encode("utf-8"))
            mf["checkpoint_digest"] = "sha256:" + h.hexdigest()
            (missing_dir / "complete.json").write_bytes(pilot.canonical_json(mf).encode("utf-8"))
            with self.assertRaises(pilot.PilotError) as ctx:
                pilot.verify_resume_dir(missing_dir, in_peft, cfg)
            self.assertEqual(ctx.exception.code, "corrupt_resume_state")

    def test_validate_dev_bundle_rejects_duplicate_episode_and_attempt_ids(self) -> None:
        cfg = json.loads(QWEN38_CFG.read_text(encoding="utf-8"))
        train_bundle = make_pinned_qwen38_train_bundle(cfg)
        dev_bundle = make_disjoint_dev_bundle(cfg, train_bundle)
        pilot.validate_dev_bundle(cfg, dev_bundle)

        # 1. Duplicate episode_id with recomputed fixture_digest MUST fail closed.
        dup_ep_dev = copy.deepcopy(dev_bundle)
        dup_ep_dev["episodes"][1]["episode_id"] = dup_ep_dev["episodes"][0]["episode_id"]
        dup_ep_dev["fixture_digest"] = pilot.compute_bundle_fixture_digest(dup_ep_dev)
        with self.assertRaises(pilot.PilotError) as ctx:
            pilot.validate_dev_bundle(cfg, dup_ep_dev)
        self.assertEqual(ctx.exception.code, "invalid_field")

        # 2. Duplicate episode attempt_id (with unique episode_id) and recomputed fixture_digest MUST fail closed.
        dup_att_dev = copy.deepcopy(dev_bundle)
        dup_att_dev["episodes"][1]["attempt_id"] = dup_att_dev["episodes"][0]["attempt_id"]
        dup_att_dev["fixture_digest"] = pilot.compute_bundle_fixture_digest(dup_att_dev)
        with self.assertRaises(pilot.PilotError) as ctx:
            pilot.validate_dev_bundle(cfg, dup_att_dev)
        self.assertEqual(ctx.exception.code, "invalid_field")

        # 3. Duplicate turn attempt_id across dev episodes MUST fail closed via CLI `run` before dispatch.
        dup_turn_dev = copy.deepcopy(dev_bundle)
        dup_turn_dev["episodes"][1]["turns"][0]["attempt_id"] = dup_turn_dev["episodes"][0]["turns"][0]["attempt_id"]
        dup_turn_dev["fixture_digest"] = pilot.compute_bundle_fixture_digest(dup_turn_dev)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            train_path = root / "train.json"
            dev_path = root / "dup_dev.json"
            train_path.write_text(json.dumps(train_bundle), encoding="utf-8")
            dev_path.write_text(json.dumps(dup_turn_dev), encoding="utf-8")
            res = run_cli(
                "run",
                "--config",
                str(QWEN38_CFG),
                "--train-bundle",
                str(train_path),
                "--dev-bundle",
                str(dev_path),
                "--output-dir",
                str(root / "out_dup_dev"),
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertEqual(json.loads(res.stderr)["error_code"], "invalid_field")

    def test_layer_qualified_lora_targets_reject_other_layer_checkpoints(self) -> None:
        cfg = json.loads(QWEN38_CFG.read_text(encoding="utf-8"))
        cfg["lora"]["target_modules"] = ["model.language_model.layers.0.self_attn.q_proj"]
        pilot.validate_config(cfg)

        # Unqualified target still admits any layer; layer-qualified target admits ONLY layer 0.
        pilot.verify_single_adapter_tensor_key(
            "base_model.model.model.language_model.layers.1.self_attn.q_proj.lora_A.weight",
            ["self_attn.q_proj"],
        )
        pilot.verify_single_adapter_tensor_key(
            "base_model.model.model.language_model.layers.0.self_attn.q_proj.lora_A.weight",
            cfg["lora"]["target_modules"],
        )
        with self.assertRaises(pilot.PilotError) as ctx:
            pilot.verify_single_adapter_tensor_key(
                "base_model.model.model.language_model.layers.1.self_attn.q_proj.lora_A.weight",
                cfg["lora"]["target_modules"],
            )
        self.assertEqual(ctx.exception.code, "unexpected_tensor_mutation")

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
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
            acfg_bytes = pilot.canonical_json(acfg).encode("utf-8")

            # Layer-0-only checkpoint succeeds.
            layer0_dir = root / "layer0_peft"
            pilot.atomic_write_peft_dir(
                layer0_dir,
                acfg_bytes,
                pilot.encode_f32_safetensors(
                    {
                        "base_model.model.model.language_model.layers.0.self_attn.q_proj.lora_A.weight": [0.01] * 8,
                        "base_model.model.model.language_model.layers.0.self_attn.q_proj.lora_B.weight": [0.002] * 8,
                    }
                ),
            )
            pilot.verify_peft_dir(layer0_dir, cfg)

            # Layer-1-only checkpoint under layer-0-only config MUST be rejected.
            layer1_dir = root / "layer1_peft"
            pilot.atomic_write_peft_dir(
                layer1_dir,
                acfg_bytes,
                pilot.encode_f32_safetensors(
                    {
                        "base_model.model.model.language_model.layers.1.self_attn.q_proj.lora_A.weight": [0.01] * 8,
                        "base_model.model.model.language_model.layers.1.self_attn.q_proj.lora_B.weight": [0.002] * 8,
                    }
                ),
            )
            with self.assertRaises(pilot.PilotError) as ctx:
                pilot.verify_peft_dir(layer1_dir, cfg)
            self.assertEqual(ctx.exception.code, "unexpected_tensor_mutation")

    def test_redaction_boundary_rejects_credential_bearing_bundles_and_never_echoes_secrets(self) -> None:
        cfg = json.loads(QWEN38_CFG.read_text(encoding="utf-8"))
        train_bundle = make_pinned_qwen38_train_bundle(cfg)
        dev_bundle = make_disjoint_dev_bundle(cfg, train_bundle)

        # 1. Repro from review: `Authorization: Bearer sk-testsecret1234567890` in training
        #    episodes' `task.task_id` with recomputed `fixture_digest` MUST fail closed via `run`
        #    (`--backend dry-run`), write NO artifacts, and NEVER echo the secret in stdout/stderr.
        secret_token = "sk-testsecret1234567890"
        bearer_secret = f"Authorization: Bearer {secret_token}"
        tainted_train = copy.deepcopy(train_bundle)
        for ep in tainted_train["episodes"]:
            ep["task"]["task_id"] = bearer_secret
        tainted_train["fixture_digest"] = pilot.compute_bundle_fixture_digest(tainted_train)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            train_path = root / "tainted_train.json"
            dev_path = root / "clean_dev.json"
            out_dir = root / "out_tainted_train"
            probe_out = root / "probe_out.json"
            batch_out = root / "batch_out.json"
            train_path.write_text(json.dumps(tainted_train), encoding="utf-8")
            dev_path.write_text(json.dumps(dev_bundle), encoding="utf-8")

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
            self.assertNotEqual(res.returncode, 0)
            err = json.loads(res.stderr)
            self.assertEqual(err["error_code"], "redaction_violation")
            self.assertNotIn(secret_token, res.stdout)
            self.assertNotIn(secret_token, res.stderr)
            self.assertNotIn("Bearer", res.stdout)
            self.assertNotIn("Bearer", res.stderr)
            self.assertFalse((out_dir / "provenance_manifest.json").exists())
            self.assertFalse((out_dir / "selected_peft").exists())
            self.assertFalse((out_dir / "baseline_probe.json").exists())

            # `probe` and `dry-run-batch` MUST also fail closed with no output files written.
            for subcmd, out_file in (("probe", probe_out), ("dry-run-batch", batch_out)):
                sub_res = run_cli(
                    subcmd,
                    "--config",
                    str(QWEN38_CFG),
                    "--bundle",
                    str(train_path),
                    "--out",
                    str(out_file),
                )
                self.assertNotEqual(sub_res.returncode, 0)
                self.assertEqual(json.loads(sub_res.stderr)["error_code"], "redaction_violation")
                self.assertNotIn(secret_token, sub_res.stdout)
                self.assertNotIn(secret_token, sub_res.stderr)
                self.assertFalse(out_file.exists())

            # 2. Credential-bearing dev bundle (`ghp_...`) MUST fail closed before writing artifacts.
            gh_secret = "ghp" + "_1234567890abcdef1234567890abcdef"
            tainted_dev = copy.deepcopy(dev_bundle)
            for ep in tainted_dev["episodes"]:
                ep["task"]["task_id"] = f"task {gh_secret}"
            tainted_dev["fixture_digest"] = pilot.compute_bundle_fixture_digest(tainted_dev)
            clean_train_path = root / "clean_train.json"
            tainted_dev_path = root / "tainted_dev.json"
            out_dev_dir = root / "out_tainted_dev"
            clean_train_path.write_text(json.dumps(train_bundle), encoding="utf-8")
            tainted_dev_path.write_text(json.dumps(tainted_dev), encoding="utf-8")

            dev_res = run_cli(
                "run",
                "--config",
                str(QWEN38_CFG),
                "--train-bundle",
                str(clean_train_path),
                "--dev-bundle",
                str(tainted_dev_path),
                "--output-dir",
                str(out_dev_dir),
                "--backend",
                "dry-run",
            )
            self.assertNotEqual(dev_res.returncode, 0)
            self.assertEqual(json.loads(dev_res.stderr)["error_code"], "redaction_violation")
            self.assertNotIn(gh_secret, dev_res.stdout)
            self.assertNotIn(gh_secret, dev_res.stderr)
            self.assertFalse((out_dev_dir / "provenance_manifest.json").exists())
            self.assertFalse((out_dev_dir / "selected_peft").exists())

            # 3. Credential-bearing config (`AKIA...`) MUST fail closed in `validate-config`.
            aws_key = "AKIA" + "IOSFODNN7EXAMPLE1234"
            tainted_cfg = copy.deepcopy(cfg)
            tainted_cfg["pilot_id"] = f"pilot {aws_key}"
            tainted_cfg_path = root / "tainted_cfg.json"
            native_job_out = root / "native_job.json"
            tainted_cfg_path.write_text(json.dumps(tainted_cfg), encoding="utf-8")
            cfg_res = run_cli(
                "validate-config",
                "--config",
                str(tainted_cfg_path),
                "--emit-native-job",
                str(native_job_out),
            )
            self.assertNotEqual(cfg_res.returncode, 0)
            self.assertEqual(json.loads(cfg_res.stderr)["error_code"], "redaction_violation")
            self.assertNotIn(aws_key, cfg_res.stdout)
            self.assertNotIn(aws_key, cfg_res.stderr)
            self.assertFalse(native_job_out.exists())

        # 4. Shared redaction patterns & `_finalize_provenance` attestation gate.
        # Construct synthetic test tokens via concatenation so GitHub push protection does not flag test literals.
        secret_samples = [
            "Authorization: Bearer " + "sk-" + "testsecret1234567890",
            "sk-" + "proj1234567890abcdefghij",
            "ghp" + "_1234567890abcdef1234567890abcdef",
            "github_pat" + "_11ABCDEFG0123456789_abcdef0123456789",
            "AKIA" + "IOSFODNN7EXAMPLE1234",
            "xoxb" + "-123456789012-1234567890123-abcdefghijklmnop",
            "-----BEGIN " + "RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END " + "RSA PRIVATE KEY-----",
            "eyJhbGciOiJIUzI1NiJ9." + "eyJzdWIiOiIxMjM0NTY3ODkwIn0." + "dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
            "ya29." + "a0AfH6SMBx7qLz9kR2Vt4Wd8Jp0Ny",
            "api_key=" + "supersecretvalue123",
            "password=" + "hunter2",
            "https://alice:" + "topsecret@example.com/repo.git",
        ]
        for sample in secret_samples:
            with self.assertRaises(pilot.PilotError) as ctx:
                pilot.assert_redaction_clean({"note": sample}, "unit_sample")
            self.assertEqual(ctx.exception.code, "redaction_violation")
            self.assertNotIn(sample, ctx.exception.message)

        # Sensitive JSON key with non-empty secret value is rejected; secretRef & metadata keys pass.
        with self.assertRaises(pilot.PilotError) as ctx:
            pilot.assert_redaction_clean({"api_key": "raw-value"}, "unit_key")
        self.assertEqual(ctx.exception.code, "redaction_violation")
        pilot.assert_redaction_clean(
            {
                "credential": {"secretRef": "dwsecret-0123456789abcdef0123456789abcdef"},
                "tokenCount": 42,
                "trainable_tokens": 128,
                "revision": "1d4bf0f2ff6012fd82039f2fa52739d0dd7c60c0",
                "digest": "sha256:9d0bb4754efc3db912b3e5a82c1f72a121bc5b1dfa235738c258bc32ec6ce8d0",
            },
            "unit_clean",
        )

        # `_finalize_provenance` refuses to set `redaction_verified = True` on tainted provenance.
        tainted_prov: dict[str, Any] = {
            "pilot_id": "dw-476-test",
            "task": {"task_ids": [bearer_secret]},
            "rights": {"redaction_verified": False},
        }
        with self.assertRaises(pilot.PilotError) as ctx:
            pilot._finalize_provenance(tainted_prov)
        self.assertEqual(ctx.exception.code, "redaction_violation")
        self.assertFalse(tainted_prov["rights"]["redaction_verified"])

        # `PilotError` itself redacts any accidental secret passed in its message.
        err_obj = pilot.PilotError("integrity_violation", f"upstream failed: {bearer_secret}")
        self.assertNotIn(secret_token, err_obj.message)
        self.assertIn("[REDACTED]", err_obj.message)

    def test_rejects_duplicate_training_identities_across_groups_and_bundles(self) -> None:
        cfg = json.loads(QWEN38_CFG.read_text(encoding="utf-8"))
        base_bundle = make_pinned_qwen38_train_bundle(cfg)
        # Sanity: unmodified recorded fixture is accepted cleanly.
        probe_ok, batch_ok = pilot.probe_and_build_batch(cfg, [base_bundle])
        self.assertEqual(probe_ok["counts"]["usable"], 1)
        self.assertEqual(batch_ok["total_groups"], 1)

        # 1. Cross-group duplicate episode_id within a single bundle (exact Codex repro:
        # clone recorded episodes, change only `group_id`, recompute `fixture_digest`).
        cross_ep_bundle = copy.deepcopy(base_bundle)
        cloned_eps = copy.deepcopy(base_bundle["episodes"])
        for ep in cloned_eps:
            ep["group_id"] = ep["group_id"] + "-clone"
        cross_ep_bundle["episodes"].extend(cloned_eps)
        cross_ep_bundle["fixture_digest"] = pilot.compute_bundle_fixture_digest(cross_ep_bundle)
        with self.assertRaises(pilot.PilotError) as ctx:
            pilot.probe_and_build_batch(cfg, [cross_ep_bundle])
        self.assertEqual(ctx.exception.code, "integrity_violation")

        # 2. Cross-group duplicate episode attempt_id (unique episode_id, shared attempt_id).
        cross_att_bundle = copy.deepcopy(base_bundle)
        cloned_att = copy.deepcopy(base_bundle["episodes"])
        for idx, ep in enumerate(cloned_att):
            ep["group_id"] = ep["group_id"] + "-clone-att"
            ep["episode_id"] = f"{ep['episode_id']}-unique-{idx}"
        cross_att_bundle["episodes"].extend(cloned_att)
        cross_att_bundle["fixture_digest"] = pilot.compute_bundle_fixture_digest(cross_att_bundle)
        with self.assertRaises(pilot.PilotError) as ctx:
            pilot.probe_and_build_batch(cfg, [cross_att_bundle])
        self.assertEqual(ctx.exception.code, "integrity_violation")

        # 3. Cross-group duplicate turn attempt_id (unique episode_id & episode attempt_id).
        cross_turn_bundle = copy.deepcopy(base_bundle)
        cloned_turn = copy.deepcopy(base_bundle["episodes"])
        for idx, ep in enumerate(cloned_turn):
            ep["group_id"] = ep["group_id"] + "-clone-turn"
            ep["episode_id"] = f"{ep['episode_id']}-unique-turn-{idx}"
            ep["attempt_id"] = f"{ep['attempt_id']}-unique-turn-{idx}"
        cross_turn_bundle["episodes"].extend(cloned_turn)
        cross_turn_bundle["fixture_digest"] = pilot.compute_bundle_fixture_digest(cross_turn_bundle)
        with self.assertRaises(pilot.PilotError) as ctx:
            pilot.probe_and_build_batch(cfg, [cross_turn_bundle])
        self.assertEqual(ctx.exception.code, "integrity_violation")

        # 4. Cross-bundle duplicate episode_id across two separately supplied training bundles.
        second_bundle = copy.deepcopy(base_bundle)
        for ep in second_bundle["episodes"]:
            ep["group_id"] = ep["group_id"] + "-bundle2"
        second_bundle["fixture_digest"] = pilot.compute_bundle_fixture_digest(second_bundle)
        with self.assertRaises(pilot.PilotError) as ctx:
            pilot.probe_and_build_batch(cfg, [base_bundle, second_bundle])
        self.assertEqual(ctx.exception.code, "integrity_violation")


if __name__ == "__main__":
    unittest.main()
