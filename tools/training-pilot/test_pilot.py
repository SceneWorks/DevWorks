#!/usr/bin/env python3
"""Unit tests for the DW-476 bounded training pilot CLI (`tools/training-pilot/pilot.py`)."""

from __future__ import annotations

import copy
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

TOOL_DIR = Path(__file__).resolve().parent
REPO_ROOT = TOOL_DIR.parent.parent
PILOT_PY = TOOL_DIR / "pilot.py"
QWEN4_CFG = TOOL_DIR / "configs" / "qwen4-35b-a3b-pilot.json"
QWEN38_CFG = TOOL_DIR / "configs" / "qwen38-27b-dry-run.json"
DW475_FIXTURE = (
    REPO_ROOT / "crates" / "devworks-engine" / "tests" / "fixtures" / "dw475_rollout_interchange_v1.json"
)


def run_cli(*args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(PILOT_PY), *args],
        capture_output=True,
        text=True,
        check=False,
    )


class TrainingPilotCliTests(unittest.TestCase):
    def test_validate_pinned_qwen4_and_qwen38_configs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            native_out = Path(tmp) / "qwen4_job.json"
            res4 = run_cli("validate-config", "--config", str(QWEN4_CFG), "--emit-native-job", str(native_out))
            self.assertEqual(res4.returncode, 0, res4.stderr)
            job = json.loads(native_out.read_text(encoding="utf-8"))
            self.assertEqual(job["schema_version"], "sceneworks.llm_lora_job.v1")
            self.assertEqual(job["base"]["repo_id"], "Qwen/Qwen4-35B-A3B")
            self.assertEqual(job["lora"]["target_parameters"], [])

            res38 = run_cli("validate-config", "--config", str(QWEN38_CFG))
            self.assertEqual(res38.returncode, 0, res38.stderr)
            parsed = json.loads(res38.stdout)
            self.assertEqual(parsed["base"]["repo_id"], "Qwen/Qwen3.8-27B")

    def test_qwen38_dry_run_batch_from_recorded_dw475_fixture_is_deterministic(self) -> None:
        res_a = run_cli("dry-run-batch", "--config", str(QWEN38_CFG), "--bundle", str(DW475_FIXTURE))
        res_b = run_cli("dry-run-batch", "--config", str(QWEN38_CFG), "--bundle", str(DW475_FIXTURE))
        self.assertEqual(res_a.returncode, 0, res_a.stderr)
        self.assertEqual(res_b.returncode, 0, res_b.stderr)
        out_a = json.loads(res_a.stdout)
        out_b = json.loads(res_b.stdout)
        self.assertEqual(out_a["batch"]["batch_digest"], out_b["batch"]["batch_digest"])
        self.assertEqual(out_a["probe"]["counts"]["usable"], 1)
        self.assertEqual(out_a["batch"]["total_groups"], 1)
        self.assertEqual(out_a["batch"]["groups"][0]["group_id"], "grp-qwen38-parser-01")

    def test_refuses_sealed_final_and_frozen_targets_and_cap_exceeded(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base_cfg = json.loads(QWEN4_CFG.read_text(encoding="utf-8"))

            sealed_cfg = copy.deepcopy(base_cfg)
            sealed_cfg["dev_split"] = "sealed_final"
            sealed_path = Path(tmp) / "sealed.json"
            sealed_path.write_text(json.dumps(sealed_cfg), encoding="utf-8")
            res = run_cli("validate-config", "--config", str(sealed_path))
            self.assertNotEqual(res.returncode, 0)
            self.assertEqual(json.loads(res.stderr)["error_code"], "sealed_final_split_forbidden")

            frozen_cfg = copy.deepcopy(base_cfg)
            frozen_cfg["lora"]["target_modules"].append("mlp.gate")
            frozen_path = Path(tmp) / "frozen.json"
            frozen_path.write_text(json.dumps(frozen_cfg), encoding="utf-8")
            res = run_cli("validate-config", "--config", str(frozen_path))
            self.assertNotEqual(res.returncode, 0)
            self.assertEqual(json.loads(res.stderr)["error_code"], "unsupported_or_frozen_target")

            cap_cfg = copy.deepcopy(base_cfg)
            cap_cfg["caps"]["max_spend_usd"] = 0.01
            cap_path = Path(tmp) / "cap.json"
            cap_path.write_text(json.dumps(cap_cfg), encoding="utf-8")
            res = run_cli("validate-config", "--config", str(cap_path))
            self.assertNotEqual(res.returncode, 0)
            self.assertEqual(json.loads(res.stderr)["error_code"], "pre_dispatch_cap_exceeded")

    def test_zero_eligible_groups_stops_cleanly_without_peft_checkpoint(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fixture = json.loads(DW475_FIXTURE.read_text(encoding="utf-8"))
            # Flatten all rewards so zero groups are usable.
            for ep in fixture["episodes"]:
                ep["reward"]["score"] = 0.0
                ep["reward"]["passed"] = False
            flat_train = Path(tmp) / "flat_train.json"
            flat_train.write_text(json.dumps(fixture), encoding="utf-8")

            dev_fixture = copy.deepcopy(fixture)
            dev_fixture["split"] = "development"
            dev_path = Path(tmp) / "dev.json"
            dev_path.write_text(json.dumps(dev_fixture), encoding="utf-8")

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

    def test_dry_run_pilot_writes_clean_peft_and_provenance(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fixture = json.loads(DW475_FIXTURE.read_text(encoding="utf-8"))
            dev_fixture = copy.deepcopy(fixture)
            dev_fixture["split"] = "development"
            dev_path = Path(tmp) / "dev.json"
            dev_path.write_text(json.dumps(dev_fixture), encoding="utf-8")

            out_dir = Path(tmp) / "out_ok"
            res = run_cli(
                "run",
                "--config",
                str(QWEN38_CFG),
                "--train-bundle",
                str(DW475_FIXTURE),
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


if __name__ == "__main__":
    unittest.main()
