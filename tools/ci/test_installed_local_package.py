from contextlib import contextmanager
import json
from pathlib import Path
import runpy
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch


claim_cuda_device = runpy.run_path(Path(__file__).with_name("installed-local-package.py"))["claim_cuda_device"]
CARDS = ["GPU-aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", "GPU-bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb"]


class ClaimRejected(ValueError):
    def __init__(self):
        self.diagnostic = {"abandoned_wait": "UUID lock held"}


class InstalledCudaAdmissionTests(unittest.TestCase):
    def setUp(self):
        self.evidence_dir = TemporaryDirectory()
        self.addCleanup(self.evidence_dir.cleanup)
        self.evidence = Path(self.evidence_dir.name)
        self.resources = SimpleNamespace(execution_claim=self.execution_claim, CudaClaimRejected=ClaimRejected)
        self.guard = SimpleNamespace(MAX_SAMPLING_SECONDS=5, BASELINE_INTERVAL_SECONDS=0.5, BASELINE_SAMPLES=5,
                                     has_headroom=lambda device, required: device["free_mib"] >= required)
        self.calls = []
        self.refused = set()
        self.held = set()
        self.release_fault = False
        self.override_sample = {}
        self.enterContext(patch.dict(claim_cuda_device.__wrapped__.__globals__, {
            "command": self.command,
        }))
        self.driver_rows = f"0, {CARDS[0]}\n1, {CARDS[1]}"

    def command(self, *args):
        self.assertEqual(args, ("nvidia-smi.exe", "--query-gpu=index,uuid", "--format=csv,noheader,nounits"))
        return self.driver_rows

    @contextmanager
    def execution_claim(self, backend, policy, output, environment, *, constraints, abandon_wait):
        index = constraints["required_cuda_physical_index"]
        uuid = constraints["required_cuda_device_uuid"]
        self.calls.append((index, policy))
        self.assertEqual(backend, "candle-cuda")
        self.assertEqual(uuid, CARDS[index])
        self.assertEqual(policy.cuda_device_uuid, uuid)
        self.assertGreater(policy.gpu_free_reserve_bytes, 0)
        self.assertTrue(abandon_wait("UUID lock held"))
        if index in self.refused:
            raise ClaimRejected()
        free = (policy.gpu_free_reserve_bytes + policy.child_gpu_cap_bytes) >> 20
        row = {"uuid": uuid, "index": index, "total_mib": 98_304, "used_mib": 530,
               "free_mib": free, "utilization_percent": 0, **self.override_sample}
        (output / "model-proof-admission-samples.json").write_text(json.dumps([
            {"sample_number": number, "devices": [row]} for number in range(1, 6)
        ]), encoding="utf-8")
        record = {"device_uuid": uuid, "physical_index": index, "lease_released": False}
        self.held.add(uuid)
        try:
            yield record
        finally:
            self.held.remove(uuid)
            record["lease_released"] = True
            record["release_metadata_verification"] = {"status": "verified"}
            if self.release_fault:
                raise RuntimeError("release failed")

    def test_busy_preferred_card_falls_back_and_exact_one_mib_floor_is_preserved(self):
        self.refused.add(1)
        with claim_cuda_device(self.resources, self.guard, self.evidence, 1) as device:
            self.assertEqual(self.held, {CARDS[0]})
            self.assertEqual(device["free_mib"], 1)
            self.assertEqual([index for index, _ in self.calls], [1, 0])
            for _, policy in self.calls:
                self.assertEqual(policy.gpu_free_reserve_bytes + policy.claim_gpu_estimate[1], 1 << 20)
        self.assertFalse(self.held)
        complete = self.evidence / "gpu-0/selected-cuda-lease-release.json"
        self.assertEqual(json.loads(complete.read_text()), {
            "deviceUuid": CARDS[0], "physicalIndex": 0, "leaseReleased": True, "releaseMetadataStatus": "verified",
        })

    def test_no_device_if_driver_identity_is_ambiguous(self):
        self.driver_rows = f"0, {CARDS[0]}\n1, {CARDS[0]}"
        with self.assertRaisesRegex(ValueError, "distinct physical NVIDIA GPUs"):
            with claim_cuda_device(self.resources, self.guard, self.evidence, 36_864):
                self.fail("an ambiguous GPU reached the installer")
        self.assertEqual(self.calls, [])

    def test_lease_evidence_cannot_lower_the_requested_floor(self):
        self.override_sample["free_mib"] = 36_863
        self.release_fault = True
        with self.assertRaisesRegex(ValueError, "selected-card evidence disagree") as captured:
            with claim_cuda_device(self.resources, self.guard, self.evidence, 36_864):
                self.fail("a short device reached the installer")
        self.assertIn("release failed", " ".join(captured.exception.__notes__))
        self.assertFalse(self.held)

    def test_installer_failure_preserves_primary_error_and_never_restarts_elsewhere(self):
        self.release_fault = True
        with self.assertRaisesRegex(RuntimeError, "installer failed") as captured:
            with claim_cuda_device(self.resources, self.guard, self.evidence, 81_920):
                raise RuntimeError("installer failed")
        self.assertIn("release failed", " ".join(captured.exception.__notes__))
        self.assertEqual([index for index, _ in self.calls], [1])
        self.assertFalse(self.held)


if __name__ == "__main__":
    unittest.main()
