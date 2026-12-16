import copy
import io
from pathlib import Path
import runpy
import stat
from types import SimpleNamespace
import unittest
from unittest.mock import patch
import zipfile

intake = runpy.run_path(Path(__file__).with_name("installed-local-artifact.py"))
REPO = intake["REPOSITORY"]
SOURCE = "a" * 40
WORKFLOW = intake["WORKFLOW"]
BRANCH = intake["BRANCH"]


class InstalledPackageIntake(unittest.TestCase):
    def setUp(self):
        self.workflow = {"id": 111, "path": WORKFLOW}
        identity = {"id": 123, "full_name": REPO}
        self.run = {"id": 222, "workflow_id": 111, "path": WORKFLOW, "head_sha": SOURCE, "head_branch": BRANCH,
                    "status": "completed", "conclusion": "success", "event": "workflow_dispatch", "run_attempt": 2,
                    "repository": identity, "head_repository": copy.copy(identity)}
        self.artifact = {"id": 333, "name": "installed-local-proof-cuda-2", "expired": False,
                         "digest": "sha256:" + "c" * 64, "size_in_bytes": 100,
                         "workflow_run": {"id": 222, "head_sha": SOURCE, "head_branch": BRANCH,
                                          "repository_id": 123, "head_repository_id": 123}}

    def select(self, *artifacts):
        return intake["select_artifact"](REPO, self.workflow, self.run, artifacts, "cuda", SOURCE, "222")

    def test_exact_successful_workflow_and_current_attempt_are_required(self):
        artifact = self.select(self.artifact)
        self.assertEqual(artifact["artifact_id"], "333")
        self.assertEqual(artifact["package_attempt"], "2")
        for key, value in (("head_branch", "feature/dw-f22"), ("head_sha", "f" * 40), ("event", "pull_request"),
                           ("conclusion", "failure"), ("workflow_id", 999)):
            original = self.run[key]
            with self.subTest(key=key), self.assertRaises(ValueError):
                self.run[key] = value
                self.select(self.artifact)
            self.run[key] = original

    def test_bind_rejects_mutable_refs_before_querying_artifacts(self):
        args = SimpleNamespace(repository=REPO, run="222", source=SOURCE)
        trusted = {"GITHUB_REF": "refs/heads/main", "GITHUB_REF_PROTECTED": "true",
                   "GITHUB_EVENT_NAME": "workflow_dispatch"}
        for change in ({"GITHUB_REF": "refs/heads/feature/dw-f22"}, {"GITHUB_REF_PROTECTED": "false"},
                       {"GITHUB_EVENT_NAME": "pull_request"}):
            with self.subTest(change=change), patch.dict(intake["os"].environ, {**trusted, **change}, clear=True):
                with self.assertRaisesRegex(ValueError, "manual dispatch from protected main"):
                    intake["bind"](args)

    def test_package_artifact_scope_digest_and_uniqueness(self):
        with self.assertRaises(ValueError):
            self.select(self.artifact, self.artifact)
        for change in ({"name": "installed-local-proof-mlx-2"}, {"name": "installed-local-proof-cuda-1"},
                       {"expired": True}, {"digest": "sha256:missing"},
                       {"workflow_run": {**self.artifact["workflow_run"], "head_repository_id": 456}}):
            with self.subTest(change=change), self.assertRaises(ValueError):
                self.select({**self.artifact, **change})

    def test_exact_archive_inventory_rejects_paths_and_non_regular_entries(self):
        names = sorted(intake["PACKAGE_MEMBERS"] | {intake["PACKAGES"]["cuda"]})
        for unexpected in (None, "../package-receipt.json", "symbolic"):
            buffer = io.BytesIO()
            with zipfile.ZipFile(buffer, "w") as archive:
                for index, name in enumerate(names):
                    if index == 0 and unexpected == "symbolic":
                        member = zipfile.ZipInfo(name)
                        member.create_system = 3
                        member.external_attr = stat.S_IFLNK << 16
                        archive.writestr(member, "other")
                    else:
                        archive.writestr(unexpected if index == 0 and unexpected else name, "{}")
            with zipfile.ZipFile(buffer) as archive:
                if unexpected:
                    with self.assertRaises(ValueError):
                        intake["checked_members"](archive, "cuda")
                else:
                    self.assertEqual(len(intake["checked_members"](archive, "cuda")), len(names))

    def test_receipt_must_name_the_admitted_release_and_attempt(self):
        admission = SimpleNamespace(platform="cuda", source=SOURCE, run="222", attempt="2")
        receipt = {"schemaVersion": 1, "platform": "cuda", "source": SOURCE, "package": {"file": "DevWorks-Test-windows-x64.msi"},
                   "workflow": {"revision": SOURCE, "runId": "222", "runAttempt": "2"}}
        intake["verify_receipt"](receipt, admission)
        receipt["workflow"]["runAttempt"] = "1"
        with self.assertRaises(ValueError):
            intake["verify_receipt"](receipt, admission)


if __name__ == "__main__":
    unittest.main()
