"""Offline process protocol tests for an explicitly selected private bridge binary."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path


@unittest.skipUnless(__name__ == "__main__", "invoke with the private example path")
class NanoBridge(unittest.TestCase):
    def setUp(self) -> None:
        self.binary = executable
        self.campaign = tempfile.TemporaryDirectory()
        self.addCleanup(self.campaign.cleanup)
        self.private = Path(self.campaign.name)

    def invoke(self, *args: str | Path, grant: bytes = b"") -> subprocess.CompletedProcess[bytes]:
        return subprocess.run(
            [self.binary, *args],
            input=grant,
            capture_output=True,
            cwd=self.private,
            check=False,
            timeout=30,
        )

    def test_deterministic_portable_rows_emit_no_training_authority(self) -> None:
        first, second = self.private / "a", self.private / "b"
        for out in (first, second):
            proc = self.invoke("fixture", out)
            self.assertEqual(proc.returncode, 0)
            self.assertEqual(proc.stdout, b"")
            self.assertEqual(set(p.name for p in out.iterdir()), {"job.json", "rollout.json"})
            if os.name != "nt":
                self.assertEqual(out.stat().st_mode & 0o077, 0)
        for name in ("job.json", "rollout.json"):
            self.assertEqual((first / name).read_bytes(), (second / name).read_bytes())
        job = json.loads((first / "job.json").read_bytes())
        group = json.loads((first / "rollout.json").read_bytes())
        self.assertEqual(group["dataset_manifest_digest"], job["dataset_digest"])
        self.assertEqual(job["base"]["family"], "nemochonk_nano")
        self.assertEqual(len(group["episodes"]), job["grpo"]["group_size"])
        self.assertEqual(group["permissions"]["destination"], "local_native_training")
        self.assertEqual(len({row["reward"]["score"] for row in group["episodes"]}), 2)
        self.assertNotEqual(self.invoke("fixture", first).returncode, 0)

    def test_native_metadata_receipts_match_both_portable_exports(self) -> None:
        if args.native_example is None:
            self.skipTest("requires the paired SW-7720 private metadata consumer")
        from nano_candidate import clean_revision

        revision = clean_revision(args.fixtures)
        producer = self.invoke("candidate-revision")
        self.assertEqual(producer.returncode, 0, producer.stderr)
        self.assertEqual(json.loads(producer.stdout), revision)
        fingerprint = hashlib.sha256(args.native_example.read_bytes()).hexdigest()
        peft = self.private / "peft"
        exported = subprocess.run(
            [args.native_example, "reference", peft],
            capture_output=True, check=True, timeout=30,
        )
        digest = json.loads(exported.stdout)["adapter_digest"]
        baseline = None
        for mode in ("base", "reference"):
            out = self.private / mode
            adapter = [peft] if mode == "reference" else []
            child = self.invoke("reference", out, *adapter)
            self.assertEqual(child.returncode, 0, child.stderr)
            self.assertEqual(child.stdout, b"")
            job = out / "job.json"
            rows = out / "rollout.json"
            expected = (out / "receipt.json").read_bytes()
            policy = json.loads(expected)["policy"]
            self.assertEqual(policy.get("adapter_digest"), digest if adapter else None)
            if baseline is None:
                baseline = job.read_bytes()
            self.assertEqual(job.read_bytes(), baseline)
            request = (args.fixtures / f"{mode}.request.json").read_bytes()
            command = [
                args.native_example, "--job-spec", job, "--group-input", rows,
                "--consumer-commit", revision,
            ]
            if adapter:
                command.extend(["--reference-peft", peft])
            changed = "1" if revision[0] == "0" else "0"
            for wrong in (changed + revision[1:], json.loads(expected)["fixture_producer_revision"]):
                stale = command.copy()
                stale[6] = wrong
                rejected = subprocess.run(stale, input=request, capture_output=True, timeout=30)
                self.assertNotEqual(rejected.returncode, 0)
                self.assertEqual(rejected.stdout, b"")
            for data in (request, expected, rows.read_bytes(), b'{"training_grant":true}'):
                check = subprocess.run(command, input=data, capture_output=True, timeout=30)
                if data == request:
                    self.assertEqual(check.returncode, 0, check.stderr)
                    self.assertEqual(check.stdout, expected)
                else:
                    self.assertNotEqual(check.returncode, 0)
                    self.assertEqual(check.stdout, b"")
        self.assertEqual(clean_revision(args.fixtures), revision)
        self.assertEqual(hashlib.sha256(args.native_example.read_bytes()).hexdigest(), fingerprint)
        print(json.dumps({"consumer_commit": revision, "consumer_sha256": fingerprint}))
        weights = peft / "adapter_model.safetensors"
        changed = bytearray(weights.read_bytes())
        changed[-1] ^= 1
        weights.write_bytes(changed)
        for operation in ("fixture-reference", "reference"):
            denied = self.private / f"corrupt-{operation}"
            bad = self.invoke(operation, denied, peft)
            self.assertNotEqual(bad.returncode, 0)
            self.assertEqual(bad.stdout, b"")
            self.assertFalse(denied.exists())

    def test_persisted_rows_and_derived_permissions_cannot_satisfy_pipe(self) -> None:
        out = self.private / "fixture"
        self.assertEqual(self.invoke("fixture", out).returncode, 0)
        job, group = out / "job.json", out / "rollout.json"
        batch = json.loads(group.read_bytes())
        for invalid in (b"", group.read_bytes(), json.dumps(batch["permissions"]).encode()):
            refused = self.invoke("--job-spec", job, "--group-input", group, grant=invalid)
            self.assertNotEqual(refused.returncode, 0)
            self.assertEqual(refused.stdout, b"")
            self.assertNotIn(batch["episodes"][0]["group_id"].encode(), refused.stderr)
        self.assertFalse((out / "receipt.json").exists())

    def test_job_is_bound_to_current_challenge_and_runtime(self) -> None:
        a, b = self.invoke("job", "campaignA"), self.invoke("job", "campaignB")
        self.assertEqual(a.returncode, 0)
        self.assertEqual(b.returncode, 0)
        self.assertNotEqual(a.stdout, b.stdout)
        self.assertEqual(self.invoke("job", "campaignA").stdout, a.stdout)
        job = json.loads(a.stdout)
        self.assertEqual(job["job_id"], "campaignA")
        self.assertEqual(job["grpo"]["group_size"], 2)
        self.assertEqual(job["max_steps"], 2)
        for value in ("", "../campaignA", "a/b", "group with space"):
            refused = self.invoke("job", value)
            self.assertNotEqual(refused.returncode, 0)
            self.assertEqual(refused.stdout, b"")

    def test_invalid_challenge_and_stale_adapter_refuse_before_load(self) -> None:
        out = self.private / "fresh"
        for challenge, policy in (
            ("../old", ["base"]),
            ("current", ["base", "extra"]),
            ("current", ["base-step-1", "peft", "resume", "unbound", "stale"]),
            ("current", ["reference", "peft", "stale"]),
        ):
            refused = self.invoke("draw", self.private, out, "job", challenge, *policy)
            self.assertNotEqual(refused.returncode, 0)
            self.assertEqual(refused.stdout, b"")
            self.assertFalse(out.exists())

    def test_verify_requires_the_private_draw_pipe(self) -> None:
        out = self.private / "campaign"
        self.assertEqual(self.invoke("fixture", out).returncode, 0)
        supplied = (out / "rollout.json").read_bytes()
        for data in (b"", supplied, b'{"witness_digest":"untrusted","receipt_digest":"untrusted"}'):
            proc = self.invoke("verify", self.private, out, "job", "current", "base", grant=data)
            self.assertNotEqual(proc.returncode, 0)
            self.assertEqual(proc.stdout, b"")
            self.assertFalse((out / "receipt.json").exists())

    def test_live_qualification_checks_runtime_and_platform_before_opening_an_output(self) -> None:
        revision = json.loads(self.invoke("candidate-revision").stdout)
        for commit, device in (("0" * 40, "mlx"), (revision, "cpu"), (revision, "auto")):
            with self.subTest(device=device):
                target = self.private / "unadmitted"
                refused = self.invoke("qualify", self.private, target, "probe", commit, device)
                self.assertNotEqual(refused.returncode, 0)
                self.assertEqual(refused.stdout, b"")
                self.assertFalse(target.exists())

    def test_reference_admission_never_publishes_a_live_grant(self) -> None:
        out = self.private / "contract"
        proc = self.invoke("reference", out)
        self.assertEqual(proc.stdout, b"")
        if args.expect_missing_family:
            self.assertEqual(proc.returncode, 3)
            self.assertFalse(out.exists())
            self.assertIn(b"candidate trainer does not recognize the Nano family", proc.stderr)
            return
        self.assertEqual(proc.returncode, 0)
        receipt = json.loads((out / "receipt.json").read_bytes())
        self.assertEqual(receipt["schema_version"], "devworks.nano_bridge.v1")
        self.assertEqual(receipt["backend"], "portable")
        self.assertNotIn("runtime_commit", receipt)
        self.assertEqual(receipt["fixture_producer_revision"], "dw-699-synthetic-v1")
        self.assertEqual(receipt["trainable_tokens"], 4)
        self.assertFalse(receipt["flat_reward"])
        self.assertEqual(receipt["attempts"], ["nano-synthetic-draw-0", "nano-synthetic-draw-1"])
        self.assertFalse((out / "witnesses.json").exists())


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument(
        "--expect-missing-family",
        action="store_true",
        help="check refusal on the pre-training-contract build only",
    )
    parser.add_argument("--native-example", type=Path, help="paired SW-7720 native CPU example")
    parser.add_argument("--fixtures", type=Path, help="explicit SW-7720 training fixture directory")
    args, options = parser.parse_known_args()
    if args.native_example or args.fixtures:
        if args.expect_missing_family:
            parser.error("native parity needs the candidate training family")
        if not args.native_example or not args.native_example.is_absolute() or not args.native_example.is_file():
            parser.error("provide the absolute path to the reviewed native example")
        if not args.fixtures or not args.fixtures.is_absolute() or not args.fixtures.is_dir():
            parser.error("provide the absolute path to the reviewed SW-7720 training fixtures")
    if not args.binary.is_absolute() or not args.binary.is_file():
        parser.error("provide an absolute path to the verified candidate")
    executable = args.binary.resolve(strict=True)
    unittest.main(argv=[__file__, *options])
