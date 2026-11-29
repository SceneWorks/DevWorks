import argparse
import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location(
    "release_manifests", Path(__file__).with_name("devworks-update-manifest.py"),
)
signer = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(signer)


class Download:
    def __init__(self, data):
        self.stdout = io.BytesIO(data)

    def __enter__(self):
        return self

    def __exit__(self, *args):
        self.stdout.close()

    def wait(self, timeout):
        return 0

    def poll(self):
        return 0


class ManifestSigning(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.release = dict(release_id=61, tag="v1.2.3", source="a" * 40)
        self.contents = {}
        self.approved = {}
        self.targets = list(signer.TARGETS)
        for index, target in enumerate(self.targets):
            entry = signer.TARGETS[target][1]
            image = self.root / f"image-{index}"
            binary = image / entry
            binary.parent.mkdir(parents=True)
            binary.write_bytes(f"platform-signed binary fixture {target}".encode())
            binary.chmod(0o700)
            (image / "notices.txt").write_bytes(b"notice")
            evidence = self.root / f"evidence-{index}.json"
            evidence.write_bytes(signer.encode({
                "version": "1.2.3", "build": "a" * 40, "target": target, "helpDigest": "b" * 64,
                "migrations": [
                    {"version": 1, "checksum": "c" * 64, "minimumReader": 1, "minimumWriter": 1},
                ],
            }))
            output = self.root / f"prepared-{index}"
            with contextlib.redirect_stdout(io.StringIO()) as receipt:
                signer.prepare(argparse.Namespace(image=image, evidence=evidence, output=output, **self.release))
            self.approved.update(json.loads(receipt.getvalue()))
            self.contents.update({path.name: path.read_bytes() for path in output.iterdir()})
        self.assets = {
            name: {"id": index, "size": len(data), "state": "uploaded", "name": name}
            for index, (name, data) in enumerate(self.contents.items(), 100)
        }

    def args(self, name, **kwargs):
        return argparse.Namespace(approved=json.dumps(self.approved), output=self.root / name,
                                  **self.release, **kwargs)

    def draft(self, assets=None, **fields):
        draft = dict(id=61, tag_name="v1.2.3", target_commitish="a" * 40,
                     draft=True, prerelease=False, assets=list((assets or self.assets).values()))
        return signer.encode(draft | fields)

    def run_inspection(self, responses=None):
        def download(asset):
            return Download(self.contents[asset["name"]])

        with patch.object(signer.subprocess, "check_output", side_effect=responses or [self.draft(), b"[]"] * 2), \
                patch.object(signer, "stream_asset", side_effect=download):
            signer.inspect_draft(self.args("verified"))
        return self.root / "verified"

    def test_signs_all_four_targets(self):
        verified = self.run_inspection()
        key = signer.openssl("genpkey", "-algorithm", "ED25519")
        public = signer.openssl("pkey", "-pubout", "-outform", "DER", key=key)[12:].hex()
        with patch.dict(os.environ, DEVWORKS_RELEASE_MANIFEST_KEY=key.decode(),
                        DEVWORKS_RELEASE_PUBLIC_KEY=public):
            signer.sign(self.args("signed", verified=verified))
        signed = self.root / "signed"
        expected = {signer.asset_name(target, "manifest.sig") for target in self.targets}
        self.assertEqual(set(item.name for item in signed.iterdir()), expected | {"draft-asset-receipt.json"})
        for target in self.targets:
            signature = signed / signer.asset_name(target, "manifest.sig")
            self.assertEqual(signature.stat().st_size, 64)
            verifier = self.root / "public.der"
            verifier.write_bytes(bytes.fromhex("302a300506032b6570032100" + public))
            signer.openssl("pkeyutl", "-verify", "-rawin", "-pubin", "-keyform", "DER", "-inkey",
                           str(verifier), "-in", str(verified / signer.asset_name(target, "manifest.json")),
                           "-sigfile", str(signature))

    def test_wrong_private_key(self):
        verified = self.run_inspection()
        key = signer.openssl("genpkey", "-algorithm", "ED25519")
        with patch.dict(os.environ, DEVWORKS_RELEASE_MANIFEST_KEY=key.decode(),
                        DEVWORKS_RELEASE_PUBLIC_KEY="1" * 64):
            with self.assertRaisesRegex(ValueError, "does not match"):
                signer.sign(self.args("signed", verified=verified))
        self.assertFalse((self.root / "signed").exists())

    def test_rejects_changed_manifest(self):
        name = signer.asset_name(self.targets[0], "manifest.json")
        self.contents[name] = self.contents[name].replace(b'"format":1', b'"format":2')
        with self.assertRaisesRegex(ValueError, "bytes differ from the approval"):
            self.run_inspection()

    def test_rejects_changed_bundle(self):
        name = signer.asset_name(self.targets[0], "bundle")
        self.contents[name] = b"X" + self.contents[name][1:]
        with self.assertRaisesRegex(ValueError, "Bundle member differs"):
            self.run_inspection()

    def test_rejects_cross_target_document_even_with_approved_hash(self):
        mac, windows = self.targets[0], self.targets[-1]
        name = signer.asset_name(mac, "manifest.json")
        self.contents[name] = self.contents[signer.asset_name(windows, "manifest.json")]
        self.assets[name]["size"] = len(self.contents[name])
        self.approved[mac] = hashlib.sha256(self.contents[name]).hexdigest()
        with self.assertRaisesRegex(ValueError, "Unexpected manifest identity"):
            self.run_inspection()

    def test_rejects_missing_platform(self):
        self.approved = {target: self.approved[target] for target in self.targets[:2]}
        with self.assertRaisesRegex(ValueError, "one Mac and one Windows"):
            self.run_inspection()

    def test_rejects_changed_draft_asset_id(self):
        name = signer.asset_name(self.targets[0], "bundle")
        changed = self.assets | {name: self.assets[name] | {"id": 999}}
        with self.assertRaisesRegex(ValueError, "asset identity changed"):
            self.run_inspection(responses=[self.draft(), b"[]", self.draft(changed), b"[]"])

    def test_rejects_draft_with_different_commit(self):
        with self.assertRaisesRegex(ValueError, "source does not match"):
            self.run_inspection(responses=[self.draft(target_commitish="f" * 40)])

    def test_rejects_existing_tag_with_different_commit(self):
        refs = signer.encode([{"ref": "refs/tags/v1.2.3", "object": {"type": "tag", "sha": "e" * 40}}])
        annotated = signer.encode({"object": {"type": "commit", "sha": "f" * 40}})
        with self.assertRaisesRegex(ValueError, "tag points to a different source"):
            self.run_inspection(responses=[self.draft(), refs, annotated])


if __name__ == "__main__":
    unittest.main()
