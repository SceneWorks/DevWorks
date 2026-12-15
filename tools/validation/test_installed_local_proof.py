import hashlib
import http.client
import io
import json
from pathlib import Path
import plistlib
import re
import shutil
import sqlite3
import subprocess
import tempfile
import threading
from types import SimpleNamespace
import unittest
from unittest.mock import patch
import zipfile

import installed_local_proof as proof
from stream_provider import Fixture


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
            prefix = "DevWorks.app/Contents"
            names = {key: f"{prefix}/MacOS/{binary}" for key, binary in
                     (("desktop", "devworks-desktop"), ("worker", "devworks-pdf-worker"))}
            binaries = {key: bytes.fromhex("cffaedfe0c000001") + key.encode("ascii") for key in names}
            with zipfile.ZipFile(package, "w") as archive:
                for key, name in names.items():
                    archive.writestr(name, binaries[key])
                archive.write(lock, f"{prefix}/Resources/notices/Cargo.lock")
                archive.writestr(f"{prefix}/_CodeSignature/CodeResources", b"signature fixture")
                archive.writestr(f"{prefix}/Info.plist", plistlib.dumps({
                    "CFBundlePackageType": "APPL", "CFBundleExecutable": "devworks-desktop",
                    "LSMinimumSystemVersion": "26.2",
                }))
            qualified_binaries = {key: {"path": names[key], "bytes": len(data), "sha256": hashlib.sha256(data).hexdigest()}
                                  for key, data in binaries.items()}
            migrations = [{"version": 1, "checksum": "d" * 64, "minimumReader": 1, "minimumWriter": 1}]
            workflow = {"runId": "10", "runAttempt": "1", "revision": source}
            local = {"catalog": {"platform": catalog_platform, "backend": backend, "text_llm_ids": [provider],
                                 "generator_ids": [], "audio_backend": None}}
            qualification = {
                "source": source, "workflow": workflow, "target": target, "macQualificationSigning": "ad-hoc",
                "archiveSha256": proof.sha256(package), "archiveBytes": package.stat().st_size,
                "lockSha256": proof.sha256(lock), "localInference": local, **qualified_binaries,
                "boot": {"runtimeBuild": source, "runtimeTarget": target, "renderedAndClosedCleanly": True,
                         "migrations": migrations, "latestBootShutdown": "Clean"},
            }
            receipt = {
                "schemaVersion": 1, "platform": platform, "source": source, "target": target,
                "workflow": workflow, "desktop": {"sha256": qualified_binaries["desktop"]["sha256"]},
                "runtime": {"tag": tag, "commit": commit},
                "package": {"file": package.name, "sha256": proof.sha256(package)},
                "lock": {"file": lock.name, "sha256": proof.sha256(lock)},
                "sbom": written(root, "sbom.cdx.json", {"bomFormat": "CycloneDX",
                                                        "components": [{"name": proof.RUNTIME_NAMES[platform]}]}),
                "releaseEvidence": written(root, "release-evidence.json", {
                    "build": source, "target": target, "migrations": migrations, "localInference": local,
                }),
                "packageQualification": written(root, "qualification.json", qualification),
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
            execution = {"os": "macOS execution host", "memoryBytes": 256 * 1024**3, "interactiveSession": True}
            with patch.object(proof, "execution_host", return_value=(execution, {"hardwareModel": "execution Mac"})):
                proof.prepare(args)
            plan = args.output / "plan.json"
            self.assertEqual(proof.load(plan)["executionHost"], execution)
            manifest_sha = proof.sha256(plan)
            written(root, "observations.json", {"planSha256": manifest_sha, "cases": {}})
            empty = SimpleNamespace(plan=plan, plan_sha256=manifest_sha, package_receipt=args.package_receipt,
                                    observations=root / "observations.json", output=root / "empty-receipt.json")
            self.assertEqual(proof.seal(empty), 2)
            self.assertFalse(proof.load(empty.output)["passed"])
            (root / "qualification.json").write_text("{}", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "qualification.json"):
                proof.checked_package(args.package_receipt)
            receipt["packageQualification"] = written(root, "arbitrary-report.json", {"kind": "fixture"})
            (root / "package-receipt.json").unlink()
            written(root, "package-receipt.json", receipt)
            with self.assertRaises((ValueError, KeyError)):
                proof.checked_package(args.package_receipt)
            with zipfile.ZipFile(package, "w") as archive:
                archive.writestr("arbitrary.txt", b"arbitrary archive")
            qualification.update(archiveSha256=proof.sha256(package), archiveBytes=package.stat().st_size)
            receipt["package"]["sha256"] = qualification["archiveSha256"]
            receipt["packageQualification"] = written(root, "rehashed-qualification.json", qualification)
            (root / "package-receipt.json").unlink()
            written(root, "package-receipt.json", receipt)
            with self.assertRaisesRegex(KeyError, "MacOS/devworks-desktop"):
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
            CREATE TABLE operations(id, capability, payload_json, root_id, created_at, state);
            CREATE TABLE operation_attempts(operation_id, observations_json, state);
        """)
        arguments = {"artifactId": "args", "versionId": "version", "sha256": "d" * 64,
                     "byteLength": "42", "mediaType": "application/json"}
        call = {"attemptId": "attempt", "nativeCallId": "attempt-1", "ordinal": "1"}
        for table, values in {
            "usage_attempts": ("attempt", "request", "session", "local", "EmbeddedLocal", "snapshot", "upstream",
                               "Conversation", "Settled", "root", 100, json.dumps({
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
            "transcript_chunks": ("session", 2, "ToolCallRecorded", json.dumps({
                "toolCall": {"arguments": arguments, "call": call}}), "entry"),
            "operations": ("reply", "workspace.reply", json.dumps({"sessionId": "session", "thinkingOffModel": "snapshot"}),
                           None, 100, "ObservedComplete"),
            "operation_attempts": ("reply", json.dumps([{"requestId": "request"}, {
                "replySettlement": {"attemptId": "attempt", "kind": "WorkspaceReplyCompleted"},
            }]), "ObservedComplete"),
        }.items():
            connection.execute("INSERT INTO " + table + " VALUES (" + ",".join("?" for _ in values) + ")", values)
        response = {"call": call, "outcome": {"kind": "Completed", "artifacts": [
            {"mediaType": "text/plain", "sha256": "e" * 64}, {"mediaType": "image/png", "sha256": "f" * 64},
        ]}}
        connection.execute("INSERT INTO transcript_chunks VALUES (?, ?, ?, ?, ?)",
                           ("session", 3, "ToolResponseRecorded", json.dumps(response), "result"))
        attempt = proof.read_attempt(connection, "attempt")
        binding = json.dumps(["native-tool-call-arguments", "attempt-1", arguments], sort_keys=True, separators=(",", ":"))
        self.assertEqual(attempt["toolCalls"][0]["bindingSha256"], hashlib.sha256(binding.encode()).hexdigest())
        self.assertEqual(attempt["toolCalls"][0]["textResultSha256s"], ["e" * 64])
        self.assertEqual(attempt["renderedPromptTokens"] + attempt["effectiveOutputReservationTokens"], 16384)
        self.assertEqual((attempt["processId"], attempt["providerResultId"]), (23, "event"))
        self.assertEqual(attempt["ownerReply"]["thinking_off_model"], "snapshot")
        self.assertEqual(attempt["ownerReply"]["completed"], 1)
        self.assertEqual(attempt["purpose"], "Conversation")
        self.assertNotIn("coordinatorPurpose", attempt)
        self.assertNotIn("must not be exported", json.dumps(attempt))
        self.assertNotIn("args", json.dumps(attempt))
        connection.execute("UPDATE transcript_chunks SET session_id = 'unrelated' WHERE seq = 3")
        with self.assertRaisesRegex(ValueError, "tool outcome differs from the transcript"):
            proof.read_attempt(connection, "attempt")
        connection.execute("UPDATE events SET payload_json = ?", (json.dumps({"attemptId": "foreign"}),))
        with self.assertRaisesRegex(ValueError, "different attempt ID"):
            proof.read_attempt(connection, "attempt")

    def test_capture_verifies_coordinator_tool_result_against_both_host_artifacts(self):
        with tempfile.TemporaryDirectory() as scratch, sqlite3.connect(":memory:") as connection:
            root = Path(scratch)
            connection.row_factory = sqlite3.Row
            connection.executescript("""
                CREATE TABLE actors(id, kind);
                CREATE TABLE artifacts(id, state, provenance_json);
                CREATE TABLE artifact_versions(id, artifact_id, blob_digest, deleted_at, media_type, source_json);
                CREATE TABLE blobs(digest, generation, byte_count, relative_path, state);
                INSERT INTO actors VALUES ('host', 'host');
            """)

            def artifact(name, data, media_type, derived, source):
                encoded = (data if isinstance(data, str) else json.dumps(data, separators=(",", ":"))).encode()
                digest = hashlib.sha256(encoded).hexdigest()
                path = root / "artifacts" / "sha256" / digest[:2] / f"{digest}.generation"
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(encoded)
                host = {"principalKind": "Host", "producedBy": "host"}
                connection.execute("INSERT INTO blobs VALUES (?, 'generation', ?, ?, 'Present')",
                                   (digest, len(encoded), path.relative_to(root).as_posix()))
                connection.execute("INSERT INTO artifacts VALUES (?, 'Live', ?)",
                                   (name, json.dumps({**host, "derived": derived})))
                connection.execute("INSERT INTO artifact_versions VALUES (?, ?, ?, NULL, ?, ?)",
                                   (name, name, digest, media_type, json.dumps({**host, "source": source})))
                return {"artifactId": name, "versionId": name, "sha256": digest, "mediaType": media_type,
                        "byteLength": str(len(encoded))}, path

            call_key = {"attemptId": "producer", "nativeCallId": "native-call", "ordinal": "1"}
            capability = "devworks-query/ui.current_screen"
            args = {"artifactId": "args", "versionId": "args", "sha256": "a" * 64,
                    "byteLength": "2", "mediaType": "application/json"}
            route = {"connectionId": "local", "modelId": "model"}

            def native_item(name, data, attempt, request):
                source = {"kind": "ProviderOutput", "attemptId": attempt, "requestId": request}
                derived = {**source, "kind": "ProviderEvidence", "sessionId": "session", "nativeBinding": route}
                return artifact(name, data, "application/json", derived, source)[0]

            recorded = {"arguments": args, "call": call_key, "capabilityId": capability,
                        "nativeItem": native_item("native", {"name": "screen"}, "producer", "request")}
            binding = proof.digest_json(["native-tool-call-arguments", "native-call", args])
            observation = {"operation": "ui.current_screen", "outcomeKind": "ObservedResult", "observedAtMs": "1"}
            raw = {"kind": "Result", "result": {"kind": "ui.current_screen",
                                              "value": {"private-screen-content": 0}}}
            raw_base = {"kind": "ToolResult", "sessionId": "session"}
            raw_provenance = {**raw_base, "call": call_key, "coordinatorObservation": observation}
            raw_ref, raw_path = artifact("raw", raw, "application/json", raw_provenance,
                                         {**raw_base, "attemptId": "producer", "nativeCallId": "native-call"})
            evidence = {"resultArtifact": raw_ref, "sessionId": "session", "transcriptSequence": "6",
                        "observation": observation}
            context_source = {"kind": "ProviderTurnContinuation", "sessionId": "session", "attemptId": "producer",
                              "binding": route, "observedSequence": 6}
            producer = {"attempt_id": "producer", "request_id": "request", "session_id": "session", "outcome": "ToolCallsReady",
                        "finishedAtMs": 12, "ownerReply": {"id": "reply", "completed": 0},
                        "toolCalls": [{"call_seq": 4, "response_seq": 6, "ordinal": 1, "capability_id": capability,
                                       "native_call_id": "native-call", "bindingSha256": binding, "outcome": "Completed",
                                       "textResultSha256s": [raw_ref["sha256"]]}]}
            continuation = {"attempt_id": "continuation", "session_id": "session", "outcome": "Completed",
                            "created_at": 13, "ownerReply": {"id": "reply", "completed": 1}, "toolCalls": []}
            attempts = {"producer": producer, "continuation": continuation}
            receipt = {"sessionId": "session", "attemptId": "continuation", "turnStartSequence": 6, "binding": route}
            materials = {"producer": ({"binding": route}, {4: (recorded, [raw_ref])}), "continuation": (receipt, {})}

            def exchange(contents, call_id="native-call", arguments=args, wire_name="screen"):
                result = contents if isinstance(contents, str) else json.dumps(contents, sort_keys=True, separators=(",", ":"))
                call = {"kind": "ToolCall", "callId": call_id, "arguments": arguments}
                if wire_name is not None:
                    call["wireName"] = wire_name
                return [
                    {"role": "Assistant", "content": [call]},
                    {"role": "User", "content": [{"kind": "ToolResult", "callId": call_id, "isError": False,
                                                  "content": [{"kind": "Text", "text": result}]}]},
                ], hashlib.sha256(result.encode()).hexdigest()

            def materialize(name, contents, arguments=args, wire_name="screen"):
                messages, digest = exchange(contents, arguments=arguments, wire_name=wire_name)
                context = {"version": 1, "messages": messages}
                reference, path = artifact(name, context, proof.PROVIDER_CONTEXT_MEDIA,
                                           {**context_source, "workspaceReply": "reply"}, context_source)
                receipt["sourceContext"] = reference
                continuation["toolResultDigests"] = [[binding, digest]]
                return path

            contents = {**raw, "coordinatorEvidence": evidence}
            context_path = materialize("context", contents)
            first_context_ref = receipt["sourceContext"]
            proof.observe_coordinator_tool_results(connection, root, attempts, materials)
            [witness] = continuation["coordinatorToolResults"]
            self.assertEqual(witness, {
                "sessionId": "session", "producerAttemptId": "producer", "continuationAttemptId": "continuation",
                "bindingSha256": binding, "responseSequence": 6, "rawResultSha256": raw_ref["sha256"],
                "sourceContextSha256": proof.digest_json(receipt["sourceContext"]),
                "textSha256": continuation["toolResultDigests"][0][1],
            })
            self.assertNotEqual(witness["textSha256"], raw_ref["sha256"])
            self.assertNotIn("private-screen-content", json.dumps(attempts))
            for path in (raw_path, context_path):
                with self.subTest(blob=path.name):
                    data = path.read_bytes()
                    path.write_bytes(b"!" + data[1:])
                    with self.assertRaisesRegex(ValueError, "bytes did not match"):
                        proof.observe_coordinator_tool_results(connection, root, attempts, materials)
                    path.write_bytes(data)
            foreign_call = {**call_key, "nativeCallId": "foreign"}
            connection.execute("UPDATE artifacts SET provenance_json = json_set(provenance_json,'$.derived.call',json(?)) "
                               "WHERE id = 'raw'", (json.dumps(foreign_call),))
            with self.assertRaisesRegex(ValueError, "exact host observation"):
                proof.observe_coordinator_tool_results(connection, root, attempts, materials)
            connection.execute("UPDATE artifacts SET provenance_json = json_set(provenance_json,'$.derived.call',json(?)) "
                               "WHERE id = 'raw'", (json.dumps(call_key),))
            for field, value in (("sessionId", "foreign"), ("transcriptSequence", "7"),
                                 ("resultArtifact", {**raw_ref, "versionId": "foreign"}),
                                 ("observation", {**observation, "observedAtMs": "2"})):
                with self.subTest(field=field):
                    materialize(field, {**raw, "coordinatorEvidence": {**evidence, field: value}})
                    with self.assertRaisesRegex(ValueError, "differs beyond its exact coordinator evidence"):
                        proof.observe_coordinator_tool_results(connection, root, attempts, materials)
            changed_result = {**raw["result"], "value": {"private-screen-content": False}}
            materialize("changed-payload", {**contents, "result": changed_result})
            with self.assertRaisesRegex(ValueError, "differs beyond its exact coordinator evidence"):
                proof.observe_coordinator_tool_results(connection, root, attempts, materials)
            materialize("changed-arguments", contents, {**args, "versionId": "foreign"})
            with self.assertRaisesRegex(ValueError, "exact successful tool exchange"):
                proof.observe_coordinator_tool_results(connection, root, attempts, materials)
            for label, alias in (("changed-alias", "other"), ("missing-alias", None)):
                with self.subTest(alias=alias):
                    materialize(label, contents, wire_name=alias)
                    with self.assertRaisesRegex(ValueError, "exact successful tool exchange"):
                        proof.observe_coordinator_tool_results(connection, root, attempts, materials)
            receipt["sourceContext"] = first_context_ref
            continuation["toolResultDigests"] = [[binding, witness["textSha256"]]]
            connection.execute("UPDATE artifacts SET provenance_json = json_set(provenance_json,'$.derived.attemptId',?) "
                               "WHERE id = 'native'", ("foreign",))
            with self.assertRaisesRegex(ValueError, "native tool alias does not bind the exact producer"):
                proof.observe_coordinator_tool_results(connection, root, attempts, materials)
            connection.execute("UPDATE artifacts SET provenance_json = json_set(provenance_json,'$.derived.attemptId',?) "
                               "WHERE id = 'native'", ("producer",))

            decimal_raw = {**raw, "result": {**raw["result"], "value": {"private-screen-content": "decimal-marker"}}}

            def decimal_text(body, number):
                return json.dumps(body, separators=(",", ":")).replace('"decimal-marker"', number)

            number_ref, _ = artifact("decimal-raw", decimal_text(decimal_raw, "9007199254740992.0"),
                                     "application/json", raw_provenance,
                                     {**raw_base, "attemptId": "producer", "nativeCallId": "native-call"})
            materials["producer"][1][4] = (recorded, [number_ref])
            decimal_contents = {**decimal_raw, "coordinatorEvidence": {**evidence, "resultArtifact": number_ref}}
            materialize("exact-number", decimal_text(decimal_contents, "9007199254740992.0"))
            proof.observe_coordinator_tool_results(connection, root, attempts, materials)
            for label, number in (("different-decimal", "9007199254740993.0"), ("different-type", "9007199254740992")):
                with self.subTest(number=number):
                    materialize(label, decimal_text(decimal_contents, number))
                    with self.assertRaisesRegex(ValueError, "differs beyond its exact coordinator evidence"):
                        proof.observe_coordinator_tool_results(connection, root, attempts, materials)
            materials["producer"][1][4] = (recorded, [raw_ref])

            second_key = {**call_key, "attemptId": "second-producer", "nativeCallId": "second-call"}
            second_raw = {**raw, "result": {**raw["result"], "value": {"private-screen-content": 1}}}
            second_raw_ref, _ = artifact("second-raw", second_raw, "application/json",
                                         {**raw_provenance, "call": second_key},
                                         {**raw_base, "attemptId": "second-producer", "nativeCallId": "second-call"})
            second_recorded = {**recorded, "call": second_key,
                               "nativeItem": native_item("second-native", {"function": {"name": "second-screen"}},
                                                         "second-producer", "second-request")}
            second_binding = proof.digest_json(["native-tool-call-arguments", "second-call", args])
            second_producer = {**producer, "attempt_id": "second-producer", "request_id": "second-request",
                               "created_at": 13, "finishedAtMs": 22, "state": "Settled", "toolCalls": [
                                   {**producer["toolCalls"][0], "call_seq": 8, "response_seq": 10,
                                    "native_call_id": "second-call", "bindingSha256": second_binding,
                                    "textResultSha256s": [second_raw_ref["sha256"]]},
                               ]}
            second_source = {**context_source, "attemptId": "second-producer", "observedSequence": 10}
            second_contents = {**second_raw, "coordinatorEvidence": {**evidence, "resultArtifact": second_raw_ref,
                                                                    "transcriptSequence": "10"}}
            first_messages, first_digest = exchange(contents)
            second_messages, second_digest = exchange(second_contents, "second-call", wire_name="second-screen")
            final_context, _ = artifact("two-tool-rounds", {"version": 1, "messages": first_messages + second_messages},
                                        proof.PROVIDER_CONTEXT_MEDIA, {**second_source, "workspaceReply": "reply"},
                                        second_source)
            attempts["second-producer"] = second_producer
            first_receipt = {**receipt, "attemptId": "second-producer", "sourceContext": first_context_ref}
            materials["second-producer"] = (first_receipt, {8: (second_recorded, [second_raw_ref])})
            receipt.update(sourceContext=final_context, turnStartSequence=10)
            continuation.update(created_at=23, toolResultDigests=[[binding, first_digest], [second_binding, second_digest]],
                                coordinatorToolResults=[])
            proof.observe_coordinator_tool_results(connection, root, attempts, materials)
            self.assertEqual({(entry["producerAttemptId"], entry["bindingSha256"], entry["textSha256"])
                              for entry in continuation["coordinatorToolResults"]},
                             {("producer", binding, first_digest), ("second-producer", second_binding, second_digest)})

            # The exact prior window need not be exported in the stopped profile capture.
            del attempts["second-producer"]
            continuation["coordinatorToolResults"] = []
            with patch.object(proof, "read_attempt", return_value=second_producer) as lookup:
                proof.observe_coordinator_tool_results(connection, root, attempts, materials)
                lookup.assert_called_once_with(connection, "second-producer")
            self.assertEqual([entry["textSha256"] for entry in continuation["coordinatorToolResults"]], [first_digest])
            for changes in ({"ownerReply": {"id": "another-reply"}}, {"session_id": "another-session"},
                            {"created_at": 11}, {"finishedAtMs": 24}, {"state": "Dispatched"}):
                with self.subTest(prior=changes), patch.object(proof, "read_attempt", return_value={**second_producer, **changes}):
                    with self.assertRaisesRegex(ValueError, "predecessor is outside the exact owner reply"):
                        proof.observe_coordinator_tool_results(connection, root, attempts, materials)

    def test_coordinator_purpose_requires_matching_admitted_work_lineage(self):
        database = sqlite3.connect(":memory:")
        self.addCleanup(database.close)
        database.executescript("""
            CREATE TABLE usage_attempts(attempt_id, request_id, operation_id, session_id, execution_root_id,
                execution_id, assignment_id, purpose, role);
            CREATE TABLE executions(id, root_id, boot_id, purpose);
            CREATE TABLE router_requests(request_id, operation_id, session_id, purpose);
            CREATE TABLE operations(id, root_id, capability);
            INSERT INTO usage_attempts VALUES ('attempt', 'request', 'operation', 'session', 'root',
                'execution', 'assignment', 'Conversation', 'IssueCoordinator');
            INSERT INTO executions VALUES ('execution', 'root', 'boot', 'Implementation');
            INSERT INTO router_requests VALUES ('request', 'operation', 'session', 'Conversation');
            INSERT INTO operations VALUES ('operation', 'root', 'router.request');
            INSERT INTO router_requests VALUES ('other-request', 'other-operation', 'other-session', 'Conversation');
            INSERT INTO operations VALUES ('other-operation', 'root', 'router.request');
        """)
        dispatch = {"implementation": True, "root_id": "root", "execution_id": "execution",
                    "assignment_id": "assignment", "turn_id": "turn"}
        self.assertEqual(proof.coordinator_purpose(database, "attempt", dispatch, "boot"), "Implementation")
        for unrelated in (None, {**dispatch, "root_id": "other"}, {**dispatch, "assignment_id": "other"},
                          {**dispatch, "execution_id": "other"}, {**dispatch, "implementation": 1}):
            with self.subTest(dispatch=unrelated):
                self.assertIsNone(proof.coordinator_purpose(database, "attempt", unrelated, "boot"))
        self.assertIsNone(proof.coordinator_purpose(database, "attempt", dispatch, "different-boot"))
        # A planning attempt remains planning after the same Work execution advances.
        planning = {**dispatch, "implementation": False}
        self.assertEqual(proof.coordinator_purpose(database, "attempt", planning, "boot"), "Planning")
        database.execute("UPDATE usage_attempts SET session_id = 'other-session'")
        self.assertIsNone(proof.coordinator_purpose(database, "attempt", planning, "boot"))
        database.execute("UPDATE usage_attempts SET session_id = 'session'")
        database.execute("UPDATE router_requests SET operation_id = 'other-operation' WHERE request_id = 'request'")
        self.assertIsNone(proof.coordinator_purpose(database, "attempt", planning, "boot"))
        database.execute("UPDATE router_requests SET operation_id = 'operation' WHERE request_id = 'request'")
        database.execute("UPDATE usage_attempts SET purpose = 'Compaction'")
        database.execute("UPDATE router_requests SET purpose = 'Compaction' WHERE request_id = 'request'")
        self.assertIsNone(proof.coordinator_purpose(database, "attempt", planning, "boot"))
        database.execute("UPDATE usage_attempts SET purpose = 'Conversation'")
        database.execute("UPDATE router_requests SET purpose = 'Conversation' WHERE request_id = 'request'")
        database.execute("UPDATE usage_attempts SET role = 'Worker'")
        self.assertIsNone(proof.coordinator_purpose(database, "attempt", planning, "boot"))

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
                {"native_call_id": "tool-1", "bindingSha256": "d" * 64, "response_seq": 3, "outcome": "Completed",
                 "textResultSha256s": ["e" * 64]},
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
            attempts["capacity"].update(execution_root_id="root", purpose="Conversation", coordinatorPurpose="Planning",
                                        effectiveOutputReservationTokens=8192)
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
                       "desktopSha256": DESKTOP_SHA, "attempts": attempts, "storeId": "offline"}
            result = {"profile": written(root, "profile.json", capture), "witnesses": witnesses,
                      "attempts": {role: role for role in roles}, "effortAttempts": ["default", "low", "high", "xhigh"]}
            check = proof.check_case(case, spec, result, PLAN_SHA, DESKTOP_SHA, root)
            self.assertEqual(check["capacity"]["renderedPlusReservedTokens"], 16384)
            del attempts["capacity"]["coordinatorPurpose"]
            result["profile"] = written(root, "conversation-capacity.json", capture)
            with self.assertRaisesRegex(ValueError, "coordinator turn lacks actual rendered prompt"):
                proof.check_case(case, spec, result, PLAN_SHA, DESKTOP_SHA, root)
            attempts["capacity"].update(purpose="Compaction", coordinatorPurpose="Planning")
            result["profile"] = written(root, "compaction-capacity.json", capture)
            with self.assertRaisesRegex(ValueError, "coordinator turn lacks actual rendered prompt"):
                proof.check_case(case, spec, result, PLAN_SHA, DESKTOP_SHA, root)
            attempts["capacity"]["purpose"] = "Conversation"
            attempts["capacity"].update(coordinatorPurpose="Implementation", effectiveOutputReservationTokens=8191)
            result["profile"] = written(root, "below-threshold.json", capture)
            with self.assertRaisesRegex(ValueError, "coordinator turn lacks actual rendered prompt"):
                proof.check_case(case, spec, result, PLAN_SHA, DESKTOP_SHA, root)
            attempts["capacity"]["effectiveOutputReservationTokens"] = 8192
            attempts["tool"]["toolCalls"][0]["outcome"] = "OperationAccepted"
            result["profile"] = written(root, "accepted-only.json", capture)
            with self.assertRaisesRegex(ValueError, "missing serial durable tool effect"):
                proof.check_case(case, spec, result, PLAN_SHA, DESKTOP_SHA, root)
            attempts["tool"]["toolCalls"][0]["outcome"] = "Completed"
            attempts["continuation"]["toolResultDigests"] = [["d" * 64, "f" * 64]]
            result["profile"] = written(root, "different-tool-artifact.json", capture)
            with self.assertRaisesRegex(ValueError, "did not carry the recorded tool result"):
                proof.check_case(case, spec, result, PLAN_SHA, DESKTOP_SHA, root)
            attempts["continuation"]["toolResultDigests"] = [["d" * 64, "e" * 64]]
            attempts["recovery"]["toolResultDigests"] = [["d" * 64, "f" * 64]]
            result["profile"] = written(root, "changed-result.json", capture)
            with self.assertRaisesRegex(ValueError, "no recovery of the same recorded tool result"):
                proof.check_case(case, spec, result, PLAN_SHA, DESKTOP_SHA, root)
            attempts["tool"]["ownerReply"] = {"id": "reply", "completed": 0}
            attempts["continuation"].update(ownerReply={"id": "reply", "completed": 1}, sourceContextSha256="1" * 64,
                                            toolResultDigests=[["d" * 64, "f" * 64]])
            witness = {"sessionId": "session", "producerAttemptId": "tool", "continuationAttemptId": "continuation",
                       "bindingSha256": "d" * 64, "responseSequence": 3, "rawResultSha256": "e" * 64,
                       "sourceContextSha256": "1" * 64, "textSha256": "f" * 64}
            attempts["continuation"]["coordinatorToolResults"] = [witness]
            result["profile"] = written(root, "coordinator-tool-result.json", capture)
            proof.check_case(case, spec, result, PLAN_SHA, DESKTOP_SHA, root)
            for field, value in (("sessionId", "foreign"), ("producerAttemptId", "foreign"),
                                 ("continuationAttemptId", "foreign"), ("bindingSha256", "2" * 64),
                                 ("responseSequence", 4), ("rawResultSha256", "2" * 64),
                                 ("sourceContextSha256", "2" * 64), ("textSha256", "2" * 64)):
                with self.subTest(field=field):
                    attempts["continuation"]["coordinatorToolResults"] = [{**witness, field: value}]
                    result["profile"] = written(root, f"wrong-{field}.json", capture)
                    with self.assertRaisesRegex(ValueError, "did not carry the recorded tool result"):
                        proof.check_case(case, spec, result, PLAN_SHA, DESKTOP_SHA, root)
            attempts["continuation"]["coordinatorToolResults"] = [witness]
            attempts["recovery"]["toolResultDigests"] = [["d" * 64, "e" * 64]]
            result["profile"] = written(root, "recovered-raw-instead-of-materialized.json", capture)
            with self.assertRaisesRegex(ValueError, "no recovery of the same recorded tool result"):
                proof.check_case(case, spec, result, PLAN_SHA, DESKTOP_SHA, root)
            attempts["recovery"]["toolResultDigests"] = [["d" * 64, "f" * 64]]
            attempts["capacity"]["effectiveOutputReservationTokens"] = None
            result["profile"] = written(root, "missing-cap.json", capture)
            with self.assertRaisesRegex(ValueError, "actual rendered prompt plus effective reserve"):
                proof.check_case(case, spec, result, PLAN_SHA, DESKTOP_SHA, root)
            witnesses["offline"] = written(root, "partial-offline.json", {**offline, "processIds": [123]})
            with self.assertRaisesRegex(ValueError, "offline evidence does not cover"):
                proof.check_case(case, spec, result, PLAN_SHA, DESKTOP_SHA, root)

    def test_mixed_evidence_requires_exact_persisted_approval_and_matching_posts_after_it(self):
        connection = sqlite3.connect(":memory:")
        self.addCleanup(connection.close)
        connection.row_factory = sqlite3.Row
        connection.executescript("""
            CREATE TABLE decision_approvals(id, operation_kind, state, target_id, revision, content_digest, scope_digest,
                payload_json, restore_epoch, created_at, decided_at, decided_by);
            CREATE TABLE human_decisions(source, proposal_id, decision, actor_id, decided_at, reviewed_revision,
                content_digest, scope_digest, reviewed_snapshot_json);
            CREATE TABLE protected_route_dispatches(approval_id);
            CREATE TABLE actors(id, kind);
            CREATE TABLE protected_attempt_routes(attempt_id, lineage_sha256);
            CREATE TABLE session_context_epochs(session_id, epoch, previous_epoch, reason, seq, created_at, context_json);
            CREATE TABLE operations(id, capability, payload_json);
            CREATE TABLE transcript_chunks(session_id, entry_id, kind);
        """)
        artifact = {"artifactId": "private-context", "versionId": "one", "sha256": "a" * 64,
                    "byteLength": "32", "mediaType": "application/json"}
        local = {"attempt_id": "local", "catalog_model_id": "local-snapshot", "connection_id": "local-connection",
                 "created_at": 100, "finishedAtMs": 200}
        remote = {"attempt_id": "remote", "request_id": "request", "session_id": "session", "purpose": "Conversation",
                  "connection_id": "remote-connection", "endpoint_profile": "CompatibleChat", "catalog_model_id": "catalogue",
                  "provider_model_id": "w03-stream-0", "contextEpoch": 2, "providerAccountRevision": "4",
                  "usage": {"input_tokens": 12, "output_tokens": 2},
                  "created_at": 304, "finishedAtMs": 500, "state": "Settled", "outcome": "Completed",
                  "ownerReply": {"id": "owner-reply", "user_entry_id": "user-entry", "completed": 1},
                  "sourceContextSha256": proof.digest_json(artifact)}
        endpoint = "http://127.0.0.1:25213/v1"
        reviewed = {
            "session": "session", "store": "mixed-store", "restoreEpoch": 0, "purpose": "Conversation",
            "inputSha256": "e" * 64, "intent": {"request": "request", "selection": {}},
            "destination": {"model": "catalogue", "provider": {
                "connection": "remote-connection", "profile": "CompatibleChat", "accountRevision": 4,
                "endpoint": endpoint, "accountDigest": "f" * 64, "restoreEpoch": 0,
            }},
            "lineage": [{"session": "session", "transcriptSequence": 8, "epoch": 2, "protectionRevision": 3,
                         "lastLocalPin": {"model": "local-snapshot", "connection": "local-connection"},
                         "pin": ["pin", 2, {"kind": "Model"}],
                         "sealedContext": [3, 1, 7, {**artifact, "versionId": "previous"}]}],
        }
        digest = proof.digest_json(reviewed)
        scope = proof.digest_json({"owner": reviewed, "authority": None})
        approval_id = "disclosure-" + digest
        for table, values in {
            "decision_approvals": (approval_id, "router.disclose_context", "Approved", "session", 2, digest, scope,
                                   json.dumps({"reviewed": reviewed, "binding": reviewed}), 0, 220, 300, "owner"),
            "human_decisions": ("Generic", approval_id, "Approved", "owner", 300, 1, digest, scope,
                                json.dumps({"reviewedContent": reviewed})),
            "protected_route_dispatches": (approval_id,),
            "actors": ("owner", "human"),
            "protected_attempt_routes": ("remote", proof.digest_json(["session", [["session", 4, ["pin", 2]]]])),
            "session_context_epochs": ("session", 2, 1, "ProviderChange", 8, 215, json.dumps(artifact)),
            "operations": ("owner-reply", "workspace.reply", json.dumps({
                "sessionId": "session", "userEntryId": "user-entry", "creatorId": "owner",
            })),
            "transcript_chunks": ("session", "user-entry", "UserMessage"),
        }.items():
            connection.execute("INSERT INTO " + table + " VALUES (" + ",".join("?" for _ in values) + ")", values)
        store = {"store_id": "mixed-store", "restore_epoch": 0}
        disclosure = proof.read_disclosure(connection, approval_id, {"remote": remote}, store)
        self.assertNotIn(endpoint, json.dumps(disclosure))
        self.assertNotIn("private-context", json.dumps(disclosure))
        connection.execute("UPDATE actors SET kind = 'agent' WHERE id = 'owner'")
        with self.assertRaisesRegex(ValueError, "consumed disclosure"):
            proof.read_disclosure(connection, approval_id, {"remote": remote}, store)
        connection.execute("UPDATE actors SET kind = 'human' WHERE id = 'owner'")
        connection.execute("UPDATE operations SET payload_json = json_set(payload_json, '$.creatorId', 'different-human')")
        with self.assertRaisesRegex(ValueError, "did not own the workspace reply"):
            proof.read_disclosure(connection, approval_id, {"remote": remote}, store)
        connection.execute("UPDATE operations SET payload_json = json_set(payload_json, '$.creatorId', 'owner')")
        with self.assertRaisesRegex(ValueError, "exact dispatched session"):
            proof.read_disclosure(connection, approval_id, {"remote": {**remote, "sourceContextSha256": "1" * 64}}, store)
        connection.execute("UPDATE session_context_epochs SET reason = 'Compaction'")
        with self.assertRaisesRegex(ValueError, "exact provider context transition"):
            proof.read_disclosure(connection, approval_id, {"remote": remote}, store)
        connection.execute("UPDATE session_context_epochs SET reason = 'ProviderChange'")
        first = {**remote, "ownerReply": {**remote["ownerReply"], "completed": 0}}
        final = {**remote, "attempt_id": "final", "request_id": "final-request", "created_at": 505, "finishedAtMs": 580}
        connection.execute("INSERT INTO protected_attempt_routes SELECT 'final', lineage_sha256 FROM protected_attempt_routes")
        multiple = proof.read_disclosure(connection, approval_id, {"remote": first, "final": final}, store)
        self.assertEqual(multiple["remoteAttemptIds"], ["remote", "final"])
        bad_final = {**final, "ownerReply": {**final["ownerReply"], "user_entry_id": "other-message"}}
        with self.assertRaisesRegex(ValueError, "dispatch fence"):
            proof.read_disclosure(connection, approval_id, {"remote": first, "final": bad_final}, store)
        with self.assertRaisesRegex(ValueError, "durable workspace reply"):
            proof.read_disclosure(connection, approval_id, {"remote": first, "final": {**final, "created_at": 499}}, store)
        with self.assertRaisesRegex(ValueError, "dispatch fence"):
            proof.read_disclosure(connection, approval_id, {"remote": {**first, "state": "Admitted"}, "final": final}, store)
        connection.execute("DELETE FROM protected_route_dispatches")
        with self.assertRaisesRegex(ValueError, "consumed disclosure"):
            proof.read_disclosure(connection, approval_id, {"remote": remote}, store)

        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            trace = root / "responder.jsonl"
            witnessed = {"model": remote["provider_model_id"], "request": 1}
            records = [
                ("start", 80, {"protectedRouting": True, "manifestSha256": "b" * 64,
                               "endpointSha256": hashlib.sha256(endpoint.encode()).hexdigest()}),
                ("chat_request_received", 310, {}), ("admitted", 311, witnessed),
                ("terminal", 390, {**witnessed, "promptTokens": 12, "completionTokens": 2}),
                ("closed", 391, {**witnessed, "outcome": "completed"}), ("stop", 600, {}),
            ]

            def verify(records, grant=disclosure, windows=None, result=remote):
                trace.write_text("".join(json.dumps({"event": name, "sequence": index, "unixNs": ms * 1_000_000,
                                                     "monotonicNs": index, **fields}) + "\n"
                                         for index, (name, ms, fields) in enumerate(records, 1)), encoding="utf-8")
                witness = {"approvalId": approval_id, "responderTrace": {"file": trace.name, "sha256": proof.sha256(trace)}}
                return proof.verify_mixed({"disclosure": grant, "attempts": windows or {"remote": remote}},
                                          {"local": local, "remote": result}, witness, root)

            self.assertEqual(verify(records)["authorizedRemoteRequests"], 1)
            with self.assertRaisesRegex(ValueError, "before approval"):
                verify([records[0], ("chat_request_received", 299, {}), *records[2:]])
            with self.assertRaisesRegex(ValueError, "exactly one remote request"):
                verify([records[0], ("chat_request_received", 299, {}), *records[1:]])
            second = [(event, ms + 205 if event != "terminal" and event != "closed" else ms + 170,
                       {**fields, "request": 2} if fields else fields) for event, ms, fields in records[1:-1]]
            late_close = ("closed", 530, records[-2][2])
            self.assertEqual(verify([*records[:-2], *second[:2], late_close, *second[2:], records[-1]], multiple,
                                    {"remote": first, "final": final}, final)["authorizedRemoteRequests"], 2)
            with self.assertRaisesRegex(ValueError, "distinct settled attempts"):
                verify(records, {**multiple, "remoteAttemptIds": ["final", "final"]}, {"final": final}, final)

    def test_protected_responder_counts_refusals_and_reports_synthetic_usage(self):
        trace = io.StringIO()
        args = SimpleNamespace(port=0, protected_routing_trace=True, hold_timeout=1, release_file=None, chunk_delay_ms=0)
        with Fixture(args, {"fixture": ("hello", " world")}, {"fixture": "synthetic"}, trace) as server:
            thread = threading.Thread(target=server.serve_forever)
            thread.start()
            try:
                client = http.client.HTTPConnection("127.0.0.1", server.server_port, timeout=10)
                try:
                    request = json.dumps({"model": "fixture", "stream": True, "messages": [{"content": "private"}]})
                    client.request("POST", "/wrong", request)
                    response = client.getresponse()
                    self.assertEqual(response.status, 404)
                    response.read()
                    client.request("POST", "/v1/chat/completions", request)
                    response = client.getresponse()
                    self.assertEqual(response.status, 200)
                    lines = response.read().decode("utf-8").split("\n\n")
                    terminal = json.loads(lines[-3].removeprefix("data: "))
                    self.assertEqual(terminal["usage"], {"prompt_tokens": 12, "completion_tokens": 2, "total_tokens": 14})
                finally:
                    client.close()
            finally:
                server.shutdown()
                thread.join()
        rows = [json.loads(line) for line in trace.getvalue().splitlines()]
        self.assertEqual(sum(row["event"] == "chat_request_received" for row in rows), 2)
        [terminal] = [row for row in rows if row["event"] == "terminal"]
        self.assertEqual((terminal["promptTokens"], terminal["completionTokens"]), (12, 2))
        self.assertNotIn("private", trace.getvalue())

    def test_snapshot_repair_requires_missing_owned_pin_and_new_native_publication(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            spec = proof.case_plan("mlx")
            spec["snapshotCatalogSha256"] = proof.sha256(proof.CATALOG_PATH)
            snapshot = next(case["snapshot"] for case in spec["cases"] if case["id"] == "qwen4-q4")
            identity = snapshot["identity"]
            catalogue = proof.load(proof.CATALOG_PATH)
            catalogue_row = next(row for row in catalogue["snapshots"] if row["identity"] == identity)
            artifact = catalogue["artifacts"][catalogue_row["artifact"]]
            local = {"catalog_model_id": identity, "endpoint_profile": "EmbeddedLocal", "classification": "LocalFree",
                     "state": "Settled", "local_quiescent": 1, "priced_micro_usd": 0, "toolCalls": []}
            failed = {**local, "attempt_id": "failed", "boot": "first", "created_at": 100, "finishedAtMs": 200,
                      "outcome": "Failed", "faults": ["Unavailable:LocalSnapshotUnreadable"]}
            completed = {**local, "attempt_id": "recovered", "boot": "second", "created_at": 300, "finishedAtMs": 400,
                         "outcome": "Completed", "usageObservation": "embedded-local-final", "renderedPromptTokens": 16,
                         "usage": {"output_tokens": 8}}
            pin = {"enabled": 1, "publication": 4, "pinSha256": "c" * 64,
                   "manifestSha256": snapshot["manifest_sha256"], "artifactRevision": snapshot["revision"]}
            captured = {"kind": "DW-472InstalledProfile", "planSha256": PLAN_SHA, "desktopSha256": DESKTOP_SHA,
                        "storeId": "offline", "attempts": {"failed": failed},
                        "boots": [{"id": "first", "stopped_at": 215, "shutdown_state": "Clean"}],
                        "snapshotStates": {identity: {**pin, "state": "missing"}}}
            missing = {"generationStartedMs": 130, "disturbedMs": 180, "disturbedFileSha256": artifact["files"][0][2],
                       "missingProfile": written(root, "missing.json", captured)}
            restored = {"restoredMs": 230, "verifiedSnapshot": written(root, "restored.json", {
                "kind": "DW-472Snapshot", "case": "qwen4-q4", "planSha256": PLAN_SHA, "snapshot": identity,
                "artifactRevision": snapshot["revision"], "catalogSha256": spec["snapshotCatalogSha256"],
                "verifiedBytes": snapshot["total_bytes"], "fileCount": len(artifact["files"]), "verifiedAtMs": 250,
            })}
            ready = {"storeId": "offline", "snapshotStates": {identity: {**pin, "state": "ready", "publication": 5}}}
            attempts = {"snapshotUnreadable": failed, "afterRepair": completed}
            receipt = proof.verify_snapshot_repair(ready, attempts, missing, restored, spec, root, PLAN_SHA, DESKTOP_SHA)
            self.assertEqual((receipt["missingPublication"], receipt["readyPublication"]), (4, 5))
            ready["snapshotStates"][identity]["pinSha256"] = "d" * 64
            with self.assertRaisesRegex(ValueError, "same pin"):
                proof.verify_snapshot_repair(ready, attempts, missing, restored, spec, root, PLAN_SHA, DESKTOP_SHA)


if __name__ == "__main__":
    unittest.main()
