import os
from pathlib import Path
import runpy
import unittest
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


if __name__ == "__main__":
    unittest.main()
