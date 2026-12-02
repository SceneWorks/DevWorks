"""Regression cases for the offline Claude Code account observation."""

import hashlib
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from probe_claude_code_macos import (control_observations, initialized_observation,
                                     login_observation, stage_binary)


class LoginObservation(unittest.TestCase):
    def test_native_plan_snapshot_requires_consistent_first_party_metadata(self):
        login = dict(loggedIn=True, apiProvider="firstParty", authMethod="claude.ai",
                     subscriptionType="max")
        self.assertEqual(login_observation(login), "reported_max_login")
        for override in ({"loggedIn": False}, {"loggedIn": "true"}, {"apiProvider": "other"},
                         {"authMethod": "unexpected"}, {"subscriptionType": "free"},
                         {"subscriptionType": None}, {"apiKeySource": False},
                         {"apiKeySource": "apiKeyHelper"}):
            with self.subTest(override=override):
                self.assertEqual(login_observation({**login, **override}), "unknown")

    def test_alternate_credentials_and_unrecognized_values_never_report_a_plan(self):
        for method, expected in (("api_key", "api_key"), ("api_key_helper", "api_key_helper"),
                                 ("third_party", "third_party"),
                                 ("oauth_token", "unverified_oauth_token"),
                                 ("private-value", "unknown")):
            with self.subTest(method=method):
                status = dict(loggedIn=True, authMethod=method, subscriptionType="max",
                              identity="private-value")
                self.assertEqual(login_observation(status), expected)
        self.assertEqual(login_observation({}), "unknown")
        self.assertEqual(login_observation(dict(loggedIn=False, authMethod="none")), "signed_out")


class InitializationObservation(unittest.TestCase):
    def test_only_consistent_native_plan_metadata_reports_a_plan(self):
        account = dict(apiProvider="firstParty", subscriptionType="Claude Ultra")
        self.assertEqual(initialized_observation(account), "reported_ultra_login")
        for supplied, expected in (
            ({"tokenSource": "none"}, "signed_out"),
            ({"tokenSource": "ANTHROPIC_AUTH_TOKEN"}, "gateway_bearer"),
            ({"tokenSource": "apiKeyHelper", "apiKeySource": "apiKeyHelper"}, "api_key_helper"),
            ({"tokenSource": "apiKeyHelper"}, "unknown"),
            ({"apiKeySource": "ANTHROPIC_API_KEY"}, "unknown"),
            ({"tokenSource": "private value"}, "unknown"),
            ({"apiProvider": "gateway"}, "unknown"),
            ({"subscriptionType": None}, "unknown"),
        ):
            with self.subTest(supplied=supplied):
                self.assertEqual(initialized_observation({**account, **supplied}), expected)

    def test_control_exchange_requires_one_success_per_request_and_no_turn_frames(self):
        init = dict(type="control_response", response=dict(
            request_id="initialize", subtype="success",
            response=dict(account=dict(apiProvider="firstParty", tokenSource="none")),
        ))
        interrupt = dict(type="control_response", response=dict(
            request_id="interrupt", subtype="success",
        ))
        self.assertEqual(control_observations(
            "\n".join(map(json.dumps, (init, interrupt))),
            ("initialize", "interrupt"),
        ), "signed_out")

        for invalid in ((init,), (init, init, interrupt), (init, interrupt, {"type": "assistant"}),
                        (init, interrupt, {"type": "rate_limit_event"})):
            with self.subTest(invalid=invalid):
                with self.assertRaises(ValueError):
                    control_observations("\n".join(map(json.dumps, invalid)),
                                         ("initialize", "interrupt"))


class PinnedBinary(unittest.TestCase):
    def test_the_staged_bytes_survive_a_replacement_of_the_installed_path(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            source = directory / "installed"
            source.write_bytes(b"expected binary")
            digest = hashlib.sha256(b"expected binary").hexdigest()
            with patch("probe_claude_code_macos.SHA256", digest):
                binary = stage_binary(source, directory)
            source.write_bytes(b"replacement")
            self.assertEqual(binary.read_bytes(), b"expected binary")
            self.assertEqual(binary.stat().st_mode & 0o777, 0o500)

    def test_the_wrong_release_is_rejected_during_staging(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            source = directory / "installed"
            source.write_bytes(b"wrong release")
            with self.assertRaisesRegex(SystemExit, "No probe was started"):
                stage_binary(source, directory)


if __name__ == "__main__":
    unittest.main()
