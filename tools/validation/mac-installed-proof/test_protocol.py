from concurrent.futures import ThreadPoolExecutor
import io
import json
from pathlib import Path
import plistlib
import select
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import patch

import campaign as c
import native


class Protocol(unittest.TestCase):
    def test_provisioned_ax_helper_binds_reviewed_bytes_and_signature(self):
        with (tempfile.TemporaryDirectory(dir=c.HERE) as temporary,
              patch.object(native.c, "AX", c.HERE / "ax"), patch.object(native.c, "AX_BUNDLE", None),
              patch.object(native, "AX_HELPER_IDENTIFIER", "com.sceneworks.devworks.qualification.ax.protocol-test")):
            root = Path(temporary)
            self.assertEqual(native.bind_ax_helper(root)["executableSha256"], c.digest(c.AX))
            runner = root / "hosts" / c.active_host() / "runner"
            runner.mkdir(parents=True)
            runner.chmod(0o775)
            self.assertIsNone(native.bind_ax_helper(root)["cdHash"])
            runner.chmod(0o700)
            folder = runner / "devworks-qualification"
            app = folder / "DevWorks Qualification Helper.app"
            executable = app / "Contents/MacOS" / native.AX_HELPER_EXECUTABLE
            executable.parent.mkdir(parents=True)
            with self.assertRaises(FileNotFoundError):
                native.bind_ax_helper(root)

            info = app / "Contents/Info.plist"
            metadata = {"CFBundleIdentifier": native.AX_HELPER_IDENTIFIER,
                        "CFBundleExecutable": native.AX_HELPER_EXECUTABLE, "CFBundlePackageType": "APPL"}
            info.write_bytes(plistlib.dumps(metadata))
            shutil.copy2(c.HERE / "ax", executable)

            def sign():
                subprocess.run(["/usr/bin/codesign", "--force", "--sign", "-", app],
                               check=True, capture_output=True)
                signature = subprocess.run(["/usr/bin/codesign", "-d", "--verbose=4", app],
                                           check=True, text=True, capture_output=True).stderr
                return next(line.split("=")[1] for line in signature.splitlines() if line.startswith("CDHash="))

            code_hash = sign()
            receipt = {"schemaVersion": 1, "sourceSha256": c.digest(c.HERE / "ax.swift"),
                       "executableSha256": c.digest(executable), "cdHash": code_hash}
            receipt_path = folder / "helper-receipt.json"
            receipt_path.write_text(json.dumps(receipt))
            self.assertEqual(native.bind_ax_helper(root)["cdHash"], receipt["cdHash"])
            self.assertEqual(native.c.AX, executable)
            self.assertEqual(native.c.AX_BUNDLE, app)
            with ThreadPoolExecutor(max_workers=2) as executor:
                replies = list(executor.map(lambda _: json.loads(native.c.ax_output("trust")), range(2)))
            for reply in replies:
                self.assertIsInstance(reply["trusted"], bool)
                self.assertEqual(reply["uid"], reply["consoleUid"])

            original_info = info.read_bytes()
            info.write_bytes(b'<?xml version="1.0"?><plist><dict></plist>')
            with self.assertRaisesRegex(ValueError, "invalid AX helper property list"):
                native.bind_ax_helper(root)
            info.write_bytes(original_info)

            mode = runner.stat().st_mode
            try:
                runner.chmod(0o777)
                with self.assertRaisesRegex(ValueError, "physical and protected"):
                    native.bind_ax_helper(root)
            finally:
                runner.chmod(mode)

            subprocess.run(["/bin/chmod", "+a", "everyone allow add_file", root], check=True)
            try:
                with self.assertRaisesRegex(ValueError, "no extended ACL"):
                    native.bind_ax_helper(root)
            finally:
                subprocess.run(["/bin/chmod", "-a#", "0", root], check=True)

            receipt_path.unlink()
            receipt_path.symlink_to(folder / "missing-receipt.json")
            with self.assertRaises(FileNotFoundError):
                native.bind_ax_helper(root)
            receipt_path.unlink()
            receipt_path.write_text(json.dumps({**receipt, "sourceSha256": "0" * 64}))
            with self.assertRaisesRegex(ValueError, "source custody"):
                native.bind_ax_helper(root)

            receipt_path.write_text(json.dumps(receipt))
            shutil.copy2(c.HERE / "ax_fixture", executable)
            with self.assertRaisesRegex(ValueError, "helper executable"):
                native.bind_ax_helper(root)

            new_hash = sign()
            self.assertNotEqual(new_hash, receipt["cdHash"])
            receipt_path.write_text(json.dumps({**receipt, "executableSha256": c.digest(executable)}))
            with self.assertRaisesRegex(ValueError, "code signature"):
                native.bind_ax_helper(root)

            metadata["CFBundleIdentifier"] = "com.example.other"
            info.write_bytes(plistlib.dumps(metadata))
            sign()
            with self.assertRaisesRegex(ValueError, "bundle identity"):
                native.bind_ax_helper(root)

    def test_ax_app_failure_does_not_retry_or_fall_back(self):
        with (patch.object(c, "AX_BUNDLE", c.HERE / "fixture.app"),
              patch.object(c, "AX_LAUNCH_UNCERTAIN", False),
              patch.object(c, "owned", return_value=c.HERE), patch.object(c, "run") as launch):
            with self.assertRaisesRegex(ValueError, "without a response"):
                c.ax_output("trust")
            launch.assert_called_once()
            launch.reset_mock()
            launch.side_effect = subprocess.TimeoutExpired("/usr/bin/open", 12)
            with self.assertRaisesRegex(c.AXOutcomeUnknown, "outcome is unknown"):
                c.ax_output("trust")
            with self.assertRaisesRegex(c.AXOutcomeUnknown, "prior AX app action"):
                c.ax_output("close", "999")
            launch.assert_called_once()

            def exited_before_wait(*args, **_kwargs):
                args[args.index("--stdout") + 1].write_text('{"trusted":true}')
                raise subprocess.CalledProcessError(
                    1, args, stderr="Unable to block on applications (initial call to kevent() failed: No such process)")

            launch.reset_mock()
            launch.side_effect = exited_before_wait
            with patch.object(c, "AX_LAUNCH_UNCERTAIN", False):
                self.assertEqual(json.loads(c.ax_output("trust")), {"trusted": True})
            launch.assert_called_once()

    def test_preview_stops_on_an_unknown_ax_action(self):
        process = SimpleNamespace(poll=lambda: None)
        with patch.object(c, "ax", side_effect=c.AXOutcomeUnknown("unknown outcome")) as invoke:
            with self.assertRaises(c.AXOutcomeUnknown):
                c.watch_preview(999, process, None, {"seconds": 2}, 0)
            invoke.assert_called_once()

    def test_preview_excludes_samples_outside_the_owner_attempt(self):
        anchor = c.hashlib.sha256(b"Streaming response").hexdigest()

        def tree(text_hash):
            return [{"path": [0, 0], "labelSha256s": [anchor]},
                    {"path": [0, 1], "labelSha256s": [text_hash]}]

        candidate = {"attempt_id": "final", "created_at": 30, "finishedMs": 50}
        snapshots = [tree("earlier"), tree("visible-first"), tree("visible-second"), tree("crossing-end")]
        with (patch.object(c, "ax", side_effect=snapshots),
              patch.object(c, "finished_attempts", side_effect=[[], [], [], [candidate]]),
              patch.object(c, "now", side_effect=[12, 13, 32, 33, 34, 35, 49, 51]),
              patch.object(c.time, "sleep")):
            result = c.watch_preview(999, SimpleNamespace(poll=lambda: None), None, {"seconds": 2}, 0)
        self.assertEqual([sample["atMs"] for sample in result["previewSamples"]["stream"]], [33, 35])

    def test_ax_admission_requires_trusted_helper_on_current_console(self):
        with tempfile.TemporaryDirectory(dir=c.HERE) as temporary, patch.object(native, "bind_ax_helper"):
            original_output = native.c.output
            for facts in ({"trusted": False, "uid": 501, "consoleUid": 501},
                          {"trusted": True, "uid": 501, "consoleUid": 502}):
                def output(*command, **kwargs):
                    if command == (native.c.AX, "trust"):
                        return json.dumps(facts)
                    return original_output(*command, **kwargs)

                with self.subTest(facts=facts), patch.object(native.c, "output", side_effect=output):
                    with self.assertRaisesRegex(ValueError, "trusted native AX process"):
                        native.prepared_run(SimpleNamespace(work=Path(temporary) / "work"))

    def test_ax_helper_change_refused_inside_metal_lease(self):
        with tempfile.TemporaryDirectory(dir=c.HERE) as temporary:
            work = Path(temporary)
            (work / "evidence").mkdir()
            c.write(work / "evidence/runner.json", {"axHelper": {"cdHash": "a" * 40}})
            arguments = ["native.py", "--under-lease", "--mode", "discovery"]
            for name in ("repo", "runtime", "package", "work"):
                arguments += [f"--{name}", temporary]
            with (patch.object(sys, "argv", arguments), patch.object(sys, "stderr", new=io.StringIO()) as stderr,
                  patch.object(native.os, "umask"), patch.object(native.c, "check_lease"),
                  patch.object(native, "bind_ax_helper", return_value={"cdHash": "b" * 40}),
                  patch.object(native, "discovery") as discovery):
                self.assertEqual(native.main(), 2)
                self.assertIn("AX helper identity changed", stderr.getvalue())
                discovery.assert_not_called()

    def test_defensive_policies_on_synthetic_same_host_sockets(self):
        self.assertFalse(c.verify_policy("offline")["controls"]["nonLoopback"]["inheritingChildAllowed"])
        self.assertTrue(c.verify_policy("mixed")["controls"]["loopback"]["inheritingChildAllowed"])
        with self.assertRaisesRegex(ValueError, "exact synthetic fixture port"):
            c.policy_text("mixed", 0)

    def test_kernel_observes_exact_sandboxed_root_and_inheriting_child(self):
        self.assertTrue(c.network_positive_control())
        child = "import subprocess,sys; p=subprocess.Popen(sys.argv[1:]); sys.stdin.read(1); p.terminate(); p.wait()"
        blocked = """import errno,socket,sys,time
try:
    with socket.create_connection((sys.argv[1],int(sys.argv[2])),2): print('unexpected',flush=True)
except OSError as fault:
    print('blocked' if fault.errno in (errno.EPERM,errno.EACCES) else 'unexpected',flush=True)
time.sleep(15)
"""
        python = Path(sys.executable).resolve(strict=True)
        with socket.socket() as listener:
            listener.bind((c.local_listener_address(), 0))
            listener.listen(1)
            host, port = listener.getsockname()
            with subprocess.Popen([c.SANDBOX, "-p", c.policy_text("offline"), python, "-I", "-c", child,
                                   python, "-I", "-c", blocked, host, str(port)], stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, text=True, encoding="utf-8") as process:
                try:
                    self.assertTrue(select.select([process.stdout], [], [], 5)[0])
                    self.assertEqual(process.stdout.readline().strip(), "blocked")
                    rows = c.kernel_peers(process.pid, python)
                    self.assertEqual(len(rows), 2)
                    self.assertTrue(all(row["nonLoopbackPeerSockets"] == 0 for row in rows))
                    monitor = c.OfflineObserver(process.pid, python)
                    observation = monitor.finish()
                    self.assertEqual(observation["processIds"], sorted(row["pid"] for row in rows))
                    self.assertEqual(observation["nonLoopbackPeerSamples"], 0)
                    self.assertEqual(observation["samples"], 2)
                finally:
                    process.stdin.close()

    def test_exact_attempt_and_checkout_scratch(self):
        self.assertEqual(c.owned(c.HERE), c.HERE)
        with tempfile.TemporaryDirectory(dir=c.HERE) as work:
            profile = Path(work)
            with sqlite3.connect(profile / "workspace.sqlite") as cx:
                cx.executescript("""
                    CREATE TABLE usage_attempts (attempt_id, session_id, request_id, purpose, endpoint_profile,
                        catalog_model_id, created_at, state, execution_root_id);
                    CREATE TABLE usage_attempt_balances(attempt_id, summary_json);
                    INSERT INTO usage_attempts VALUES ('correct','owner','req','Conversation','EmbeddedLocal','snap',10,'Settled',NULL),
                        ('other','owner','aux','Title','CompatibleChat','wrong',20,'Settled',NULL);
                    INSERT INTO usage_attempt_balances VALUES ('correct','{"outcome":"Completed","finished_at_ms":20}'),
                        ('other','{"outcome":"Completed","finished_at_ms":30}');
                """)
            exact = c.await_attempt(profile, {"purpose": "Conversation", "snapshot": "snap", "seconds": 2}, 0)
            self.assertEqual(exact["attempt_id"], "correct")
            with self.assertRaisesRegex(ValueError, "multiple durable attempts"):
                c.await_attempt(profile, {"outcome": "Completed", "seconds": 2}, 0)

    def test_home_recipe_distinguishes_full_and_short_cases(self):
        with tempfile.TemporaryDirectory(dir=c.HERE) as temporary:
            work = Path(temporary)
            (work / "plan").mkdir()
            (work / "private").mkdir()
            c.write(work / "plan/plan.json", {"cases": [
                {"id": "qwen4-q4", "snapshot": {"identity": "a" * 64},
                 "requiredEfforts": ["Default", "Low", "High", "XHigh"]},
                {"id": "qwen4-q8", "snapshot": {"identity": "b" * 64}, "requiredEfforts": ["High"]},
            ]})
            for case in ("qwen4-q4", "qwen4-q8"):
                c.recipe(SimpleNamespace(work=work, case=case, phase="home", name=case, model_label="synthetic choice",
                                         tool_label="read-only synthetic tool"))
            full = c.read(work / "private/qwen4-q4.json")
            short = c.read(work / "private/qwen4-q8.json")
            self.assertIn({"op": "ensure", "label": "Thinking off", "on": True}, full["steps"])
            self.assertNotIn({"op": "ensure", "label": "Thinking off", "on": True}, short["steps"])
            self.assertEqual(sum(1 for step in full["steps"] if step.get("label") == "Effort"), 4)
            self.assertEqual(sum(1 for step in short["steps"] if step.get("label") == "Effort"), 1)
            self.assertEqual([s["outcome"] for s in full["steps"] if s.get("outcome") == "ToolCallsReady"], ["ToolCallsReady"])
            for step in full["steps"]:
                if step["op"] in ("settle", "preview"):
                    self.assertEqual(step.get("ownerReply", False), step["outcome"] == "Completed")

    def test_home_completion_uses_the_settled_owner_operation(self):
        with tempfile.TemporaryDirectory(dir=c.HERE) as temporary:
            profile = Path(temporary)
            with sqlite3.connect(profile / "workspace.sqlite") as database:
                database.executescript("""
                    CREATE TABLE usage_attempts (attempt_id, session_id, request_id, purpose, endpoint_profile,
                        catalog_model_id, created_at, state, execution_root_id);
                    CREATE TABLE usage_attempt_balances (attempt_id, summary_json);
                    INSERT INTO usage_attempts VALUES
                        ('tool','owner','tool-request','Conversation','EmbeddedLocal','snap',12,'Settled',NULL),
                        ('window','owner','first-request','Conversation','EmbeddedLocal','snap',20,'Settled',NULL),
                        ('final','owner','last-request','Conversation','EmbeddedLocal','snap',30,'Settled',NULL);
                    INSERT INTO usage_attempt_balances VALUES
                        ('tool','{"outcome":"ToolCallsReady","finished_at_ms":15}'),
                        ('window','{"outcome":"Completed","finished_at_ms":29}'),
                        ('final','{"outcome":"Completed","finished_at_ms":45}');
                    CREATE TABLE operations (id, capability, state, created_at, payload_json);
                    CREATE TABLE transcript_chunks (session_id, entry_id, kind, payload_json);
                    INSERT INTO transcript_chunks VALUES
                        ('owner','requested','UserMessage','{"content":[{"kind":"Text","text":"  Synthetic request.  "}]}'),
                        ('owner','unrelated','UserMessage','{"content":[{"kind":"Text","text":"Synthetic request."}]}');
                    INSERT INTO operations VALUES
                        ('old','workspace.reply','ObservedComplete',5,'{"sessionId":"owner","userEntryId":"requested"}'),
                        ('watcher','workspace.reply','ObservedComplete',11,'{"sessionId":"owner","userEntryId":"requested","watcherSource":"synthetic"}'),
                        ('other','workspace.reply','ObservedComplete',12,'{"sessionId":"owner","userEntryId":"unrelated"}'),
                        ('current','workspace.reply','Running',10,'{"sessionId":"owner","userEntryId":"requested"}');
                    CREATE TABLE operation_attempts (operation_id, state, observations_json);
                    INSERT INTO operation_attempts VALUES
                        ('old','ObservedComplete','[{"replySettlement":{"kind":"WorkspaceReplyCompleted","attemptId":"window"}}]'),
                        ('watcher','ObservedComplete','[{"replySettlement":{"kind":"WorkspaceReplyCompleted","attemptId":"window"}}]'),
                        ('other','ObservedComplete','[{"replySettlement":{"kind":"WorkspaceReplyCompleted","attemptId":"window"}}]'),
                        ('current','ObservedComplete','[{"requestId":"first-request"},{"replySettlement":{"kind":"WorkspaceReplyCompleted","attemptId":"final"}}]');
                """)
                row = {"purpose": "Conversation", "snapshot": "snap", "outcome": "Completed",
                       "ownerReply": True, "ownerPrompt": "  Synthetic request.  "}
                self.assertEqual(c.finished_attempts(profile, row, 10), [])
                database.execute("UPDATE operations SET state='ObservedComplete' WHERE id='current'")
            self.assertEqual(c.await_attempt(profile, row, 10)["attempt_id"], "final")
            self.assertEqual(c.await_attempt(profile, {"outcome": "ToolCallsReady"}, 10)["attempt_id"], "tool")
            with sqlite3.connect(profile / "workspace.sqlite") as database:
                database.execute("UPDATE operation_attempts SET observations_json=? WHERE operation_id='current'",
                                 (json.dumps([{"reconciliation": {"evidence": {
                                     "kind": "WorkspaceReplyCompleted", "attemptId": "final"}}}]),))
            self.assertEqual(c.await_attempt(profile, row, 10)["attempt_id"], "final")
            with sqlite3.connect(profile / "workspace.sqlite") as database:
                database.execute("INSERT INTO operations SELECT 'duplicate',capability,'Running',created_at,payload_json "
                                 "FROM operations WHERE id='current'")
            with self.assertRaisesRegex(ValueError, "multiple owner operations"):
                c.await_attempt(profile, row, 10)

    def test_native_ax_press_input_and_close_on_synthetic_app(self):
        trusted = json.loads(c.output(c.AX, "trust"))
        self.assertTrue(trusted["trusted"] and trusted["uid"] == trusted["consoleUid"])
        with tempfile.TemporaryDirectory(dir=c.HERE) as work:
            fixture_input = Path(work) / "text.txt"
            fixture_input.write_text("synthetic test", encoding="utf-8")
            with subprocess.Popen([c.HERE / "ax_fixture"]) as app:
                try:
                    self.assertEqual(c.ax(app.pid, "watch", "AXButton", "Change state")["role"], "AXButton")
                    self.assertTrue(c.ax(app.pid, "input", "AXTextField", "Synthetic text", fixture_input)["valueSha256"])
                    c.ax(app.pid, "press", "AXButton", "Change state")
                    self.assertEqual(c.ax(app.pid, "watch", "AXStaticText", "Confirmed")["role"], "AXStaticText")
                    c.ax(app.pid, "close")
                    self.assertEqual(app.wait(timeout=6), 0)
                finally:
                    # This cleanup can only target the synthetic fixture constructed here.
                    if app.poll() is None:
                        app.terminate()

    def test_runner_configuration_has_exact_source_pin_and_owner_permissions(self):
        package = {"source": "a" * 40, "runtime": {"commit": "b" * 40}}
        with tempfile.TemporaryDirectory(dir=c.HERE) as temporary:
            root = Path(temporary)
            config_dir = root / "hosts/fixture-host/runner/reviewed"
            config_dir.mkdir(parents=True)
            input_path = config_dir / "session.json"
            c.write(input_path, {"scope": "offline", "steps": []})
            path = config_dir / "campaign.json"
            config = {"kind": "DW-592MLXCampaign", "schemaVersion": 1,
                      "source": package["source"], "runtimeCommit": package["runtime"]["commit"],
                      "files": [{"file": input_path.name, "sha256": c.digest(input_path)}],
                      "steps": [{"op": "session", "mode": "offline"}]}
            c.write(path, config)
            with patch.dict(native.os.environ, {native.CONFIG_ENV: str(config_dir)}), \
                    patch.object(native.c, "active_host", return_value="fixture-host"):
                _, _, files = native.load_configuration(package, root)
                self.assertEqual(files, [input_path])
                with self.assertRaisesRegex(ValueError, "different native package"):
                    native.load_configuration({**package, "source": "c" * 40}, root)
                input_path.write_text("tampered", encoding="utf-8")
                with self.assertRaisesRegex(ValueError, "checksum"):
                    native.load_configuration(package, root)
                config_dir.chmod(0o777)
                with self.assertRaisesRegex(ValueError, "group/other writes"):
                    native.load_configuration(package, root)

    def test_consumed_approval_is_bound_to_captured_compatible_chat_attempt(self):
        with tempfile.TemporaryDirectory(dir=c.HERE) as temporary:
            work = Path(temporary)
            (work / "mixed-profile").mkdir()
            with c.closing(sqlite3.connect(work / "mixed-profile/workspace.sqlite")) as cx:
                cx.executescript("""
                    CREATE TABLE protected_route_dispatches (approval_id);
                    CREATE TABLE decision_approvals (id,state,operation_kind,payload_json);
                    CREATE TABLE usage_attempts (request_id, endpoint_profile, attempt_id);
                    INSERT INTO decision_approvals VALUES ('approved','Approved','router.disclose_context',
                        '{"reviewed":{"intent":{"request":"remote-request"}}}');
                    INSERT INTO usage_attempts VALUES ('remote-request','CompatibleChat','approved-window'),
                        ('remote-final-request','CompatibleChat','remote'),
                        ('local-request','EmbeddedLocal','local');
                    INSERT INTO protected_route_dispatches VALUES ('approved');
                """)
            def add_windows(_database, selected):
                if "remote" in selected:
                    selected["approved-window"] = {}

            capture = SimpleNamespace(read_attempt=lambda _database, _attempt: {}, mixed_reply_attempts=add_windows)
            with patch.object(native.c, "verifier", return_value=capture):
                self.assertEqual(native.approval_for_attempts(work, c.HERE, ["local", "remote"]), "approved")
                with self.assertRaisesRegex(ValueError, "no unique consumed native approval"):
                    native.approval_for_attempts(work, c.HERE, ["local"])

    def test_prelaunch_source_gate_preserves_weightless_discovery(self):
        package = {"source": "a" * 40}
        with patch.object(native.subprocess, "run", return_value=SimpleNamespace(returncode=1)) as run:
            native.admit_source(c.HERE, package, "discovery")
            run.assert_not_called()
            with self.assertRaisesRegex(ValueError, "discovery-only.*Home JSON reply"):
                native.admit_source(c.HERE, package, "campaign")
        with patch.object(native.subprocess, "run", side_effect=[SimpleNamespace(returncode=0),
                                                               SimpleNamespace(returncode=1)]):
            with self.assertRaisesRegex(ValueError, "protected owner routing"):
                native.admit_source(c.HERE, package, "campaign")

    def test_public_projection_drops_raw_fields_even_for_failed_campaign(self):
        with tempfile.TemporaryDirectory(dir=c.HERE) as temporary:
            work = Path(temporary)
            private = work / "evidence"
            private.mkdir()
            source, runtime, checksum = "a" * 40, {"commit": "b" * 40, "tag": "runtime-2026.12.1"}, "c" * 64
            c.write(private / "runner.json", {"kind": "DW-592MLXRunner", "mode": "campaign", "source": source,
                "privateData": "raw runner values", "runtime": {**runtime, "privateData": "raw runtime value"},
                "packageReceiptSha256": checksum, "windowAuthority": {"trusted": True, "uid": 501, "consoleUid": 501,
                    "architecture": "arm64", "unifiedMemoryBytes": 137438953472, "privateData": "raw hostname"},
                "volume": {"solidState": True, "filesystem": "APFS", "freeBytes": 1, "volumePath": "raw path"}})
            cases = {name: {"state": "unverified", "reason": "raw witness error", "extra": "raw data", "remoteUrl": "raw url"}
                     for name in native.CASE_IDS}
            cases["owner-mixed-route"] = {"state": "verified", "mixed": {
                "responderTraceSha256": checksum, "preApprovalRemoteRequests": 0, "authorizedRemoteRequests": 2,
                "remoteAttemptIds": ["raw first ID", "raw final ID"],
            }}
            c.write(private / "receipt.json", {"kind": "DW-472Receipt", "schemaVersion": 1, "passed": False, "platform": "mlx",
                "source": source, "runtime": runtime, "packageReceiptSha256": checksum, "planSha256": "d" * 64,
                "cases": cases, "privateData": "raw receipt data"})
            c.write(private / "unreferenced.json", {"privateData": "raw prompt and secret"})
            report = native.public_projection("campaign", work, 2)
            self.assertFalse(report["passed"])
            self.assertEqual(report["cases"]["owner-mixed-route"], {"state": "verified", "responderTraceSha256": checksum,
                "preApprovalRemoteRequests": 0, "authorizedRemoteRequests": 2})
            self.assertEqual(report["cases"]["qwen4-q4"], {"state": "unverified"})
            self.assertNotIn("raw", json.dumps(report))

    def test_offlinewitness_checks_each_actual_attempt_interval(self):
        with tempfile.TemporaryDirectory(dir=c.HERE) as temporary:
            work = Path(temporary)
            evidence = work / "evidence"
            evidence.mkdir()
            plan, desktop, source = "a" * 64, "b" * 64, "c" * 40
            c.write(work / "campaign.json", {"planSha256": plan, "desktopSha256": desktop, "source": source})
            snapshot = {"kind": "DW-472InstalledProfile", "desktopSha256": desktop, "planSha256": plan, "attempts": {
                "turn": {"processId": 123, "created_at": 110, "finishedAtMs": 150}}}
            c.write(evidence / "profile.json", snapshot)
            journal = [{"kind": "session", "mode": "offline", "source": source, "planSha256": plan, "pid": 123, "atMs": 90,
                        "egressControl": {"installedPolicySha256": c.digest(c.POLICIES["offline"]),
                            "kernelLoopbackPositiveControl": True, "controls": {"nonLoopback": {
                                "unrestrictedAllowed": True, "inheritingChildAllowed": False}}}},
                       {"kind": "offline-observer", "rootPid": 123, "processIds": [123, 321], "startedMs": 100,
                        "endedMs": 160, "atMs": 161, "maxGapMs": 40, "samples": 4, "nonLoopbackPeerSamples": 0,
                        "failedSamples": 0}, {"kind": "exit", "atMs": 180, "cleanExit": True}]
            path = evidence / "boot.jsonl"
            case = {"profile": "profile.json", "attempts": {"stream": "turn"}}
            path.write_text("\n".join(map(json.dumps, journal)), encoding="utf-8")
            result = native.offline_observation(work, "qwen4-q4", case, ["boot"])
            self.assertEqual(c.read(evidence / result)["processIds"], [123, 321])
            journal[1]["endedMs"] = 149
            path.write_text("\n".join(map(json.dumps, journal)), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "every actual attempt interval"):
                native.offline_observation(work, "qwen4-q8", case, ["boot"])


if __name__ == "__main__":
    unittest.main()
