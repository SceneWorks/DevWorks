"""Regression cases for the offline Claude Code account observation."""

import unittest

from probe_claude_code_macos import login_observation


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


if __name__ == "__main__":
    unittest.main()
