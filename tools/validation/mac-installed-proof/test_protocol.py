import json
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import patch

import campaign as c
import native


class Protocol(unittest.TestCase):
    def test_defensive_policies_on_synthetic_same_host_sockets(self):
        self.assertFalse(c.verify_policy("offline")["controls"]["nonLoopback"]["inheritingChildAllowed"])
        self.assertTrue(c.verify_policy("mixed")["controls"]["loopback"]["inheritingChildAllowed"])
        with self.assertRaisesRegex(ValueError, "exact synthetic fixture port"):
            c.policy_text("mixed", 0)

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
                    INSERT INTO usage_attempts VALUES ('remote-request','CompatibleChat','remote'),
                        ('local-request','EmbeddedLocal','local');
                    INSERT INTO protected_route_dispatches VALUES ('approved');
                """)
            self.assertEqual(native.approval_for_attempts(work, ["local", "remote"]), "approved")
            with self.assertRaisesRegex(ValueError, "no unique consumed native approval"):
                native.approval_for_attempts(work, ["local"])


if __name__ == "__main__":
    unittest.main()
