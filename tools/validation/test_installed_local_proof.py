import hashlib
import json
from pathlib import Path
import re
import shutil
import sqlite3
import subprocess
import tempfile
from types import SimpleNamespace
import unittest

import installed_local_proof as proof


PLAN_SHA = "a" * 64
DESKTOP_SHA = "b" * 64
FIXTURE_SHA = "c" * 64


def written(root, name, value):
    path = root / name
    proof.emit(path, value)
    return {"file": name, "sha256": proof.sha256(path)}


class InstalledLocalProofTest(unittest.TestCase):
    def test_weightless_package_check_binds_candidate_and_every_artifact(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            platform = "mlx"
            target, catalog_platform, backend, provider = proof.NATIVE[platform]
            source = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=proof.ROOT, text=True).strip()
            lock = root / "Cargo.lock"
            shutil.copyfile(proof.ROOT / "Cargo.lock", lock)
            tag, commit = re.search(r"SceneWorks/inference\?tag=([^#]+)#([a-f0-9]{40})", lock.read_text()).groups()
            package = root / "DevWorks-apple-silicon.zip"
            package.write_bytes(b"weightless package fixture")
            receipt = {
                "schemaVersion": 1, "platform": platform, "source": source, "target": target,
                "workflow": {"runId": "10", "runAttempt": 1, "revision": source},
                "desktop": {"sha256": DESKTOP_SHA}, "runtime": {"tag": tag, "commit": commit},
                "package": {"file": package.name, "sha256": proof.sha256(package)},
                "lock": {"file": lock.name, "sha256": proof.sha256(lock)},
                "sbom": written(root, "sbom.cdx.json", {"bomFormat": "CycloneDX"}),
                "releaseEvidence": written(root, "release-evidence.json", {
                    "build": source, "target": target, "migrations": [{"version": 1, "checksum": "d" * 64}],
                    "localInference": {"catalog": {
                        "platform": catalog_platform, "backend": backend, "text_llm_ids": [provider],
                        "generator_ids": [], "audio_backend": None,
                    }},
                }),
                "packageQualification": written(root, "install.json", {"kind": "fixture"}),
                "host": {"os": "macOS", "architecture": "arm64", "memoryBytes": 128 * 1024**3,
                         "chip": "Apple", "hardwareModel": "Mac", "interactiveSession": True,
                         "freeBytes": {"profile": 100, "weights": 200, "package": 300}},
            }
            written(root, "package-receipt.json", receipt)
            args = SimpleNamespace(package_receipt=root / "package-receipt.json", output=root / "preflight.json")
            proof.preflight(args)
            report = proof.load(args.output)
            self.assertEqual(report["learnedCasesObserved"], 0)
            self.assertEqual(len(report["cases"]), 6)
            snapshot = next(case["snapshot"] for case in report["cases"] if case["id"] == "qwen4-q4")
            self.assertTrue(proof.hex_id(snapshot["identity"]))
            args = SimpleNamespace(package_receipt=args.package_receipt, output=root / "plan", gpu_uuid=None,
                                   profile_volume=root, weights_volume=root, staging_volume=root)
            proof.prepare(args)
            plan = args.output / "plan.json"
            manifest_sha = proof.sha256(plan)
            written(root, "observations.json", {"planSha256": manifest_sha, "cases": {}})
            empty = SimpleNamespace(plan=plan, plan_sha256=manifest_sha, package_receipt=args.package_receipt,
                                    observations=root / "observations.json", output=root / "empty-receipt.json")
            self.assertEqual(proof.seal(empty), 2)
            self.assertFalse(proof.load(empty.output)["passed"])
            (root / "install.json").write_text("{}")
            with self.assertRaisesRegex(ValueError, "install.json"):
                proof.checked_package(args.package_receipt)

    def test_profile_extracts_same_attempt_usage_reserve_and_redacted_tool_binding(self):
        connection = sqlite3.connect(":memory:")
        self.addCleanup(connection.close)
        connection.row_factory = sqlite3.Row
        connection.executescript("""
            CREATE TABLE usage_attempts(attempt_id, request_id, session_id, connection_id, endpoint_profile,
                catalog_model_id, provider_model_id, purpose, state, execution_root_id, created_at, pricing_snapshot_json);
            CREATE TABLE usage_attempt_balances(attempt_id, classification, priced_micro_usd, monetary_complete,
                local_quiescent, unknown_tail, summary_json);
            CREATE TABLE usage_observations(attempt_id, observation_key, payload_json, sequence);
            CREATE TABLE events(id, aggregate_id, aggregate_kind, kind, payload_json);
            CREATE TABLE session_tool_calls(session_id, attempt_id, ordinal, native_call_id, capability_id,
                call_seq, response_seq, outcome, operation_id);
            CREATE TABLE transcript_chunks(session_id, seq, kind, payload_json, entry_id);
            CREATE TABLE operations(id, capability, payload_json, root_id, created_at);
            CREATE TABLE operation_attempts(operation_id, observations_json);
        """)
        arguments = {"artifactId": "args", "versionId": "version", "sha256": "d" * 64,
                     "byteLength": "42", "mediaType": "application/json"}
        for table, values in {
            "usage_attempts": ("attempt", "request", "session", "local", "EmbeddedLocal", "snapshot", "upstream",
                               "Planning", "Settled", "root", 100, json.dumps({
                                   "host_process": {"pid": 23, "birth": "unused"},
                                   "admitted_boot_id": "boot", "context_epoch": 1,
                                   "selection": {"NativeGeneration": {"requested_effort": "high", "effective_effort": "high"}},
                               })),
            "usage_attempt_balances": ("attempt", "LocalFree", 0, 1, 1, 0, json.dumps({
                "outcome": "ToolCallsReady", "finished_at_ms": 200,
                "meter": {"quantities": {"input_tokens": 8192, "output_tokens": 2}},
            })),
            "usage_observations": ("attempt", "embedded-local-final", json.dumps({"quantities": {"input_tokens": 8192}}), 1),
            "events": ("event", "attempt", "provider_result", "ProviderResultRecorded", json.dumps({
                "attemptId": "attempt", "effectiveOutputReservationTokens": 8192, "sourceContext": "must not be exported",
            })),
            "session_tool_calls": ("session", "attempt", 1, "attempt-1", "sessions.get", 2, 3, "Completed", None),
            "transcript_chunks": ("session", 2, "ToolCallRecorded", json.dumps({"toolCall": {"arguments": arguments}}), "entry"),
            "operations": ("reply", "workspace.reply", json.dumps({"sessionId": "session", "thinkingOffModel": "snapshot"}),
                           None, 100),
            "operation_attempts": ("reply", json.dumps([{"requestId": "request"}, {"replySettlement": {"attemptId": "attempt"}}])),
        }.items():
            connection.execute("INSERT INTO " + table + " VALUES (" + ",".join("?" for _ in values) + ")", values)
        attempt = proof.read_attempt(connection, "attempt")
        binding = json.dumps(["native-tool-call-arguments", "attempt-1", arguments], sort_keys=True, separators=(",", ":"))
        self.assertEqual(attempt["toolCalls"][0]["bindingSha256"], hashlib.sha256(binding.encode()).hexdigest())
        self.assertEqual(attempt["renderedPromptTokens"] + attempt["effectiveOutputReservationTokens"], 16384)
        self.assertEqual((attempt["processId"], attempt["providerResultId"]), (23, "event"))
        self.assertEqual(attempt["ownerReply"]["thinking_off_model"], "snapshot")
        self.assertNotIn("must not be exported", json.dumps(attempt))
        self.assertNotIn("args", json.dumps(attempt))
        connection.execute("UPDATE events SET payload_json = ?", (json.dumps({"attemptId": "foreign"}),))
        with self.assertRaisesRegex(ValueError, "different attempt ID"):
            proof.read_attempt(connection, "attempt")

    def test_full_case_refuses_missing_cap_and_requires_launch_bound_egress_evidence(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            spec = proof.case_plan("mlx")
            spec["fixtures"] = [{"file": "image.png", "sha256": FIXTURE_SHA}]
            spec["snapshotCatalogSha256"] = proof.sha256(proof.CATALOG_PATH)
            case = next(row for row in spec["cases"] if row["id"] == "qwen4-q4")
            roles = spec["scopes"]["full"]["attempts"]
            attempts = {}
            for role in (*roles, "default", "low", "high", "xhigh"):
                attempts[role] = {
                    "attempt_id": role, "session_id": "session", "catalog_model_id": case["snapshot"]["identity"],
                    "endpoint_profile": "EmbeddedLocal", "classification": "LocalFree",
                    "state": "Settled", "local_quiescent": 1, "priced_micro_usd": 0,
                    "outcome": "Completed", "usageObservation": "embedded-local-final",
                    "usage": {"output_tokens": 2}, "renderedPromptTokens": 8192, "boot": "first",
                    "requestedEffort": None, "effectiveEffort": None, "processId": 123, "created_at": 10,
                    "finishedAtMs": 30, "toolCalls": [],
                }
            for effort in ("low", "high", "xhigh"):
                attempts[effort].update(requestedEffort=effort, effectiveEffort=effort)
            attempts["tool"].update(outcome="ToolCallsReady", finishedAtMs=12, toolCalls=[
                {"native_call_id": "tool-1", "bindingSha256": "d" * 64, "response_seq": 3, "outcome": "Completed"},
            ])
            attempts["continuation"].update(created_at=13, toolResultDigests=[["d" * 64, "e" * 64]])
            attempts["recovery"].update(boot="second", processId=124, toolResultDigests=[["d" * 64, "e" * 64]])
            attempts["cancel"].update(outcome="Cancelled", cancellationRequested=True, stopOperationIds=["stop"])
            attempts["schema"].update(ownerReply={
                "schema_id": "devworks.chat/reply", "schema_revision": "1", "schema_sha256": "d" * 64,
                "answerSha256": "e" * 64, "answerMatched": True,
            })
            attempts["image"].update(ownerReply={"imageAttachments": [{"versionId": "image", "sha256": FIXTURE_SHA}]})
            attempts["thinkingOff"].update(effectiveEffort="none", ownerReply={
                "id": "reply", "thinking_off_model": case["snapshot"]["identity"],
            })
            attempts["capacity"].update(execution_root_id="root", purpose="Planning", effectiveOutputReservationTokens=8192)
            witnesses = {}
            for name, (attempt, fields) in {
                "stream": ("stream", {"previewUpdates": 2, "firstPreviewMs": 11, "finalMs": 30}),
                "schema": ("schema", {"schemaSha256": "d" * 64, "replySha256": "e" * 64}),
                "image": ("image", {"attachmentSha256": FIXTURE_SHA, "artifactVersionId": "image", "observedColor": "red"}),
                "stop": ("cancel", {"operation": "runs.stop", "operationId": "stop",
                                    "latePublications": 0, "lateToolEffects": 0}),
                "reasoning": ("stream", {"reasoningPreviewUpdates": 1, "separateFromAnswer": True}),
                "recovery": ("recovery", {"replayedToolResults": 1, "repeatedToolEffects": 0}),
                "thinkingOff": ("thinkingOff", {"operationId": "reply", "reasoningPreviewUpdates": 0}),
            }.items():
                witnesses[name] = written(root, f"{name}.json", {
                    "kind": "DW-472Observation", "case": case["id"], "desktopSha256": DESKTOP_SHA,
                    "planSha256": PLAN_SHA, "check": name, "attemptId": attempt, **fields,
                })
            offline = {"kind": "DW-472Offline", "case": case["id"], "desktopSha256": DESKTOP_SHA,
                       "planSha256": PLAN_SHA, "processIds": [123, 124], "method": "test fixture",
                       "nonLoopbackAllowed": 0, "blockedProbe": True, "startedMs": 0, "endedMs": 50}
            witnesses["offline"] = written(root, "offline.json", offline)
            witnesses["snapshot"] = written(root, "snapshot.json", {
                "kind": "DW-472Snapshot", "case": case["id"], "planSha256": PLAN_SHA, "snapshot": case["snapshot"]["identity"],
                "artifactRevision": case["snapshot"]["revision"], "verifiedBytes": case["snapshot"]["total_bytes"],
                "catalogSha256": spec["snapshotCatalogSha256"],
            })
            capture = {"kind": "DW-472InstalledProfile", "planSha256": PLAN_SHA,
                       "desktopSha256": DESKTOP_SHA, "attempts": attempts}
            result = {"profile": written(root, "profile.json", capture), "witnesses": witnesses,
                      "attempts": {role: role for role in roles}, "effortAttempts": ["default", "low", "high", "xhigh"]}
            check = proof.check_case(case, spec, result, PLAN_SHA, DESKTOP_SHA, root)
            self.assertEqual(check["capacity"]["renderedPlusReservedTokens"], 16384)
            attempts["recovery"]["toolResultDigests"] = [["d" * 64, "f" * 64]]
            result["profile"] = written(root, "changed-result.json", capture)
            with self.assertRaisesRegex(ValueError, "no recovery of the same recorded tool result"):
                proof.check_case(case, spec, result, PLAN_SHA, DESKTOP_SHA, root)
            attempts["recovery"]["toolResultDigests"] = [["d" * 64, "e" * 64]]
            attempts["capacity"]["effectiveOutputReservationTokens"] = None
            result["profile"] = written(root, "missing-cap.json", capture)
            with self.assertRaisesRegex(ValueError, "actual rendered prompt plus effective reserve"):
                proof.check_case(case, spec, result, PLAN_SHA, DESKTOP_SHA, root)
            witnesses["offline"] = written(root, "partial-offline.json", {**offline, "processIds": [123]})
            with self.assertRaisesRegex(ValueError, "offline evidence does not cover"):
                proof.check_case(case, spec, result, PLAN_SHA, DESKTOP_SHA, root)


if __name__ == "__main__":
    unittest.main()
