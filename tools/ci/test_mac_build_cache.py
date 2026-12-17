#!/usr/bin/env python3
"""Exercise real filesystem decisions in an isolated runner cache."""

import os
from pathlib import Path
import plistlib
import re
import runpy
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "tools" / "ci" / "mac-build-cache.py"


class MacBuildCacheTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.target = self.root / "runner-a" / "target-macos"
        self.target.mkdir(parents=True)
        self.neighbor = self.root / "runner-b" / "target-macos"
        self.neighbor.mkdir(parents=True)
        self.neighbor_artifact = self.neighbor / "keep"
        self.neighbor_artifact.write_text("another runner owns this", encoding="utf-8")
        self.artifact = self.target / "artifact"
        self.artifact.write_bytes(os.urandom(256 * 1024))

    def invoke(self, phase="prepare", target=None, limit=4096, minimum_free=1):
        return subprocess.run(
            [
                sys.executable,
                "-I",
                str(SCRIPT),
                phase,
                str(target or self.target),
                str(limit),
                str(minimum_free),
            ],
            text=True,
            capture_output=True,
            timeout=20,
            check=False,
        )

    def assert_neighbor_retained(self):
        self.assertEqual(
            self.neighbor_artifact.read_text(encoding="utf-8"), "another runner owns this"
        )

    def test_keeps_warm_build_output_and_only_unlinks_external_tmp(self):
        external = self.root / "test-volume"
        external.mkdir()
        (external / "marker").write_text("test volume", encoding="utf-8")
        temporary = self.target / "tmp"
        temporary.symlink_to(external, target_is_directory=True)
        result = self.invoke()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("prepare: retaining the existing cache", result.stdout)
        self.assertIn("removed the previous build's tmp entry", result.stdout)
        self.assertIn("available on volume", result.stdout)
        self.assertTrue(self.artifact.is_file())
        self.assertFalse(temporary.exists())
        self.assertFalse(temporary.is_symlink())
        self.assertTrue((external / "marker").is_file())
        self.assert_neighbor_retained()

    def test_prepare_and_finish_evict_only_an_oversized_runner_cache(self):
        for phase in ("prepare", "finish"):
            with self.subTest(phase=phase):
                self.artifact.write_bytes(os.urandom(256 * 1024))
                external = self.root / f"{phase}-outside"
                external.mkdir()
                (external / "marker").write_text("outside", encoding="utf-8")
                (self.target / "external-link").symlink_to(external, target_is_directory=True)
                result = self.invoke(phase=phase, limit=16)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("clearing only this runner's cache", result.stdout)
                self.assertIn("after cleanup", result.stdout)
                self.assertEqual(list(self.target.iterdir()), [])
                self.assertTrue((external / "marker").is_file())
                self.assert_neighbor_retained()

    def test_prepare_removes_linked_cargo_output_even_within_the_size_cap(self):
        (self.target / "debug").symlink_to(self.neighbor, target_is_directory=True)
        result = self.invoke()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("the cache contains an unexpected symbolic link", result.stdout)
        self.assertEqual(list(self.target.iterdir()), [])
        self.assert_neighbor_retained()

    def test_prepare_rejects_a_mounted_output_before_eviction(self):
        helper = runpy.run_path(str(SCRIPT))
        mounted = self.target / "debug"
        mounted.mkdir()
        (mounted / "keep").write_text("mounted output", encoding="utf-8")
        with mock.patch("os.path.ismount", side_effect=lambda path: path == mounted):
            with self.assertRaisesRegex(helper["CacheError"], "includes a mounted directory"):
                helper["enforce"]("prepare", self.target, 16, 1)
        self.assertEqual((mounted / "keep").read_text(encoding="utf-8"), "mounted output")
        self.assertTrue(self.artifact.is_file())
        self.assert_neighbor_retained()

    def test_prepare_fails_when_free_space_remains_below_the_floor(self):
        floor = (shutil.disk_usage(self.root).total // 1024) + 1024
        result = self.invoke(minimum_free=floor)
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("volume is below its free-space minimum", result.stdout)
        self.assertIn("available on the macOS build volume", result.stderr)
        self.assertIn(f"need at least {floor} KiB", result.stderr)
        self.assertFalse(self.artifact.exists())
        self.assert_neighbor_retained()

    def test_finish_warns_when_eviction_cannot_restore_volume_headroom(self):
        floor = (shutil.disk_usage(self.root).total // 1024) + 1024
        result = self.invoke(phase="finish", minimum_free=floor)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("::warning::finish:", result.stdout)
        self.assertFalse(self.artifact.exists())
        self.assert_neighbor_retained()

    def test_refuses_a_linked_target_and_a_linked_runner_directory(self):
        linked_runner = self.root / "linked-runner"
        linked_runner.symlink_to(self.neighbor.parent, target_is_directory=True)
        linked_target = self.root / "target-macos"
        linked_target.symlink_to(self.neighbor, target_is_directory=True)
        for path in (linked_target, linked_runner / "target-macos"):
            with self.subTest(path=path):
                result = self.invoke(target=path, limit=1)
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn("cache path includes a symbolic link", result.stderr)
                self.assert_neighbor_retained()

    def test_refuses_an_unexpected_target_name_and_traversal(self):
        for path in (self.target.parent, self.target.parent / ".." / "runner-b" / "target-macos"):
            with self.subTest(path=path):
                result = self.invoke(target=path, limit=1)
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn("expected an absolute target-macos directory", result.stderr)
                self.assert_neighbor_retained()


class DevHostCacheTargetTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.mount = Path(temporary.name).resolve()
        self.root = self.mount / "dev-host"
        (self.root / "hosts" / "test-mac").mkdir(parents=True)
        (self.root / ".dev-host-root").touch()
        self.helper = runpy.run_path(str(SCRIPT))
        self.info = {
            "Internal": True,
            "FilesystemType": "apfs",
            "APFSContainerReference": "disk3",
            "DeviceIdentifier": "disk3s7",
        }
        self.volumes = {"Containers": [{"Volumes": [
            {"DeviceIdentifier": "disk3s7", "CapacityQuota": 400_000_000_000},
        ]}]}

    def resolve(self, host="test-mac", runner="runner-a"):
        with mock.patch("os.path.ismount", side_effect=lambda path: path == self.mount):
            with mock.patch("subprocess.check_output", side_effect=[
                plistlib.dumps(self.info), plistlib.dumps(self.volumes),
            ]):
                return self.helper["cache_target"](self.root, host, runner)

    def test_resolves_separate_runner_targets_under_the_initialized_host(self):
        prefix = self.root / "hosts" / "test-mac" / "cache" / "devworks-ci"
        self.assertEqual(self.resolve(), prefix / "runner-a" / "target-macos")
        self.assertEqual(self.resolve(runner="runner-b"), prefix / "runner-b" / "target-macos")

    def test_rejects_unprovisioned_or_redirected_storage(self):
        with self.assertRaisesRegex(self.helper["CacheError"], "no initialized folder"):
            self.resolve(host="other-mac")
        self.info.update(Internal=False, FilesystemType="smbfs")
        with self.assertRaisesRegex(self.helper["CacheError"], "local internal APFS"):
            self.resolve()
        self.info.update(Internal=True, FilesystemType="apfs")
        self.volumes["Containers"][0]["Volumes"][0]["CapacityQuota"] = 0
        with self.assertRaisesRegex(self.helper["CacheError"], "no capacity quota"):
            self.resolve()

    def test_rejects_traversal_and_symlinked_cache_paths(self):
        for host, runner in (("..", "runner-a"), ("test-mac", "../runner-a")):
            with self.subTest(host=host, runner=runner):
                with self.assertRaisesRegex(self.helper["CacheError"], "safe .* name"):
                    self.resolve(host, runner)
        cache = self.root / "hosts" / "test-mac" / "cache"
        cache.symlink_to(self.mount, target_is_directory=True)
        with self.assertRaisesRegex(self.helper["CacheError"], "includes a symbolic link"):
            self.resolve()


class MacCacheWorkflowTests(unittest.TestCase):
    def test_self_hosted_cargo_steps_require_successful_preparation(self):
        workflow = (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
        macos = workflow.split("  macos:\n", 1)[1].split("\n  macos_clippy:\n", 1)[0]
        steps = {
            step.split("\n", 1)[0]: step
            for step in re.split(r"(?m)^      - name: ", macos)[1:]
        }
        prepare = steps["Prepare the persistent build cache on a self-hosted Mac"]
        self.assertIn("id: prepare_mac_cache", prepare)
        self.assertIn("MAC_RUNNER_LABEL: devworks-mac-devhost", workflow)
        self.assertLess(
            prepare.index("mac-build-cache.py target"), prepare.index("mac-build-cache.py prepare")
        )
        self.assertLess(prepare.index("mac-build-cache.py prepare"), prepare.index("CARGO_TARGET_DIR"))
        cargo_steps = {
            name: step for name, step in steps.items()
            if re.search(r"\bcargo (metadata|nextest|clippy|test)\b", step)
        }
        self.assertEqual(len(cargo_steps), 5)
        for name, step in cargo_steps.items():
            with self.subTest(step=name):
                self.assertGreater(macos.index(step), macos.index(prepare))
                if name in ("Run workspace tests", "Run doctests"):
                    self.assertIn(
                        "!cancelled() && (runner.environment != 'self-hosted' || "
                        "steps.prepare_mac_cache.outcome == 'success')",
                        step,
                    )
                else:
                    self.assertNotIn("\n        if:", step)
        self.assertIn("always()", steps["Release the RAM disk"])
        finish = steps["Bound the retained build cache on a self-hosted Mac"]
        self.assertIn("always()", finish)
        self.assertIn("steps.prepare_mac_cache.outcome == 'success'", finish)
        self.assertGreater(macos.index(finish), macos.index(steps["Release the RAM disk"]))


if __name__ == "__main__":
    unittest.main()
