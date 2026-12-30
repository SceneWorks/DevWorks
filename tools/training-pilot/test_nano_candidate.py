"""Source checks for the private Nano pilot build. No model or Cargo invocation."""

import tempfile
import unittest
from pathlib import Path

import nano_candidate as candidate


class CandidateBindings(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.source = Path(temporary.name).resolve()
        packages = []
        for name, group in (("core-llm", "contracts"), ("runtime-macos", "bundles"),
                            ("runtime-cuda", "bundles")):
            manifest = self.source / "crates" / group / name / "Cargo.toml"
            manifest.parent.mkdir(parents=True)
            manifest.touch()
            packages.append(dict(name=name, id=f"path:{name}", source=None,
                                 manifest_path=str(manifest)))
        self.data = {"packages": packages, "resolve": {"nodes": [{"id": p["id"]} for p in packages]}}

    def test_native_and_foreign_target_bundles_must_both_resolve(self):
        candidate.check_resolution(self.data, self.source)
        self.data["resolve"]["nodes"].pop()
        with self.assertRaisesRegex(ValueError, "runtime-cuda"):
            candidate.check_resolution(self.data, self.source)

    def test_release_contract_cannot_coexist_with_candidate(self):
        duplicate = dict(self.data["packages"][0], id="old", source="git+release")
        self.data["packages"].append(duplicate)
        self.data["resolve"]["nodes"].append({"id": duplicate["id"]})
        with self.assertRaisesRegex(ValueError, "core-llm"):
            candidate.check_resolution(self.data, self.source)

    def test_reject_substituted_local_source(self):
        self.data["packages"][0]["manifest_path"] = __file__
        with self.assertRaisesRegex(ValueError, "core-llm"):
            candidate.check_resolution(self.data, self.source)
