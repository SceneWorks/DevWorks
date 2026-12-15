import base64
import hashlib
import json
import os
from pathlib import Path
import runpy
import sqlite3
import subprocess
import tempfile
import threading
import time
import unittest
from contextlib import closing, nullcontext
from types import SimpleNamespace
from urllib.request import ProxyHandler, build_opener
from unittest.mock import Mock, call, patch

controller = runpy.run_path(Path(__file__).with_name("windows-controller.py"))
evidence_assembler = runpy.run_path(Path(__file__).with_name("windows-evidence.py"))
PACKAGE_SOURCE = "331f44b2dc31cf806ceb35acf4b8386af2ec8109"


class WindowsMixedEvidence(unittest.TestCase):
    def test_mixed_profile_preserves_only_captured_opaque_attempt_references(self):
        plan_sha, desktop_sha = "a" * 64, "b" * 64
        chain = ["attempt-remote-first", "attempt-remote-last"]
        profile = dict(kind="DW-472InstalledProfile", planSha256=plan_sha, desktopSha256=desktop_sha,
                       storeId="store", disclosure=None, boots=[], snapshotStates={},
                       attempts={attempt: {"attempt_id": attempt} for attempt in chain})
        nonopaque_id = "raw session text"
        profile["attempts"][nonopaque_id] = {"attempt_id": nonopaque_id}
        with tempfile.TemporaryDirectory() as temporary:
            source = Path(temporary).resolve()
            destination = source / "seal-input"
            destination.mkdir()
            name = "mixed-profile.json"
            path = source / name
            make_reference = evidence_assembler["make_reference"]
            for disclosure, allowed in (
                (None, True),
                ({"approvalId": "approval", "attemptId": chain[0], "remoteAttemptIds": chain}, True),
                ({"remoteAttemptIds": chain, "rawSessionText": "private"}, False),
                ({"remoteAttemptIds": [chain[0], {"rawSessionText": "private"}]}, False),
                ({"remoteAttemptIds": [chain[0], "attempt-missing"]}, False),
                ({"remoteAttemptIds": [chain[0], nonopaque_id]}, False),
                ({"remoteAttemptIds": [chain[0], chain[0]]}, False),
                ({"remoteAttemptIds": chain[0]}, False),
            ):
                with self.subTest(disclosure=disclosure):
                    profile["disclosure"] = disclosure
                    path.write_text(json.dumps(profile), encoding="utf-8")
                    if allowed:
                        value, reference = make_reference(source, destination, name, profile["kind"], plan_sha, desktop_sha)
                        self.assertEqual(value["disclosure"], disclosure)
                        self.assertEqual((destination / reference["file"]).read_bytes(), path.read_bytes())
                        (destination / name).unlink()
                    else:
                        with self.assertRaisesRegex(ValueError, "redacted"):
                            make_reference(source, destination, name, profile["kind"], plan_sha, desktop_sha)
                        self.assertFalse((destination / name).exists())


class WindowsInstalledDiscovery(unittest.TestCase):
    def test_discovery_enters_only_read_only_navigation(self):
        with patch.dict(os.environ, {"DEV_HOST_ROOT": str(Path(__file__).parent)}):
            config = controller["discovery_config"](PACKAGE_SOURCE)
        self.assertEqual(config["mode"], "discovery")
        self.assertEqual(config["steps"][0], {"op": "prepare"})
        self.assertEqual(config["steps"][-1], {"op": "close"})
        ui = [step for step in config["steps"] if step["op"] == "ui"]
        self.assertEqual([step["selector"]["name"] for step in ui if step["action"] == "invoke"],
                         ["Settings", "Models settings", "Chat"])
        self.assertEqual({step["action"] for step in ui}, {"inventory", "wait", "invoke"})

    def test_current_native_package_cannot_start_learned_campaign(self):
        root = Path(__file__).resolve().parents[3]
        gates = controller["gates"](root, PACKAGE_SOURCE)
        self.assertEqual(gates, {"nativeJsonReply": False, "nativeThinkingOff": False,
                                 "durableProtectedRouting": False})

    def test_only_loopback_is_allowed_in_the_protected_fixture(self):
        regex = controller["LOOPBACK"]
        self.assertTrue(regex.fullmatch("http://127.0.0.1:48888/v1"))
        self.assertFalse(regex.fullmatch("http://127.0.0.1.example:48888/v1"))
        self.assertFalse(regex.fullmatch("https://127.0.0.1:48888/v1"))


class WindowsPreviewEvidence(unittest.TestCase):
    def setUp(self):
        self.case = {"id": "qwen4-q4", "scope": "full", "snapshot": {"identity": "offline-q4"}}
        self.attempt = {"attempt_id": "owner-terminal", "created_at": 100, "finishedAtMs": 200, "processId": 433,
                        "boot": "test-boot", "endpoint_profile": "EmbeddedLocal", "catalog_model_id": "offline-q4", "purpose": "Conversation",
                        "state": "Settled", "outcome": "Completed", "ownerReply": {"completed": 1}}

    def sample(self, begun, ended, answer, reason, **changes):
        return {"timeMs": begun, "sampleEndedMs": ended, "processId": 433, "streaming": ["1.2"],
                "reasoning": ["1.3"], "streamingTextSha256": answer * 64, "reasoningTextSha256": reason * 64,
                **changes}

    def witness(self, samples):
        return controller["native_preview_witnesses"](samples, self.attempt, self.case, "a" * 64, "b" * 64)

    @unittest.skipUnless(os.name == "nt", "Windows UI Automation types")
    def test_formatted_preview_uses_content_after_whitespace_rows(self):
        script = r"""
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient,UIAutomationTypes
$ProcessId = 44
$T = [Windows.Automation.TreeScope]
$tokens = $null
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile($env:DW643_UIA_FIXTURE,[ref]$tokens,[ref]$errors)
if ($errors.Count) { throw 'Unable to parse the installed UI Automation controller fixture.' }
foreach ($name in @('GetFormattedAnswerLabels', 'GetPreviewTextHash')) {
    $function = $ast.Find({param($node)
        $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -ceq $name
    }, $true)
    if (!$function) { throw 'Expected the controller preview function.' }
    . ([ScriptBlock]::Create($function.Extent.Text))
}

function TextRow($index, $name, $type, $offscreen=$false) {
    [pscustomobject]@{ Index=$index; Current=[pscustomobject]@{
        Name=$name; ProcessId=44; IsOffscreen=$offscreen; ControlType=$type
    } }
}
$text = [Windows.Automation.ControlType]::Text
$walker = [pscustomobject]@{
    Parent=TextRow -1 '' ([Windows.Automation.ControlType]::Pane)
    Nodes=@(
        (TextRow 0 'Streaming response' $text),
        (TextRow 1 "`n" $text),
        (TextRow 2 'First synthetic room' $text),
        (TextRow 3 'Second synthetic room' $text $true),
        (TextRow 4 'Message the workspace coordinator' ([Windows.Automation.ControlType]::Edit))
    )
}
$walker | Add-Member ScriptMethod GetParent { param($row) $this.Parent }
$walker | Add-Member ScriptMethod GetNextSibling { param($row) $this.Nodes[$row.Index + 1] }
$digest = [Security.Cryptography.SHA256]::Create()
try {
    $answer = GetPreviewTextHash $walker.Nodes[0] $null $walker $digest
    $expected = [BitConverter]::ToString($digest.ComputeHash(
        [Text.Encoding]::UTF8.GetBytes("First synthetic room`nSecond synthetic room"))).Replace('-', '').ToLowerInvariant()
    if ($answer -cne $expected) { throw 'The formatted answer must hash only its confirmed content.' }
    $walker.Nodes[2].Current.Name = ' '
    $walker.Nodes[3].Current.Name = "`n"
    if (GetPreviewTextHash $walker.Nodes[0] $null $walker $digest) { throw 'An empty answer cannot count.' }
    $walker.Nodes[0].Current.Name = 'Reasoning'
    if (GetPreviewTextHash $walker.Nodes[0] $null $walker $digest) { throw 'Blank reasoning cannot count.' }
} finally { $digest.Dispose() }
"""
        ui_script = Path(__file__).with_name("windows-uia.ps1")
        subprocess.run(["powershell.exe", "-NoProfile", "-NonInteractive", "-EncodedCommand",
                        base64.b64encode(script.encode("utf-16-le")).decode("ascii")],
                       env={**os.environ, "DW643_UIA_FIXTURE": str(ui_script)}, check=True, timeout=20)

    def test_binds_separate_preview_states_to_the_whole_sample_interval(self):
        observes = [
            self.sample(99, 105, "1", "1"),
            self.sample(110, 115, "a", "c"),
            self.sample(120, 126, "a", "c", labelSetHash="an unrelated update"),
            self.sample(130, 134, "2", "2", processId=721),
            self.sample(140, 150, "3", "3", streaming=["1.9", "1.10"]),
            self.sample(160, 163, "b", "d"),
            self.sample(190, 201, "4", "4"),
        ]
        receipts = self.witness(observes)
        stream, reasoning = (receipts[name] for name in ("stream", "reasoning"))
        self.assertEqual((stream["attemptId"], stream["previewUpdates"], reasoning["reasoningPreviewUpdates"]),
                         ("owner-terminal", 2, 2))
        self.assertEqual((stream["firstPreviewMs"], stream["finalMs"]), (110, 200))
        self.assertTrue(reasoning["separateFromAnswer"])
        self.assertNotIn("an unrelated update", json.dumps(receipts))
        checker = runpy.run_path(Path(__file__).resolve().parents[1] / "installed_local_proof.py")["check_witnesses"]
        checker(self.case, {}, {"stream": self.attempt}, receipts, "a" * 64, "b" * 64)

    def test_requires_multiple_answer_contents_and_independent_reasoning(self):
        first = self.sample(110, 115, "a", "", reasoning=[])
        alias = self.sample(120, 123, "b", "c", reasoning=["1.2"])
        with self.assertRaisesRegex(ValueError, "separately observed"):
            self.witness([first, alias])
        self.case["scope"] = "short"
        self.assertEqual(set(self.witness([first, alias])), {"stream"})
        with self.assertRaisesRegex(ValueError, "separately observed"):
            self.witness([first, self.sample(135, 140, "a", "d", labelSetHash="changed elsewhere")])

    def test_reasoning_only_frame_counts_and_swapping_anchor_cannot_count(self):
        reasoning = self.sample(110, 115, "", "c", streaming=[])
        first = self.sample(130, 135, "a", "", reasoning=[])
        second = self.sample(150, 155, "b", "", reasoning=[])
        self.assertEqual(self.witness([reasoning, first, second])["reasoning"]["reasoningPreviewUpdates"], 1)
        with self.assertRaisesRegex(ValueError, "changed accessible identities"):
            self.witness([reasoning, first, {**second, "streaming": ["1.9"]}])

    def test_stopped_profile_excludes_concurrent_conversation_attempts(self):
        with tempfile.TemporaryDirectory() as temporary:
            profile = Path(temporary).resolve()
            with sqlite3.connect(profile / "workspace.sqlite") as database:
                database.executescript("""
                    CREATE TABLE operation_attempts (id TEXT, boot_id TEXT);
                    CREATE TABLE usage_attempts (attempt_id TEXT, purpose TEXT, state TEXT, created_at INTEGER);
                    CREATE TABLE usage_attempt_balances (attempt_id TEXT, summary_json TEXT);
                    INSERT INTO operation_attempts VALUES ('owner-terminal','test-boot'), ('previous','test-boot'),
                        ('earlier-interrupted','old-boot'), ('not-dispatched','test-boot');
                    INSERT INTO usage_attempts VALUES ('owner-terminal','Conversation','Settled',100),
                        ('previous','Conversation','Settled',75), ('earlier-interrupted','Conversation','UnknownTail',80),
                        ('not-dispatched','Conversation','CancelledBeforeDispatch',110);
                    INSERT INTO usage_attempt_balances VALUES ('previous','{"finished_at_ms": 100}');
                """)
                exclusive = controller["require_exclusive_preview"]
                exclusive(profile, self.attempt)
                database.execute("UPDATE usage_attempt_balances SET summary_json = '{\"finished_at_ms\": 101}'")
            with self.assertRaisesRegex(ValueError, "another live conversation"):
                exclusive(profile, self.attempt)


class WindowsPositionedWork(unittest.TestCase):
    def test_completed_work_capacity_requires_exact_durable_local_attempt(self):
        find = controller["completed_work_attempt"]
        with tempfile.TemporaryDirectory() as temporary:
            profile = Path(temporary).resolve()
            path = profile / "workspace.sqlite"
            with sqlite3.connect(path) as database:
                database.executescript("""
                    CREATE TABLE projects (id TEXT, title TEXT);
                    CREATE TABLE work_items (id TEXT, project_id TEXT, title TEXT, parent_feature_id TEXT);
                    CREATE TABLE executions (id TEXT, root_id TEXT, boot_id TEXT, phase TEXT, purpose TEXT,
                        outcome TEXT, created_at INTEGER);
                    CREATE TABLE usage_attempts (attempt_id TEXT, execution_root_id TEXT, execution_id TEXT, created_at INTEGER);
                    INSERT INTO projects VALUES ('project', 'Synthetic project'), ('other', 'Other project');
                    INSERT INTO work_items VALUES ('root', 'project', 'Synthetic issue', NULL),
                        ('foreign', 'other', 'Synthetic issue', NULL);
                    INSERT INTO executions VALUES ('run', 'root', 'boot', 'Running', 'Implementation', NULL, 51),
                        ('old', 'root', 'boot', 'Stopped', 'Implementation', 'Completed', 49),
                        ('foreign-run', 'foreign', 'boot', 'Stopped', 'Implementation', 'Completed', 51);
                    INSERT INTO usage_attempts VALUES ('exact', 'root', 'run', 52), ('stale', 'root', 'run', 49),
                        ('foreign', 'foreign', 'foreign-run', 52);
                """)
            evidence = dict(attempt_id="exact", catalog_model_id="snap", endpoint_profile="EmbeddedLocal",
                            boot="boot", processId=44, renderedPromptTokens=8192, effectiveOutputReservationTokens=8192,
                            state="Settled", outcome="Completed", purpose="Conversation", coordinatorPurpose="Implementation",
                            classification="LocalFree", priced_micro_usd=0, local_quiescent=1, unknown_tail=0,
                            usageObservation="embedded-local-final", usage={"output_tokens": 9})
            reader = Mock(return_value=evidence)
            args = (profile, "Synthetic project", "Synthetic issue", "snap", 44, 50, 16384, reader)
            self.assertIsNone(find(*args))
            reader.assert_not_called()
            with sqlite3.connect(path) as database:
                database.execute("UPDATE executions SET phase='Stopped',outcome='Completed' WHERE id='run'")
            self.assertEqual(find(*args), "exact")
            self.assertEqual([invocation.args[1] for invocation in reader.call_args_list], ["exact"])
            for changes, message in (
                ({"processId": 45}, "unexpected route, boot or process"),
                ({"endpoint_profile": "Remote"}, "unexpected route, boot or process"),
                ({"boot": "old-boot"}, "unexpected route, boot or process"),
                ({"local_quiescent": 0}, "lacks the required measured local capacity"),
                ({"coordinatorPurpose": "Planning"}, "lacks the required measured local capacity"),
                ({"renderedPromptTokens": 8191}, "lacks the required measured local capacity"),
            ):
                with self.subTest(changes=changes):
                    reader.return_value = evidence | changes
                    with self.assertRaisesRegex(ValueError, message):
                        find(*args)
            with sqlite3.connect(path) as database:
                database.execute("INSERT INTO usage_attempts VALUES ('later', 'root', 'run', 53)")
            reader.side_effect = (evidence, evidence | {"attempt_id": "later", "catalog_model_id": "other-snapshot"})
            with self.assertRaisesRegex(ValueError, "unexpected route, boot or process"):
                find(*args)

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.profile = Path(temporary.name).resolve()
        self.database = sqlite3.connect(self.profile / "workspace.sqlite")
        self.addCleanup(self.database.close)
        self.database.executescript("""
                    CREATE TABLE projects (id TEXT, title TEXT);
            CREATE TABLE work_items (id TEXT, title TEXT, project_id TEXT, parent_feature_id TEXT);
            CREATE TABLE operations (id TEXT, capability TEXT, root_id TEXT, created_at INTEGER,
                state TEXT, payload_json TEXT);
            CREATE TABLE operation_attempts (id TEXT, boot_id TEXT, operation_id TEXT,
                state TEXT, observations_json TEXT);
            CREATE TABLE usage_attempts (attempt_id TEXT, created_at INTEGER, session_id TEXT,
                catalog_model_id TEXT, endpoint_profile TEXT, connection_id TEXT, purpose TEXT,
                state TEXT, role TEXT, execution_root_id TEXT, pricing_snapshot_json TEXT, execution_id TEXT, request_id TEXT);
            CREATE TABLE usage_attempt_balances (attempt_id TEXT, local_quiescent INTEGER,
                unknown_tail INTEGER, summary_json TEXT);
            CREATE TABLE executions (id TEXT, root_id TEXT, phase TEXT, outcome TEXT, stop_cause TEXT,
                stop_requested_at INTEGER, stop_acknowledged_at INTEGER, stopped_at INTEGER);
            INSERT INTO projects VALUES ('project','Installed qualification');
            INSERT INTO work_items VALUES ('target','Synthetic Stop','project',NULL),
                ('other','Different card','project',NULL);
            INSERT INTO executions VALUES ('selected-execution','target','Running',NULL,NULL,NULL,NULL,NULL),
                ('other-execution','other','Running',NULL,NULL,NULL,NULL,NULL);
            INSERT INTO operations (id,capability,state,payload_json)
                VALUES ('workspace-owner','workspace.reply','ObservedComplete','{}');
        """)

    def add_attempt(self, identifier, *, created=110, session="selected", model="official", boot="exact-boot",
                    state="Dispatched", role="IssueCoordinator", root="target", outcome=None, finished=None,
                    pid=433, epoch=1):
        self.database.execute("INSERT INTO operation_attempts VALUES (?,?,NULL,NULL,'[]')", (identifier, boot))
        execution = {"target": "selected-execution", "other": "other-execution"}.get(root)
        self.database.execute("INSERT INTO usage_attempts VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)", (
            identifier, created, session, model, "EmbeddedLocal", "embedded-local", "Conversation", state,
            role, root, json.dumps({"host_process": {"pid": pid}, "context_epoch": epoch}), execution, f"request-{identifier}",
        ))
        if outcome is not None:
            self.database.execute("INSERT INTO usage_attempt_balances VALUES (?,?,?,?)", (
                identifier, 1, 0, json.dumps({"outcome": outcome, "finished_at_ms": finished}),
            ))
        self.database.commit()

    def owner_dispatches(self, *related):
        entries = [{"requestId": f"request-{name}"} for name in related]
        entries.append({"replySettlement": {"kind": "WorkspaceReplyCompleted", "attemptId": "owner"}})
        self.database.execute("DELETE FROM operation_attempts WHERE id='workspace-owner-attempt'")
        self.database.execute("INSERT INTO operation_attempts VALUES (?,?,?,?,?)", (
            "workspace-owner-attempt", "exact-boot", "workspace-owner", "ObservedComplete", json.dumps(entries),
        ))
        self.database.commit()

    def test_serial_tool_uses_only_the_bounded_local_owner_session_and_epoch(self):
        self.add_attempt("owner", created=200, state="Settled", role="WorkspaceCoordinator", root=None)
        for name, options in (
            ("early", {"created": 90}), ("other-session", {"session": "separate"}),
            ("other-model", {"model": "different"}), ("other-boot", {"boot": "historical"}),
            ("other-epoch", {"epoch": 2}), ("previous-owner-unrelated", {}), ("actual-tool", {}),
        ):
            self.add_attempt(name, state="Settled", role="WorkspaceCoordinator", root=None,
                             outcome="ToolCallsReady", finished=180, **options)
        tool = controller["serial_tool_attempt"]
        self.owner_dispatches("early", "other-session", "other-model", "other-boot", "other-epoch", "actual-tool")
        self.assertEqual(tool(self.profile, "owner", 100), "actual-tool")
        self.add_attempt("ambiguous", state="Settled", role="WorkspaceCoordinator", root=None,
                         outcome="ToolCallsReady", finished=190)
        self.owner_dispatches("actual-tool", "ambiguous")
        with self.assertRaisesRegex(ValueError, "one serial native tool attempt"):
            tool(self.profile, "owner", 100)

    def work(self, **options):
        return controller["work_stop_state"](self.profile, "Installed qualification", "Synthetic Stop",
                                             "official", 433, 100, **options)

    def test_work_stop_position_and_durable_release_match_one_root(self):
        self.add_attempt("not-started", state="CancelledBeforeDispatch")
        self.add_attempt("different-card", root="other")
        self.assertIsNone(self.work())
        self.add_attempt("positioned")
        attempt = self.work()
        self.assertEqual(attempt, {"attemptId": "positioned", "workRoot": "target", "executionId": "selected-execution"})
        self.assertIsNone(self.work(attempt=attempt, pressed=125))
        self.database.execute("UPDATE usage_attempts SET state = 'Settled' WHERE attempt_id = 'positioned'")
        self.database.execute("INSERT INTO usage_attempt_balances VALUES (?,?,?,?)", (
            "positioned", 1, 0, json.dumps({"outcome": "Cancelled", "finished_at_ms": 190}),
        ))
        self.database.execute("""
            UPDATE executions SET phase='Stopped',outcome='Cancelled',stop_cause='Stop',
                stop_requested_at=130,stop_acknowledged_at=190,stopped_at=190 WHERE id='selected-execution'
        """)
        self.database.execute("INSERT INTO operations VALUES (?,?,?,?,?,?)", (
            "unconfirmed-stop", "runs.stop", "target", 130, "IntentRecorded", '{"cause":"Stop","executionId":"selected-execution"}',
        ))
        self.database.execute("INSERT INTO operations VALUES (?,?,?,?,?,?)", (
            "archive", "runs.stop", "target", 130, "ObservedComplete", '{"cause":"Archive","executionId":"selected-execution"}',
        ))
        self.database.commit()
        self.assertIsNone(self.work(attempt=attempt, pressed=125))
        self.database.execute("INSERT INTO operations VALUES (?,?,?,?,?,?)", (
            "exact-stop", "runs.stop", "target", 130, "ObservedComplete", '{"cause":"Stop","executionId":"selected-execution"}',
        ))
        self.database.commit()
        stopped = self.work(attempt=attempt, pressed=125)
        self.assertEqual(stopped["stopOperationId"], "exact-stop")
        self.assertTrue(stopped["localQuiescent"])

    def test_rejects_a_stale_or_competing_dispatched_attempt(self):
        self.add_attempt("stale", created=90)
        with self.assertRaisesRegex(ValueError, "expected native route"):
            self.work()
        self.add_attempt("current")
        with self.assertRaisesRegex(ValueError, "multiple dispatched requests"):
            self.work()

    def test_handoff_never_commits_after_the_rooted_attempt_changes(self):
        ready = self.profile / "ready"
        commit = self.profile / "commit"
        invocation = self.profile / "invocation.json"
        ready.touch()
        process = Mock()
        process.poll.return_value = None
        position = controller["commit_positioned_work_stop"]
        with self.assertRaisesRegex(ValueError, "request changed before Stop"):
            position(process, ready, commit, lambda: False, 433, invocation)
        self.assertFalse(commit.exists())
        self.assertFalse(invocation.exists())
        process.terminate.assert_called_once()

    def test_handoff_records_the_native_invocation_before_accepting_confirmation(self):
        ready = self.profile / "ready"
        commit = self.profile / "commit"
        invocation = self.profile / "invocation.json"
        ready.touch()
        process = Mock()
        process.poll.side_effect = (None, 0)
        process.returncode = 0
        position = controller["commit_positioned_work_stop"]

        def invoked(timeout):
            self.assertEqual(timeout, 12)
            self.assertTrue(commit.is_file())
            self.assertEqual(json.loads(invocation.read_text()), {"processId": 433, "requestedMs": 155})
            return '{"action":"positionWorkStop","processId":433}', None

        process.communicate.side_effect = invoked
        with patch.dict(position.__globals__, {"epoch_ms": lambda: 155}):
            self.assertEqual(position(process, ready, commit, lambda: True, 433, invocation), 155)
        process.terminate.assert_not_called()


class WindowsCampaignSafety(unittest.TestCase):
    safety = controller["SAFETY"]

    def test_snapshot_ready_wait_requires_the_exact_durable_enabled_pin(self):
        ready = controller["installed_snapshot_ready"]
        pin = {"identity": "official-model", "manifest_sha256": "a" * 64, "revision": "frozen-revision"}
        with tempfile.TemporaryDirectory() as temporary:
            profile = Path(temporary)
            with sqlite3.connect(profile / "workspace.sqlite") as db:
                db.execute("CREATE TABLE local_snapshots(identity, state, enabled, publication, pin_json)")
            self.assertIsNone(ready(profile, pin))
            fields = json.dumps({"manifestSha256": pin["manifest_sha256"], "artifactRevision": pin["revision"]})
            with sqlite3.connect(profile / "workspace.sqlite") as db:
                db.execute("INSERT INTO local_snapshots VALUES (?,'missing',1,0,?)", (pin["identity"], fields))
            self.assertIsNone(ready(profile, pin))
            with sqlite3.connect(profile / "workspace.sqlite") as db:
                db.execute("UPDATE local_snapshots SET state='ready',enabled=0,publication=1")
            self.assertIsNone(ready(profile, pin))
            with sqlite3.connect(profile / "workspace.sqlite") as db:
                db.execute("UPDATE local_snapshots SET enabled=1")
            self.assertEqual(ready(profile, pin), dict(snapshot=pin["identity"], state="ready", enabled=1,
                                                       publication=1, manifestSha256=pin["manifest_sha256"],
                                                       artifactRevision=pin["revision"]))
            with self.assertRaisesRegex(ValueError, "differs from the frozen pin"):
                ready(profile, {**pin, "revision": "different-revision"})
            with self.assertRaisesRegex(ValueError, "differs from the frozen pin"):
                ready(profile, {**pin, "manifest_sha256": "b" * 64})

    def test_pending_loopback_grant_binds_the_marked_owner_request_and_local_session(self):
        digest = runpy.run_path(Path(__file__).resolve().parents[1] / "installed_local_proof.py")["digest_json"]
        find = controller["pending_loopback_approval"]
        endpoint = "http://127.0.0.1:48567/v1"
        model_id = "drmodel_" + hashlib.sha256(b'["CompatibleChat","connection","scripted-stream-0"]').hexdigest()[:40]
        with tempfile.TemporaryDirectory() as temporary, closing(
                sqlite3.connect(Path(temporary) / "workspace.sqlite")) as database:
            profile = Path(temporary)
            database.executescript("""
                CREATE TABLE router_connections (id, name, profile, endpoint, enabled, healthy, discovered_at, discovered_json);
                CREATE TABLE router_models (id, display_name, endpoint_profile, upstream_model_id, enabled, connection_id, tools);
                CREATE TABLE operations (id, capability, created_at, payload_json);
                CREATE TABLE operation_attempts (operation_id, observations_json);
                CREATE TABLE transcript_chunks (session_id, entry_id, kind, payload_json);
                CREATE TABLE usage_attempts
                    (attempt_id, session_id, catalog_model_id, connection_id, endpoint_profile, state, pricing_snapshot_json);
                CREATE TABLE usage_attempt_balances (attempt_id, local_quiescent, summary_json);
                CREATE TABLE router_pins (session_id, revision, model_id, connection_id, endpoint_profile);
                CREATE TABLE store_meta (singleton, store_id, restore_epoch);
                CREATE TABLE decision_approvals
                    (id, revision, restore_epoch, content_digest, scope_digest, payload_json,
                     operation_kind, state, target_id, created_at);
                INSERT INTO store_meta VALUES (1,'store',0);
                INSERT INTO usage_attempts VALUES ('local','home','snap','local-connection','EmbeddedLocal','Settled',
                    '{"host_process":{"pid":44},"admitted_boot_id":"boot"}');
                INSERT INTO usage_attempt_balances VALUES ('local',1,'{"outcome":"Completed","finished_at_ms":105}');
                INSERT INTO router_pins VALUES ('home',1,'snap','local-connection','EmbeddedLocal');
                INSERT INTO operations VALUES ('reply','workspace.reply',110,'{"sessionId":"home","userEntryId":"owner-entry"}');
                INSERT INTO transcript_chunks VALUES ('home','owner-entry','UserMessage',
                    '{"content":[{"kind":"Text","text":"Synthetic request."}]}');
                INSERT INTO operation_attempts VALUES ('reply','[{"requestId":"marked-request"}]');
            """)
            database.execute("INSERT INTO router_connections VALUES ('connection','DW-F22 Synthetic Preview',"
                             "'CompatibleChat',?,1,1,101,'[{\"id\":\"scripted-stream-0\"}]')", (endpoint,))
            database.execute("INSERT INTO router_models VALUES (?,'scripted-stream-0','CompatibleChat',"
                             "'scripted-stream-0',1,'connection',0)", (model_id,))
            provider = dict(connection="connection", profile="CompatibleChat", endpoint=endpoint, restoreEpoch=0)
            reviewed = dict(session="home", store="store", purpose="Conversation", restoreEpoch=0,
                            destination={"model": model_id, "provider": provider}, intent={"request": "marked-request"},
                            lineage=[{"session": "home", "lastLocalPin": {"model": "snap", "connection": "local-connection"}}])

            def stage(content):
                checksum = digest(content)
                proposal = "disclosure-" + checksum
                database.execute("DELETE FROM decision_approvals")
                database.execute("INSERT INTO decision_approvals VALUES (?,1,0,?,?,?,"
                                 "'router.disclose_context','Pending','home',111)",
                                 (proposal, checksum, digest({"owner": content, "authority": None}),
                                  json.dumps({"binding": content, "reviewed": content})))
                database.commit()
                return proposal

            args = (profile, "local", 109, 44, "Synthetic request.", endpoint, 100, digest)
            stage({**reviewed, "intent": {"request": "different-request"}})
            self.assertIsNone(find(*args))
            stage({**reviewed, "destination": {"model": model_id, "provider": {**provider, "endpoint": endpoint + "/other"}}})
            with self.assertRaisesRegex(ValueError, "exact conversation and verified destination"):
                find(*args)
            proposal = stage(reviewed)
            bound = find(*args)
            pin = controller["installed_conversation_pin"]
            self.assertEqual(pin(profile, "local", 44), ("home", 1, "snap", "local-connection", "EmbeddedLocal"))
            with self.assertRaisesRegex(ValueError, "lacks its installed conversation pin"):
                pin(profile, "local", 45)
            self.assertEqual((bound["approvalId"], bound["sessionId"], bound["ownerId"]), (proposal, "home", "reply"))
            self.assertEqual(set(bound["reviewedSha256s"]), {
                hashlib.sha256(json.dumps(reviewed, ensure_ascii=False, sort_keys=ordered, indent=2).encode()).hexdigest()
                for ordered in (True, False)
            })
            self.assertNotIn(endpoint, json.dumps(bound))
            alias = "dw-f22-paced-preview"
            database.execute("INSERT INTO router_models VALUES (?,'DW-F22 Synthetic Preview Tools',"
                             "'CompatibleChat','scripted-stream-0',1,'connection',1)", (alias,))
            proposal = stage({**reviewed, "destination": {"model": alias, "provider": provider}})
            with self.assertRaisesRegex(ValueError, "exact conversation and verified destination"):
                find(*args)
            with self.assertRaisesRegex(ValueError, "no longer the current verified route"):
                find(*args, expected_tool_route=(alias, "other-connection"))
            self.assertEqual(find(*args, expected_tool_route=(alias, "connection"))["approvalId"], proposal)
            database.execute("UPDATE usage_attempts SET session_id='other-conversation'")
            database.commit()
            with self.assertRaisesRegex(ValueError, "changed conversations"):
                find(*args, expected_tool_route=(alias, "connection"))

    def test_loopback_model_must_match_the_live_connection_and_unique_label(self):
        find = controller["verified_loopback_model"]
        endpoint = "http://127.0.0.1:48567/v1"
        model_id = "drmodel_" + hashlib.sha256(b'["CompatibleChat","connection","scripted-stream-0"]').hexdigest()[:40]
        with tempfile.TemporaryDirectory() as temporary, closing(
                sqlite3.connect(Path(temporary) / "workspace.sqlite")) as database:
            profile = Path(temporary)
            database.executescript("""
                CREATE TABLE router_connections (id, name, profile, endpoint, enabled, healthy, discovered_at, discovered_json);
                CREATE TABLE router_models (id, display_name, endpoint_profile, upstream_model_id, enabled, connection_id,
                    tools DEFAULT 0);
            """)
            database.execute("INSERT INTO router_connections VALUES ('connection','DW-F22 Synthetic Preview',"
                             "'CompatibleChat',?,1,NULL,NULL,NULL)", (endpoint,))
            database.commit()
            self.assertIsNone(find(profile, endpoint, 100))
            database.execute("INSERT INTO router_models VALUES (?,'scripted-stream-0','CompatibleChat',"
                             "'scripted-stream-0',1,'connection',0)", (model_id,))
            database.commit()
            self.assertIsNone(find(profile, endpoint, 100))
            database.execute("UPDATE router_connections SET healthy=1,discovered_at=99,discovered_json=?",
                             ('[{"id":"scripted-stream-0"}]',))
            database.commit()
            self.assertIsNone(find(profile, endpoint, 100))
            database.execute("UPDATE router_connections SET discovered_at=101")
            database.commit()
            self.assertEqual(find(profile, endpoint, 100), {"name": "scripted-stream-0", "type": "Button"})
            with self.assertRaisesRegex(ValueError, "exact approved loopback connection"):
                find(profile, "http://127.0.0.1:49152/v1", 100)
            database.execute("UPDATE router_models SET id='manually-configured'")
            database.commit()
            with self.assertRaisesRegex(ValueError, "canonical discovered catalog row"):
                find(profile, endpoint, 100)
            database.execute("UPDATE router_models SET id=?", (model_id,))
            database.execute("INSERT INTO router_models VALUES ('duplicate','scripted-stream-0','OpenAiResponses',"
                             "'another-model',0,NULL,0)")
            database.commit()
            with self.assertRaisesRegex(ValueError, "exact approved loopback connection"):
                find(profile, endpoint, 100)
            database.execute("DELETE FROM router_models WHERE id='duplicate'")
            database.commit()
            self.assertIsNone(find(profile, endpoint, 100, tool_capable=True))
            database.execute("INSERT INTO router_models VALUES ('dw-f22-paced-preview','DW-F22 Synthetic Preview Tools',"
                             "'CompatibleChat','scripted-stream-0',1,'connection',1)")
            database.commit()
            self.assertEqual(find(profile, endpoint, 100, tool_capable=True),
                             {"name": "DW-F22 Synthetic Preview Tools", "type": "Button"})
            for field, valid, invalid in (("tools", 1, 0), ("connection_id", "connection", "other"), ("enabled", 1, 0),
                                          ("upstream_model_id", "scripted-stream-0", "other-model"),
                                          ("display_name", "DW-F22 Synthetic Preview Tools", "Other label")):
                with self.subTest(field=field):
                    database.execute(f"UPDATE router_models SET {field}=? WHERE id='dw-f22-paced-preview'", (invalid,))
                    database.commit()
                    with self.assertRaisesRegex(ValueError, "must offer Tools through the exact verified loopback connection"):
                        find(profile, endpoint, 100, tool_capable=True)
                    database.execute(f"UPDATE router_models SET {field}=? WHERE id='dw-f22-paced-preview'", (valid,))
                    database.commit()

    def test_observer_stop_requires_a_clean_exit(self):
        process = Mock()
        stop = Mock()
        for exit_code, expected in ((0, None), (1, "UI observer exited unsuccessfully")):
            with self.subTest(exit_code=exit_code):
                process.wait.return_value = exit_code
                self.assertEqual(controller["stop_ui_observer"](process, stop), expected)
        stop.touch.assert_called_with(exist_ok=True)
        process.kill.assert_not_called()

    def test_stalled_observer_is_killed_and_failure_is_reported(self):
        process = Mock()
        process.poll.return_value = None
        for second_wait, expected in ((1, "UI observer did not stop cleanly"),
                                      (subprocess.TimeoutExpired("observer", 10), "UI observer could not be reaped")):
            with self.subTest(expected=expected):
                process.reset_mock()
                process.wait.side_effect = (subprocess.TimeoutExpired("observer", 20), second_wait)
                self.assertEqual(controller["stop_ui_observer"](process, Mock()), expected)
                process.kill.assert_called_once_with()
                self.assertEqual(process.wait.call_args_list, [call(timeout=20), call(timeout=10)])

    def test_campaign_records_an_observer_stall_with_or_without_a_prior_failure(self):
        inside = controller["inside"]
        for final_step, primary in (({"op": "test-failure"}, "unsupported qualification step: test-failure"),
                                    ({"op": "endObserve", "name": "proof"}, "UI observer did not stop cleanly")):
            with self.subTest(final_step=final_step), tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                stem = "DevWorks CUDA Qualification 123-1"
                desktop = root / stem / "devworks-desktop.exe"
                desktop.parent.mkdir()
                desktop.write_bytes(b"synthetic desktop")
                profile = root / f"{stem} Data"
                evidence = root / "evidence"
                evidence.mkdir()
                config, package, custody = (root / f"{name}.json" for name in ("config", "package", "custody"))
                write, sha256 = controller["write"], controller["sha256"]
                write(package, {"source": PACKAGE_SOURCE, "platform": "cuda", "runtime": {"commit": "runtime"},
                                "desktop": {"sha256": sha256(desktop)}})
                write(config, {"mode": "campaign", "source": PACKAGE_SOURCE, "runtimeCommit": "runtime",
                               "kind": "DW-592WindowsPhase", "schemaVersion": 1, "syntheticCaseOnly": True,
                               "steps": [{"op": "launch"}, {"op": "startObserve", "name": "proof"}, final_step]})
                write(custody, {"kind": "DW-592WindowsCustody", "schemaVersion": 1, "source": PACKAGE_SOURCE,
                                "runtimeCommit": "runtime", "desktopSha256": sha256(desktop),
                                "packageReceiptSha256": sha256(package), "profileName": profile.name,
                                "ownerApproved": True, "firewallRule": "proof-rule",
                                "offlineProbeSteps": [{"op": "ui", "action": "inventory"}]})
                args = SimpleNamespace(mode="campaign", checkout=root, config=config, custody=custody,
                                       package_receipt=package, desktop=desktop, profile=profile,
                                       shortcut=root / f"{stem}.lnk", evidence=evidence, prepared_plan=None)
                process = Mock()
                process.poll.return_value = None
                process.wait.side_effect = (subprocess.TimeoutExpired("observer", 20), 1)
                commands = SimpleNamespace(
                    TimeoutExpired=subprocess.TimeoutExpired,
                    run=Mock(return_value=SimpleNamespace(returncode=0)),
                    check_output=Mock(side_effect=("", "811", "811", '{"processId":811}')),
                    Popen=Mock(return_value=process),
                )
                probe = {"ruleName": "proof-rule", "addresses": [], "record": 1, "markerSha": "test-marker", "processId": 811,
                         "creationMs": 100, "events": []}
                safety = dict(self.safety, verify_addresses=Mock(), verify_audit=Mock(return_value=True),
                              control_responder=Mock(return_value=nullcontext((49991, Mock()))))
                with patch.dict(inside.__globals__, {"platform": SimpleNamespace(system=lambda: "Windows"),
                                                     "subprocess": commands, "SAFETY": safety,
                                                     "gates": Mock(return_value={"ready": True}),
                                                     "git": Mock(side_effect=(PACKAGE_SOURCE, "")),
                                                     "epoch_ms": lambda: 100, "run": Mock(return_value=json.dumps(probe))}):
                    with self.assertRaisesRegex(ValueError, primary):
                        inside(args)
                controller_report = controller["read"](evidence / "desktop-controller.json")
                self.assertFalse(controller_report["completed"])
                self.assertEqual(controller_report["lastStep"], 3)
                self.assertEqual(controller_report["observerFailures"], {"proof": "UI observer did not stop cleanly"})
                process.kill.assert_called_once_with()

    def test_model_selection_requires_the_verified_official_case(self):
        select = controller["verified_model_selector"]
        step = {"action": "selectModel", "case": "qwen4-q4", "timeoutSeconds": 10}
        self.assertEqual(select(step, {"qwen4-q4"}), {"name": "Qwen/Qwen4-35B-A3B Q4 (candle)", "type": "Button"})
        for bad in ({**step, "case": []}, {**step, "case": "remote"}, {**step, "selector": {"name": "other"}}):
            with self.assertRaisesRegex(ValueError, "verified official model"):
                select(bad, {"qwen4-q4", "remote"})
        with self.assertRaisesRegex(ValueError, "verified official model"):
            select(step, {"qwen4-q8"})

    def test_effort_requires_the_verified_model_and_its_declared_choice(self):
        select = controller["verified_effort_choice"]
        cases = [{"id": "qwen4-q4", "requiredEfforts": ["Default", "Low", "High", "XHigh"]},
                 {"id": "qwen4-q8", "requiredEfforts": ["High"]}]
        step = {"action": "selectEffort", "case": "qwen4-q4", "effort": "XHigh"}
        self.assertEqual(select(step, {"qwen4-q4"}, cases), {
            "selector": {"name": "Extra high", "type": "Button"},
            "modelLabel": "Qwen/Qwen4-35B-A3B Q4 (candle)",
        })
        self.assertEqual(select({**step, "case": "qwen4-q8", "effort": "High"}, {"qwen4-q8"}, cases), {
            "selector": {"name": "High", "type": "Button"},
            "modelLabel": "Qwen/Qwen4-35B-A3B Q8 (candle)",
        })
        for bad in ({**step, "case": "qwen4-q8"}, {**step, "effort": "Medium"},
                    {**step, "effort": []}, {**step, "selector": {"name": "other"}}):
            with self.assertRaisesRegex(ValueError, "declared effort"):
                select(bad, {"qwen4-q4", "qwen4-q8"}, cases)
        with self.assertRaisesRegex(ValueError, "verified official model"):
            select(step, {"qwen4-q8"}, cases)

    def test_connection_controls_can_open_only_the_two_synthetic_rows(self):
        row_controls = {name for name in controller["PROBE_BUTTONS"] if name.startswith("Details of ")}
        self.assertEqual(row_controls, {"Details of DW-472 blocked control", "Details of DW-472 loopback control"})
        allows = controller["is_probe_disclosure"]
        step = {"op": "ui", "action": "disclosure", "value": True,
                "selector": {"name": "Details of DW-472 loopback control", "type": "Button"}}
        self.assertTrue(allows(step))
        self.assertTrue(allows({**step, "value": False, "selector": {
            "name": "Details of DW-472 blocked control", "type": "Button"}}))
        for other in ({**step, "value": "true"}, {**step, "selector": None},
                      {**step, "pickerInvoke": "other"},
                      {**step, "selector": {**step["selector"], "includeOffscreen": True}},
                      {**step, "selector": {"name": "Details of another connection", "type": "Button"}}):
            self.assertFalse(allows(other))

    def test_tool_disclosure_is_scoped_to_the_built_in_settings_group(self):
        allows = controller["is_tool_settings_disclosure"]
        step = {"action": "disclosure", "value": True, "selector": {"name": "Built-in tools", "type": "Button"}}
        self.assertTrue(allows(step))
        self.assertFalse(controller["is_probe_disclosure"]({"op": "ui", **step}))
        for bad in ({**step, "value": "true"}, {**step, "value": False}, {**step, "pickerInvoke": "other"},
                    {**step, "selector": {"name": "Reasoning", "type": "Button"}},
                    {**step, "selector": {**step["selector"], "includeOffscreen": True}}):
            self.assertFalse(allows(bad))

    def test_manual_model_disclosure_requires_its_live_fixture(self):
        allows = controller["is_fixture_model_disclosure"]
        step = {"action": "disclosure", "value": True, "selector": {
            "name": "Add a model by hand", "type": "Button", "includeOffscreen": True}}
        fixture = Mock()
        fixture.poll.return_value = None
        self.assertTrue(allows(step, fixture))
        self.assertFalse(allows(step, None))
        for invalid in ({**step, "value": False}, {**step, "pickerInvoke": "other"},
                        {**step, "selector": {**step["selector"], "includeOffscreen": False}},
                        {**step, "selector": {**step["selector"], "name": "Reasoning"}}):
            self.assertFalse(allows(invalid, fixture))
        fixture.poll.return_value = 0
        self.assertFalse(allows(step, fixture))

    def test_live_reasoning_disclosure_requires_the_exact_open_and_running_observer(self):
        find = controller["live_reasoning_observer"]
        verify = controller["require_reasoning_expansion"]
        step = {"action": "disclosure", "value": True, "selector": {"name": "Reasoning", "type": "Button"}}
        process = Mock()
        observers = {"visible": (process, Mock(), 433)}
        process.poll.return_value = None
        self.assertIs(find(step, observers, 433), process)
        self.assertIsNone(find(step, observers, 434))
        for invalid in ({**step, "value": False}, {**step, "value": "true"},
                        {**step, "selector": {"name": "Built-in tools", "type": "Button"}},
                        {**step, "selector": {"name": "Reasoning", "type": "Text"}},
                        {**step, "selector": {**step["selector"], "includeOffscreen": True}}):
            self.assertIsNone(find(invalid, observers, 433))
        self.assertIsNone(find(step, {}, 433))
        confirmed = {"expanded": True, "processId": 433}
        verify(confirmed, 433, process)
        with self.assertRaisesRegex(ValueError, "original observer"):
            verify({"expanded": False, "processId": 433}, 433, process)
        process.poll.return_value = 0
        self.assertIsNone(find(step, observers, 433))
        with self.assertRaisesRegex(ValueError, "original observer"):
            verify(confirmed, 433, process)

    def test_restart_probes_only_use_the_existing_synthetic_connections(self):
        validate = controller["require_restart_probes"]
        probes = controller["restart_probe_steps"]()
        single = [{"op": "launch"}, {"op": "close"}]
        restart = [{"op": "launch"}, {"op": "restart"}, {"op": "close"}]
        validate(single, None)
        validate(restart, probes)
        validate(restart, [{**step, "timeoutSeconds": 12} for step in probes])
        for multiboot in (restart, single + single):
            with self.assertRaisesRegex(ValueError, "requires restartProbeSteps"):
                validate(multiboot, None)
        create_connection = {**probes[4], "selector": {"name": "Add connection", "type": "Button"}}
        change_endpoint = {"op": "ui", "action": "set", "value": "$controlLoopback",
                           "selector": {"name": "New connection endpoint", "type": "Edit"}}
        for creation_step in (create_connection, change_endpoint):
            self.assertTrue(controller["admits_connection_probe"](creation_step))
        other_test = {**probes[4], "selector": {**probes[4]["selector"], "ancestor": {"name": "Another row"}}}
        for invalid in (probes[:-1], *[probes[:4] + [step] + probes[5:] for step in
                                      (create_connection, change_endpoint, other_test)]):
            with self.assertRaisesRegex(ValueError, "both exact existing"):
                validate(restart, invalid)

    def test_restart_proves_fresh_health_results_for_the_original_connection_ids(self):
        loopback, blocked = controller["PROBE_ROWS"]
        original = {loopback: ("loopback-id", "loopback-url", 100, 1),
                    blocked: ("blocked-id", "blocked-url", 101, 0)}
        fresh = {loopback: (*original[loopback][:2], 201, 1),
                 blocked: (*original[blocked][:2], 203, 0)}
        observed = controller["observed_probe_connections"]
        self.assertTrue(observed(fresh, 200, original))
        self.assertFalse(observed(original, 200, original))
        self.assertFalse(observed({loopback: fresh[loopback]}, 200, original))
        self.assertFalse(observed({**fresh, blocked: (*fresh[blocked][:3], 1)}, 200, original))
        with self.assertRaisesRegex(ValueError, "original synthetic connection rows"):
            observed({**fresh, blocked: ("replacement", *fresh[blocked][1:])}, 200, original)

    def test_attachment_choice_only_accepts_the_prepared_image_and_native_picker(self):
        allows = controller["is_attachment_picker_choice"]
        opened = {"action": "invoke", "selector": {"name": "Attach images or files", "type": "Button"}}
        step = {"action": "selectAttachment", "picker": "image", "preparedFile": "authorized-red-square.png"}
        self.assertTrue(allows(step, opened))
        self.assertFalse(allows(step, {**opened, "selector": {"name": "Import folder", "type": "Button"}}))
        for bad in ({**step, "value": "unapproved-image.png"}, {**step, "preparedFile": "../authorized-red-square.png"},
                    {**step, "preparedFile": "other.png"}, {**step, "action": "selectFolder"}):
            self.assertFalse(allows(bad, opened))

    def test_firewall_rule_must_cover_ipv4_and_ipv6_except_loopback(self):
        addresses = ["0.0.0.0-126.255.255.255", "128.0.0.0/1",
                     "::/128", "::2-ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"]
        self.safety["verify_addresses"](addresses)
        for incomplete in (addresses[:-1], addresses + ["127.0.0.1"], ["Any"], ["0.0.0.0/0", "::/0"]):
            with self.assertRaises(ValueError):
                self.safety["verify_addresses"](incomplete)

    def test_audit_demands_both_controls_and_no_non_loopback_permit(self):
        block = {"id": 5157, "address": self.safety["NEGATIVE_HOST"], "port": self.safety["NEGATIVE_PORT"]}
        allow = {"id": 5156, "address": "127.0.0.1", "port": 45678, "sourcePort": 50001, "record": 19, "atMs": 75}
        matching_hit = ((50001, 76),)
        for controls in ([block], [allow], [{**block, "port": 2}, allow], [block, {**allow, "port": 1}]):
            self.assertIsNone(self.safety["verify_audit"](controls, 45678, matching_hit))
        for hits in ((), ((50002, 76),), ((50001, 74),)):
            self.assertIsNone(self.safety["verify_audit"]([block, allow], 45678, hits))
        self.assertEqual(self.safety["verify_audit"]([block, allow], 45678, matching_hit), 19)
        self.assertEqual(self.safety["verify_audit"]([block, allow], 45678, positive_record=19), 19)
        self.assertIsNone(self.safety["verify_audit"]([block, allow], 45678, positive_record=20))
        with self.assertRaises(ValueError):
            self.safety["verify_audit"]([block, allow, {"id": 5156, "address": "203.0.113.2", "port": 443}], 45678)

    def test_positive_control_serves_only_local_synthetic_model_metadata(self):
        with self.safety["control_responder"]() as (port, fresh_hits):
            opener = build_opener(ProxyHandler({}))
            for _ in range(2):
                started = controller["epoch_ms"]()
                self.assertEqual(fresh_hits(started), ())
                with opener.open(f"http://127.0.0.1:{port}/v1/models", timeout=3) as response:
                    self.assertEqual(json.load(response)["data"][0]["id"], "dw472-egress-control")
                [hit] = controller["poll"](lambda: fresh_hits(started), 3, "expected the request peer")
                self.assertGreater(hit[0], 0)
                self.assertGreaterEqual(hit[1], started)
                controller["poll"](lambda: controller["epoch_ms"]() > hit[1], 3, "expected a later boot")

    def test_position_table_selection_rejects_links_and_path_traversal(self):
        with tempfile.TemporaryDirectory() as temp:
            profile = Path(temp).resolve()
            identity = "a" * 64
            member = "ngram-table-00001-of-00003.safetensors"
            model = profile / "model-snapshots" / identity
            model.mkdir(parents=True)
            shard = model / member
            shard.write_bytes(b"synthetic inventory")
            self.assertEqual(self.safety["selected_shard"](profile, identity, member), shard)
            with self.assertRaises(ValueError):
                self.safety["selected_shard"](profile, identity, "../" + member)
            shared = profile / "shared-model"
            os.link(shard, shared)
            with self.assertRaises(ValueError):
                self.safety["selected_shard"](profile, identity, member)
            shard.unlink()
            shard.symlink_to(shared)
            with self.assertRaises(ValueError):
                self.safety["selected_shard"](profile, identity, member)


class WindowsOwnerReply(unittest.TestCase):
    def test_named_fault_binds_to_final_owner_request_and_provider_boot(self):
        missing = "LocalSnapshotUnreadable"
        with tempfile.TemporaryDirectory() as temporary, closing(
                sqlite3.connect(Path(temporary) / "workspace.sqlite")) as database:
            profile = Path(temporary)
            database.executescript("""
                CREATE TABLE operations (id, capability, state, created_at, payload_json);
                CREATE TABLE operation_attempts (operation_id, attempt_no, boot_id, state, observations_json);
                CREATE TABLE transcript_chunks (session_id, entry_id, kind, payload_json);
                CREATE TABLE usage_attempts
                    (attempt_id, request_id, session_id, catalog_model_id, endpoint_profile,
                     purpose, state, created_at, pricing_snapshot_json);
                CREATE TABLE usage_attempt_balances (attempt_id, local_quiescent, unknown_tail, summary_json);
                CREATE TABLE events (aggregate_id, aggregate_kind, kind, payload_json);
                INSERT INTO operations VALUES
                    ('reply','workspace.reply','ObservedComplete',100,'{"sessionId":"home","userEntryId":"message"}');
                INSERT INTO transcript_chunks VALUES
                    ('home','message','UserMessage','{"content":[{"kind":"Text","text":"Synthetic prompt."}]}');
            """)
            unavailable = {"kind": "WorkspaceReplyUnavailable", "detail": "Private failure detail"}
            observations = [{"requestId": "previous"}, {"requestId": "current"},
                            {"replySettlement": unavailable}]
            database.execute("INSERT INTO operation_attempts VALUES ('reply',1,'boot-a','ObservedComplete',?)",
                             (json.dumps(observations),))

            def add_failure(attempt, request, *, pid=44, boot="boot-a", fault=missing, quiescent=1, outcome="Failed"):
                pricing = json.dumps({"host_process": {"pid": pid}, "admitted_boot_id": boot})
                database.execute("INSERT INTO usage_attempts VALUES (?,?,'home','snap','EmbeddedLocal',"
                                 "'Conversation','Settled',105,?)", (attempt, request, pricing))
                database.execute("INSERT INTO usage_attempt_balances VALUES (?,?,0,?)",
                                 (attempt, quiescent, json.dumps({"outcome": outcome})))
                database.execute("INSERT INTO events VALUES (?,'provider_result','ProviderResultRecorded',?)",
                                 (attempt, json.dumps({"attemptId": attempt, "faults": [f"ContextLimit:{fault}"]})))

            add_failure("earlier", "previous")
            add_failure("old-boot", "current", boot="older")
            add_failure("other-process", "current", pid=45)
            add_failure("wrong-fault", "current", fault="LocalGenerationFailed")
            add_failure("unsettled-device", "current", quiescent=0)
            add_failure("different-outcome", "current", outcome="Cancelled")
            database.commit()
            observe = controller["settled_owner_reply"]

            def observed(code=missing, expected=None, snapshot="snap", prompt="Synthetic prompt."):
                return observe(profile, 100, snapshot, 44, prompt, code, expected)

            self.assertIsNone(observed())
            add_failure("positioned", "current")
            database.commit()
            self.assertEqual(observed(expected="positioned"), "positioned")
            self.assertIsNone(observed(code="LocalMemoryUnavailable"))
            self.assertIsNone(observed(snapshot="other-model"))
            self.assertIsNone(observed(prompt="Another prompt."))
            with self.assertRaisesRegex(ValueError, "different attempt than the positioned disturbance"):
                observed(expected="earlier")
            add_failure("competing", "current")
            database.commit()
            with self.assertRaisesRegex(ValueError, "multiple provider failures"):
                observed()

            database.execute("INSERT INTO operation_attempts VALUES ('reply',2,'boot-a','ObservedComplete',?)",
                             (json.dumps([{"requestId": "newer"}, {"replySettlement": {
                                 "kind": "WorkspaceReplyCompleted", "attemptId": "newer-success"}}]),))
            database.commit()
            self.assertIsNone(observed())

    def test_final_owner_attempt_ignores_an_intermediate_window(self):
        with tempfile.TemporaryDirectory() as temporary:
            profile = Path(temporary)
            path = profile / "workspace.sqlite"
            settlement = {"kind": "WorkspaceReplyCompleted", "attemptId": "final"}
            with sqlite3.connect(path) as database:
                database.executescript("""
                    CREATE TABLE operations (id, capability, state, created_at, payload_json);
                    CREATE TABLE operation_attempts (operation_id, state, observations_json);
                    CREATE TABLE transcript_chunks (session_id, entry_id, kind, payload_json);
                    CREATE TABLE usage_attempts
                        (attempt_id, session_id, catalog_model_id, endpoint_profile, state, created_at, pricing_snapshot_json,
                         connection_id);
                    CREATE TABLE usage_attempt_balances (attempt_id, local_quiescent, summary_json);
                    CREATE TABLE decision_approvals (id, state, target_id, decided_at);
                    CREATE TABLE protected_route_dispatches (approval_id);
                    CREATE TABLE store_meta (singleton, store_id, restore_epoch);
                    INSERT INTO store_meta VALUES (1,'store',0);
                    INSERT INTO operations VALUES
                        ('reply','workspace.reply','Dispatching',50,'{"sessionId":"home","userEntryId":"intended"}'),
                        ('watcher','workspace.reply','ObservedComplete',52,'{"sessionId":"home","userEntryId":"watch","watcherSource":"watch"}'),
                        ('another','workspace.reply','ObservedComplete',53,'{"sessionId":"home","userEntryId":"other"}');
                    INSERT INTO transcript_chunks VALUES
                        ('home','intended','UserMessage','{"content":[{"kind":"Text","text":"  Synthetic prompt.  "}]}'),
                        ('home','watch','UserMessage','{"content":[{"kind":"Text","text":"  Synthetic prompt.  "}]}'),
                        ('home','other','UserMessage','{"content":[{"kind":"Text","text":"Synthetic prompt."}]}');
                    INSERT INTO usage_attempts VALUES
                        ('intermediate','home','snap','EmbeddedLocal','Settled',51,'{"host_process":{"pid":44}}','embedded'),
                        ('final','home','snap','EmbeddedLocal','Settled',55,'{"host_process":{"pid":44}}','embedded');
                    INSERT INTO usage_attempt_balances VALUES
                        ('intermediate',1,'{"outcome":"Completed"}'),('final',1,'{"outcome":"Completed"}');
                """)
                database.execute("INSERT INTO operation_attempts VALUES ('reply','ObservedComplete',?)",
                                 (json.dumps([{"requestId":"intermediate"}, {"replySettlement":settlement}]),))
                unrelated = json.dumps([{"replySettlement": {"kind": "WorkspaceReplyUnavailable", "detail": "Other reply"}}])
                database.executemany("INSERT INTO operation_attempts VALUES (?,'ObservedComplete',?)",
                                     [("watcher", unrelated), ("another", unrelated)])
            find = controller["settled_owner_reply"]
            prompt = "  Synthetic prompt.  "
            self.assertIsNone(find(profile, 50, "snap", 44, prompt))
            with sqlite3.connect(path) as database:
                database.execute("UPDATE operations SET state='ObservedComplete' WHERE id='reply'")
            self.assertEqual(find(profile, 50, "snap", 44, prompt), "final")
            self.assertIsNone(find(profile, 51, "snap", 44, prompt))
            self.assertIsNone(find(profile, 50, "other-snap", 44, prompt))
            self.assertIsNone(find(profile, 50, "snap", 45, prompt))
            approval = dict(ownerId="reply", sessionId="home", modelId="remote", connectionId="fixture",
                            approvalId="approval", boot="expected-boot")
            with sqlite3.connect(path) as database:
                database.execute("UPDATE usage_attempts SET endpoint_profile='CompatibleChat', catalog_model_id='remote',"
                                 "connection_id='fixture' WHERE attempt_id='final'")
                database.execute("INSERT INTO decision_approvals VALUES ('approval','Approved','home',54)")
            self.assertIsNone(find(profile, 50, None, 44, prompt, approval=approval))
            with sqlite3.connect(path) as database:
                database.execute("INSERT INTO protected_route_dispatches VALUES ('approval')")
            read_disclosure = Mock(side_effect=ValueError("attempt lacks the matching final disclosure dispatch fence"))
            proof = dict(read_attempt=Mock(return_value={"boot": "expected-boot"}),
                         mixed_reply_attempts=Mock(), read_disclosure=read_disclosure)
            with self.assertRaisesRegex(ValueError, "dispatch fence"):
                find(profile, 50, None, 44, prompt, approval=approval, mixed_proof=proof)
            read_disclosure.side_effect = None
            read_disclosure.return_value = {"remoteAttemptIds": ["final"]}
            self.assertEqual(find(profile, 50, None, 44, prompt, approval=approval, mixed_proof=proof), "final")
            proof["read_attempt"].return_value = {"boot": "old-boot"}
            with self.assertRaisesRegex(ValueError, "must end in this installed boot"):
                find(profile, 50, None, 44, prompt, approval=approval, mixed_proof=proof)
            with self.assertRaisesRegex(ValueError, "not owned by the approved synthetic turn"):
                find(profile, 50, None, 44, prompt, approval={**approval, "sessionId": "other"})
            with sqlite3.connect(path) as database:
                database.execute("UPDATE usage_attempts SET endpoint_profile='EmbeddedLocal', catalog_model_id='snap',"
                                 "connection_id='embedded' WHERE attempt_id='final'")
            with sqlite3.connect(path) as database:
                database.execute("UPDATE operation_attempts SET observations_json=? WHERE operation_id='reply'",
                                 (json.dumps([{"reconciliation":{"evidence":settlement}}]),))
            self.assertEqual(find(profile, 50, "snap", 44, prompt), "final")
            with sqlite3.connect(path) as database:
                database.execute("UPDATE usage_attempt_balances SET local_quiescent=0 WHERE attempt_id='final'")
            self.assertIsNone(find(profile, 50, "snap", 44, prompt))
            unavailable = {"kind": "WorkspaceReplyUnavailable", "detail": "Private failure detail"}
            with sqlite3.connect(path) as database:
                database.execute("UPDATE operation_attempts SET state='Dispatching', observations_json=? WHERE operation_id='reply'",
                                 (json.dumps([{"replySettlement": unavailable}]),))
            self.assertIsNone(find(profile, 50, "snap", 44, prompt))
            for observation in ({"replySettlement": unavailable}, {"reconciliation": {"evidence": unavailable}}):
                with self.subTest(observation=observation), sqlite3.connect(path) as database:
                    database.execute("UPDATE operation_attempts SET state='ObservedComplete', observations_json=? WHERE operation_id='reply'",
                                     (json.dumps([observation]),))
                with self.assertRaisesRegex(ValueError, "^the marked owner reply settled unavailable$"):
                    find(profile, 50, "snap", 44, prompt)


class WindowsAuditWitness(unittest.TestCase):
    @unittest.skipUnless(os.name == "nt", "requires native Windows file sharing")
    def test_exclusive_request_is_pending_until_publisher_closes_on_windows(self):
        witness = Path(__file__).with_name("windows-audit-witness.ps1").resolve()
        check_request = r"""
            $ErrorActionPreference='Stop'
            $env:TEMP=$env:DW_TEST_AUDIT_ROOT
            $env:TMP=$env:DW_TEST_AUDIT_ROOT
            $source=Get-Content -LiteralPath $env:DW_TEST_AUDIT_WITNESS -Raw
            $embedded=[regex]::Match($source, "(?s)Add-Type -TypeDefinition @'\r?\n(.*?)\r?\n'@")
            if(!$embedded.Success){throw 'Protected audit exchange is absent'}
            Add-Type -TypeDefinition $embedded.Groups[1].Value
            $request=Join-Path $env:DW_TEST_AUDIT_ROOT 'request.json'
            $payload='{"kind":"health","sequence":1}'
            $bytes=[Text.Encoding]::UTF8.GetBytes($payload)
            $writer=[IO.File]::Open($request,[IO.FileMode]::CreateNew,[IO.FileAccess]::Write,[IO.FileShare]::None)
            try {
                $writer.Write($bytes,0,$bytes.Length)
                $writer.Flush()
                if($null -ne [DwAuditExchange]::ReadRequest($request)){throw 'An exclusive writer must leave the request pending'}
            } finally {
                $writer.Dispose()
            }
            if([DwAuditExchange]::ReadRequest($request) -cne $payload){throw 'The closed request must be readable in full'}
            [IO.File]::WriteAllBytes($request,[byte[]]@())
            try {
                [void][DwAuditExchange]::ReadRequest($request)
                throw 'The closed empty request was accepted'
            } catch {
                if($_.Exception.InnerException -isnot [IO.IOException]){throw}
            }
            exit 0
        """
        with tempfile.TemporaryDirectory() as temporary:
            env = dict(os.environ, DW_TEST_AUDIT_ROOT=temporary, DW_TEST_AUDIT_WITNESS=str(witness))
            encoded = base64.b64encode(check_request.encode("utf-16-le")).decode("ascii")
            subprocess.run(["powershell.exe", "-NoProfile", "-NonInteractive", "-EncodedCommand", encoded],
                           env=env, check=True, timeout=15)

    @unittest.skipUnless(os.name == "nt", "requires native Windows file sharing")
    def test_open_response_allows_atomic_replacement_on_windows(self):
        open_response = runpy.run_path(Path(__file__).with_name("windows-witness.py"))["open_windows_response"]
        publisher = Path(__file__).with_name("windows-audit-witness.ps1").resolve()
        publish = r"""
            $ErrorActionPreference='Stop'
            $env:TEMP=$env:DW_TEST_AUDIT_ROOT
            $env:TMP=$env:DW_TEST_AUDIT_ROOT
            $source=Get-Content -LiteralPath $env:DW_TEST_AUDIT_PUBLISHER -Raw
            $embedded=[regex]::Match($source, "(?s)Add-Type -TypeDefinition @'\r?\n(.*?)\r?\n'@")
            if(!$embedded.Success){throw 'Protected response publisher is absent'}
            Add-Type -TypeDefinition $embedded.Groups[1].Value
            $response=Join-Path $env:DW_TEST_AUDIT_ROOT 'response.json'
            $pending=Join-Path $env:DW_TEST_AUDIT_ROOT 'pending.json'
            $descriptor=(Get-Acl -LiteralPath $response).GetSecurityDescriptorBinaryForm()
            [DwAuditExchange]::PublishResponse($pending,$response,[Text.Encoding]::UTF8.GetBytes('replacement'),$descriptor)
        """
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            response = root / "response.json"
            response.write_bytes(b"original")
            env = dict(os.environ, DW_TEST_AUDIT_ROOT=str(root), DW_TEST_AUDIT_PUBLISHER=str(publisher))
            with open_response(response) as original:
                subprocess.run(["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", publish],
                               env=env, check=True, timeout=15)
                with open_response(response) as replacement:
                    self.assertEqual(replacement.read(), b"replacement")
                self.assertEqual(original.read(), b"original")

    def test_response_open_denial_is_retried_until_deadline(self):
        witness = runpy.run_path(Path(__file__).with_name("windows-witness.py"))["AuditWitness"]
        response = {"session": "a" * 32, "sequence": 1, "nonce": "b" * 32,
                    "kind": "health", "result": {"record": 17}}
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp).resolve()
            (root / "requests").mkdir()
            (root / "responses").mkdir()
            client = witness({"directory": str(root), "session": response["session"]})
            client.response.write_text(json.dumps(response), encoding="utf-8")
            response_globals = witness.read_response.__globals__
            open_response = response_globals["open_response"]
            for persistent, expired_during_sleep in ((False, False), (True, False), (False, True)):
                with self.subTest(persistent=persistent, expired_during_sleep=expired_during_sleep):
                    attempts = []

                    def deny_open(path):
                        attempts.append(path)
                        if persistent or len(attempts) == 1:
                            raise PermissionError("the audit response is temporarily unavailable")
                        return open_response(path)

                    clock = (1, 2) if expired_during_sleep else (1, 1.1, 2)
                    with (patch.dict(response_globals, {"open_response": deny_open}),
                          patch.object(time, "monotonic", side_effect=clock),
                          patch.object(time, "sleep") as sleep):
                        if persistent or expired_during_sleep:
                            with self.assertRaises(PermissionError):
                                client.read_response(2)
                        else:
                            self.assertEqual(client.read_response(2), response)
                        self.assertEqual(attempts, [client.response] * (1 if expired_during_sleep else 2))
                        sleep.assert_called_once_with(0.1)

    def test_response_must_match_the_exact_request(self):
        witness = runpy.run_path(Path(__file__).with_name("windows-witness.py"))["AuditWitness"]
        for mismatch in (False, True):
            with self.subTest(mismatch=mismatch), tempfile.TemporaryDirectory() as temp:
                root = Path(temp).resolve()
                requests = root / "requests"
                responses = root / "responses"
                requests.mkdir()
                responses.mkdir()
                client = witness({"directory": str(root), "session": "a" * 32})
                result = {"record": 17, "markerPresent": True, "events": []}

                def answer():
                    path = requests / "request.json"
                    deadline = time.monotonic() + 3
                    while not path.exists() and time.monotonic() < deadline:
                        time.sleep(0.01)
                    request = json.loads(path.read_text(encoding="utf-8"))
                    if mismatch:
                        request["nonce"] = "b" * 32
                    pending = responses / "pending.json"
                    pending.write_text(json.dumps({**request, "result": result}), encoding="utf-8")
                    pending.replace(responses / "response.json")

                operator = threading.Thread(target=answer)
                operator.start()
                try:
                    if mismatch:
                        with self.assertRaisesRegex(ValueError, "did not answer this request"):
                            client.request("health", {})
                    else:
                        self.assertEqual(client.request("health", {}), result)
                finally:
                    operator.join()


if __name__ == "__main__":
    unittest.main()
