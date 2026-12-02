"""Regressions for the Antigravity probe's native process and pipe bounds."""

import select
import subprocess
import sys
import time
import unittest

from probe_antigravity_macos import Client, group_is_live, stop_process


def peer(code):
    return subprocess.Popen([sys.executable, "-c", code], start_new_session=True,
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.DEVNULL)


@unittest.skipUnless(sys.platform == "darwin", "requires macOS process-group tools")
class ProbeLifetime(unittest.TestCase):
    def test_an_unread_stdin_obeys_the_write_deadline(self):
        process = peer("import time; time.sleep(30)")
        client = Client(process)
        try:
            with self.assertRaises(TimeoutError):
                client.send({"large": "x" * 1024 * 1024}, time.monotonic() + 0.2)
        finally:
            client.reader.close()
            process.kill()
            process.communicate(timeout=2)

    def test_cleanup_reaps_a_live_descendant_after_the_helper_exits(self):
        descendant = (
            "import signal, time;"
            "signal.signal(signal.SIGTERM, signal.SIG_IGN);"
            "print('ready', flush=True);"
            "time.sleep(30)"
        )
        process = peer("import os, subprocess, sys;"
                       f"subprocess.Popen([sys.executable, '-c', {descendant!r}]);"
                       "os._exit(0)")
        try:
            self.assertTrue(select.select([process.stdout], [], [], 2)[0])
            self.assertEqual(process.stdout.readline(), b"ready\n")
            deadline = time.monotonic() + 2
            while True:
                state = subprocess.check_output(
                    ["/bin/ps", "-o", "state=", "-p", str(process.pid)], timeout=2).strip()
                if state.startswith(b"Z"):
                    break
                self.assertLess(time.monotonic(), deadline)
                time.sleep(0.02)
            self.assertTrue(group_is_live(process.pid))
        finally:
            stop_process(process)
        self.assertFalse(group_is_live(process.pid))
        self.assertEqual(process.returncode, 0)


if __name__ == "__main__":
    unittest.main()
