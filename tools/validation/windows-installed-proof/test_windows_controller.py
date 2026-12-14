import json
import os
from pathlib import Path
import runpy
import sqlite3
import tempfile
import threading
import time
import unittest
from urllib.request import ProxyHandler, build_opener
from unittest.mock import patch

controller = runpy.run_path(Path(__file__).with_name("windows-controller.py"))
PACKAGE_SOURCE = "331f44b2dc31cf806ceb35acf4b8386af2ec8109"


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


class WindowsCampaignSafety(unittest.TestCase):
    safety = controller["SAFETY"]

    def test_model_selection_requires_the_verified_official_case(self):
        select = controller["verified_model_selector"]
        step = {"action": "selectModel", "case": "qwen4-q4", "timeoutSeconds": 10}
        self.assertEqual(select(step, {"qwen4-q4"}), {"name": "Qwen/Qwen4-35B-A3B Q4 (candle)", "type": "Button"})
        for bad in ({**step, "case": []}, {**step, "case": "remote"}, {**step, "selector": {"name": "other"}}):
            with self.assertRaisesRegex(ValueError, "verified official model"):
                select(bad, {"qwen4-q4", "remote"})
        with self.assertRaisesRegex(ValueError, "verified official model"):
            select(step, {"qwen4-q8"})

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

    def test_firewall_rule_must_cover_ipv4_and_ipv6_except_loopback(self):
        addresses = ["0.0.0.0-126.255.255.255", "128.0.0.0/1",
                     "::/128", "::2-ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"]
        self.safety["verify_addresses"](addresses)
        for incomplete in (addresses[:-1], addresses + ["127.0.0.1"], ["Any"], ["0.0.0.0/0", "::/0"]):
            with self.assertRaises(ValueError):
                self.safety["verify_addresses"](incomplete)

    def test_audit_demands_both_controls_and_no_non_loopback_permit(self):
        block = {"id": 5157, "address": self.safety["NEGATIVE_HOST"], "port": self.safety["NEGATIVE_PORT"]}
        allow = {"id": 5156, "address": "127.0.0.1", "port": 45678}
        for controls in ([block], [allow], [{**block, "port": 2}, allow], [block, {**allow, "port": 1}]):
            self.assertFalse(self.safety["verify_audit"](controls, 45678))
        self.assertTrue(self.safety["verify_audit"]([block, allow], 45678))
        with self.assertRaises(ValueError):
            self.safety["verify_audit"]([block, allow, {"id": 5156, "address": "203.0.113.2", "port": 443}], 45678)

    def test_positive_control_serves_only_local_synthetic_model_metadata(self):
        with self.safety["control_responder"]() as (port, hit):
            opener = build_opener(ProxyHandler({}))
            with opener.open(f"http://127.0.0.1:{port}/v1/models", timeout=3) as response:
                self.assertEqual(json.load(response)["data"][0]["id"], "dw472-egress-control")
            self.assertTrue(hit.wait(timeout=3))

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
                        (attempt_id, session_id, catalog_model_id, endpoint_profile, state, created_at, pricing_snapshot_json);
                    CREATE TABLE usage_attempt_balances (attempt_id, local_quiescent, summary_json);
                    INSERT INTO operations VALUES
                        ('reply','workspace.reply','Dispatching',50,'{"sessionId":"home","userEntryId":"intended"}'),
                        ('watcher','workspace.reply','ObservedComplete',52,'{"sessionId":"home","userEntryId":"watch","watcherSource":"watch"}'),
                        ('another','workspace.reply','ObservedComplete',53,'{"sessionId":"home","userEntryId":"other"}');
                    INSERT INTO transcript_chunks VALUES
                        ('home','intended','UserMessage','{"content":[{"kind":"Text","text":"  Synthetic prompt.  "}]}'),
                        ('home','watch','UserMessage','{"content":[{"kind":"Text","text":"  Synthetic prompt.  "}]}'),
                        ('home','other','UserMessage','{"content":[{"kind":"Text","text":"Synthetic prompt."}]}');
                    INSERT INTO usage_attempts VALUES
                        ('intermediate','home','snap','EmbeddedLocal','Settled',51,'{"host_process":{"pid":44}}'),
                        ('final','home','snap','EmbeddedLocal','Settled',55,'{"host_process":{"pid":44}}');
                    INSERT INTO usage_attempt_balances VALUES
                        ('intermediate',1,'{"outcome":"Completed"}'),('final',1,'{"outcome":"Completed"}');
                """)
                database.execute("INSERT INTO operation_attempts VALUES ('reply','ObservedComplete',?)",
                                 (json.dumps([{"requestId":"intermediate"}, {"replySettlement":settlement}]),))
                unrelated = json.dumps([{"replySettlement": {"kind": "WorkspaceReplyCompleted",
                                                               "attemptId": "intermediate"}}])
                database.executemany("INSERT INTO operation_attempts VALUES (?,'ObservedComplete',?)",
                                     [("watcher", unrelated), ("another", unrelated)])
            find = controller["settled_local_reply"]
            prompt = "  Synthetic prompt.  "
            self.assertIsNone(find(profile, 50, "snap", 44, prompt))
            with sqlite3.connect(path) as database:
                database.execute("UPDATE operations SET state='ObservedComplete' WHERE id='reply'")
            self.assertEqual(find(profile, 50, "snap", 44, prompt), "final")
            self.assertIsNone(find(profile, 51, "snap", 44, prompt))
            self.assertIsNone(find(profile, 50, "other-snap", 44, prompt))
            self.assertIsNone(find(profile, 50, "snap", 45, prompt))
            with sqlite3.connect(path) as database:
                database.execute("UPDATE operation_attempts SET observations_json=? WHERE operation_id='reply'",
                                 (json.dumps([{"reconciliation":{"evidence":settlement}}]),))
            self.assertEqual(find(profile, 50, "snap", 44, prompt), "final")
            with sqlite3.connect(path) as database:
                database.execute("UPDATE usage_attempt_balances SET local_quiescent=0 WHERE attempt_id='final'")
            self.assertIsNone(find(profile, 50, "snap", 44, prompt))


class WindowsAuditWitness(unittest.TestCase):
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
