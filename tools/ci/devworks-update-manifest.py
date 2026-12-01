#!/usr/bin/env python3
"""Prepare and sign native DevWorks update manifests without running any release payload."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
from urllib.parse import quote

REPO = "SceneWorks/DevWorks"
TARGETS = {
    "aarch64-apple-darwin": ("mac_application", "Contents/MacOS/devworks-desktop"),
    "x86_64-apple-darwin": ("mac_application", "Contents/MacOS/devworks-desktop"),
    "aarch64-pc-windows-msvc": ("windows_per_user", "devworks-desktop.exe"),
    "x86_64-pc-windows-msvc": ("windows_per_user", "devworks-desktop.exe"),
}
MAX_MANIFEST = 1024 * 1024
MAX_BUNDLE = 1024 * 1024 * 1024
CHUNK = 128 * 1024
TAG = re.compile(r"v(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}"
                 r"(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?"
                 r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?")


def require(condition, message):
    if not condition:
        raise ValueError(message)


def hex_of(value, length=64):
    return isinstance(value, str) and len(value) == length and re.fullmatch("[0-9a-f]+", value)


def parse_json(data):
    def unique_object(pairs):
        result = dict(pairs)
        require(len(pairs) == len(result), "Duplicate JSON member")
        return result

    return json.loads(data.decode("utf-8"), object_pairs_hook=unique_object)


def read_json(path):
    with path.open("rb") as source:
        data = source.read(MAX_MANIFEST + 1)
    require(0 < len(data) <= MAX_MANIFEST, "Invalid JSON input size")
    return parse_json(data)


def encode(value):
    return (json.dumps(value, ensure_ascii=True, separators=(",", ":")) + "\n").encode("utf-8")


def asset_name(target, suffix):
    return f"DevWorks-{target}.{suffix}"


def valid_tag(tag):
    if not isinstance(tag, str) or not TAG.fullmatch(tag):
        return False
    prerelease = tag.split("+", 1)[0].partition("-")[2]
    return not any(part.isdecimal() and part.startswith("0") and len(part) > 1
                   for part in prerelease.split("."))


def release_inputs(release_id, tag, source, approved):
    require(release_id > 0 and valid_tag(tag) and hex_of(source, 40), "Invalid release identity")
    require(isinstance(approved, dict) and approved.keys() <= TARGETS.keys(),
            "The approval must list known Mac and Windows targets")
    require({TARGETS[target][0] for target in approved} == {"mac_application", "windows_per_user"},
            "The approval must include at least one Mac and one Windows target")
    require(all(hex_of(digest) for digest in approved.values()), "Invalid approved manifest SHA-256")


def digest_record(value, maximum):
    return (isinstance(value, dict) and value.keys() == {"bytes", "sha256"}
            and type(value["bytes"]) is int and 0 <= value["bytes"] <= maximum
            and hex_of(value["sha256"]))


def path_ok(path):
    return (isinstance(path, str) and 0 < len(path) <= 512
            and all(re.fullmatch(r"[a-zA-Z0-9_-][a-zA-Z0-9_.-]{0,119}", part)
                    and not part.endswith(".")
                    and not re.fullmatch(r"(?i:CON|PRN|AUX|NUL|COM[0-9]|LPT[0-9])", part.split(".")[0])
                    for part in path.split("/")))


def check_manifest(manifest, release_id, tag, source, target):
    expected = {
        "format": 1, "product": REPO, "releaseId": release_id, "tag": tag, "build": source,
        "target": target, "owner": TARGETS[target][0], "archiveAsset": asset_name(target, "bundle"),
        "destructiveMigration": False,
    }
    require(manifest.keys() == expected.keys() | {"archive", "helpDigest", "migrations", "files"}
            and all(type(manifest[key]) is type(value) and manifest[key] == value
                    for key, value in expected.items()), f"Unexpected manifest identity for {target}")
    require(hex_of(manifest["helpDigest"]) and digest_record(manifest["archive"], MAX_BUNDLE)
            and manifest["archive"]["bytes"] > 0, f"Invalid archive or Help digest for {target}")
    migrations = manifest["migrations"]
    require(isinstance(migrations, list) and 0 < len(migrations) <= 1024, "Invalid migration count")
    reader = writer = 1
    for index, migration in enumerate(migrations, 1):
        require(migration.keys() == {"version", "checksum", "minimumReader", "minimumWriter"}
                and all(type(migration[field]) is int for field in
                        ("version", "minimumReader", "minimumWriter"))
                and migration["version"] == index and hex_of(migration["checksum"])
                and reader <= migration["minimumReader"] <= migration["minimumWriter"]
                and writer <= migration["minimumWriter"] <= index, "Invalid migration ledger")
        reader, writer = migration["minimumReader"], migration["minimumWriter"]
    files = manifest["files"]
    require(isinstance(files, list) and 0 < len(files) <= 8192, "Invalid file inventory size")
    paths, directories, exact_paths = set(), {}, []
    for item in files:
        require(item.keys() == {"path", "content", "executable"} and path_ok(item["path"])
                and type(item["executable"]) is bool and digest_record(item["content"], MAX_BUNDLE),
                "Invalid release file inventory")
        path = item["path"]
        lower = path.lower()
        require(lower not in paths, "Duplicate release file path")
        paths.add(lower)
        exact_paths.append(path)
        for index, character in enumerate(path):
            if character == "/":
                prefix = path[:index]
                require(directories.setdefault(prefix.lower(), prefix) == prefix, "Aliased directory")
    require(exact_paths == sorted(exact_paths) and not paths.intersection(directories)
            and any(item["path"] == TARGETS[target][1] and item["executable"] for item in files)
            and sum(item["content"]["bytes"] for item in files) == manifest["archive"]["bytes"],
            "Inconsistent release file inventory")


def prepare(args):
    evidence = read_json(args.evidence)
    target = evidence["target"]
    require(target in TARGETS and hex_of(args.source, 40) and valid_tag(args.tag)
            and args.release_id > 0 and evidence["build"] == args.source
            and "v" + evidence["version"] == args.tag, "Native release evidence does not match the request")
    root = args.image.resolve(strict=True)
    require(root.is_dir() and not args.output.resolve().is_relative_to(root),
            "Use a signed image directory and a separate output directory")
    args.output.mkdir()
    bundle = args.output / asset_name(target, "bundle")
    files, overall, total = [], hashlib.sha256(), 0
    with bundle.open("xb") as archive:
        for path in sorted(root.rglob("*"), key=lambda item: item.relative_to(root).as_posix()):
            mode = path.lstat().st_mode
            if stat.S_ISDIR(mode):
                continue
            name = path.relative_to(root).as_posix()
            require(stat.S_ISREG(mode) and path_ok(name), f"Unsupported update image member: {name}")
            executable = bool(mode & 0o111) if TARGETS[target][0] == "mac_application" else name.endswith(".exe")
            before, digest = total, hashlib.sha256()
            with path.open("rb") as member:
                for block in iter(lambda: member.read(CHUNK), b""):
                    total += len(block)
                    require(total <= MAX_BUNDLE, "Update bundle is too large")
                    archive.write(block)
                    digest.update(block)
                    overall.update(block)
            files.append({"path": name, "executable": executable,
                          "content": {"bytes": total - before, "sha256": digest.hexdigest()}})
    result = {
        "format": 1, "product": REPO, "releaseId": args.release_id, "tag": args.tag,
        "build": args.source, "target": target, "owner": TARGETS[target][0],
        "archive": {"bytes": total, "sha256": overall.hexdigest()}, "archiveAsset": bundle.name,
        "helpDigest": evidence["helpDigest"], "migrations": evidence["migrations"],
        "files": files, "destructiveMigration": False,
    }
    check_manifest(result, args.release_id, args.tag, args.source, target)
    document = encode(result)
    require(len(document) <= MAX_MANIFEST, "Update manifest is too large")
    (args.output / asset_name(target, "manifest.json")).write_bytes(document)
    print(json.dumps({target: hashlib.sha256(document).hexdigest()}))


def github(endpoint, accept="application/vnd.github+json"):
    return ["gh", "api", "--method", "GET", "--hostname", "github.com", "-H", f"Accept: {accept}",
            f"repos/{REPO}/{endpoint}"]


def draft_assets(release_id, tag, source, approved):
    release = parse_json(subprocess.check_output(github(f"releases/{release_id}"), timeout=45))
    require(release["id"] == release_id and release["draft"] is True
            and release["tag_name"] == tag and release["target_commitish"] == source
            and release["prerelease"] == ("-" in tag.split("+", 1)[0]),
            "Draft release, version, channel or source does not match")
    encoded_ref = quote(f"tags/{tag}", safe="/")
    refs = parse_json(subprocess.check_output(github(f"git/matching-refs/{encoded_ref}"), timeout=45))
    existing = next((reference["object"] for reference in refs if reference["ref"] == f"refs/tags/{tag}"), None)
    if existing is not None:
        for _ in range(8):
            if existing["type"] != "tag":
                break
            require(hex_of(existing["sha"], 40), "Invalid annotated tag identity")
            tag_data = subprocess.check_output(github(f"git/tags/{existing['sha']}"), timeout=45)
            existing = parse_json(tag_data)["object"]
        require(existing["type"] == "commit" and existing["sha"] == source,
                "The existing release tag points to a different source commit")
    expected = {asset_name(target, suffix) for target in approved for suffix in ("manifest.json", "bundle")}
    native_names = {asset_name(target, suffix) for target in TARGETS for suffix in ("manifest.json", "bundle")}
    identified = [item for item in release["assets"] if item["name"] in native_names]
    assets = {item["name"]: item for item in identified}
    require(assets.keys() == expected and len(assets) == len(identified),
            "Draft Mac and Windows bundle and manifest assets must match the approved targets")
    for asset in assets.values():
        bound = MAX_MANIFEST if asset["name"].endswith(".json") else MAX_BUNDLE
        require(type(asset["id"]) is int and asset["id"] > 0 and asset["state"] == "uploaded"
                and type(asset["size"]) is int and 0 < asset["size"] <= bound,
                "Invalid draft asset identity or size")
    return assets


def stream_asset(asset):
    return subprocess.Popen(github(f"releases/assets/{asset['id']}", "application/octet-stream"),
                            stdout=subprocess.PIPE)


def checked_inputs(args):
    approved = parse_json(args.approved.encode("utf-8"))
    release_inputs(args.release_id, args.tag, args.source, approved)
    return approved


def checked_document(data, args, target, expected_hash):
    require(0 < len(data) <= MAX_MANIFEST and hashlib.sha256(data).hexdigest() == expected_hash,
            f"Manifest bytes differ from the approval for {target}")
    document = parse_json(data)
    check_manifest(document, args.release_id, args.tag, args.source, target)
    return document


def check_bundle(source, manifest):
    overall = hashlib.sha256()
    for item in manifest["files"]:
        remaining = item["content"]["bytes"]
        digest = hashlib.sha256()
        while remaining:
            block = source.read(min(remaining, CHUNK))
            require(block, "The download ended before the signed file inventory")
            remaining -= len(block)
            digest.update(block)
            overall.update(block)
        require(digest.hexdigest() == item["content"]["sha256"],
                f"Bundle member differs from the inventory: {item['path']}")
    require(not source.read(1) and overall.hexdigest() == manifest["archive"]["sha256"],
            "Bundle bytes differ from the manifest")


def inspect_draft(args):
    approved = checked_inputs(args)
    assets = draft_assets(args.release_id, args.tag, args.source, approved)
    args.output.mkdir()
    receipt = {}
    for target, expected_hash in sorted(approved.items()):
        name = asset_name(target, "manifest.json")
        info = assets[name]
        with stream_asset(info) as download:
            try:
                data = download.stdout.read(info["size"] + 1)
                download.stdout.close()
                require(download.wait(timeout=45) == 0 and len(data) == info["size"], "Manifest download failed")
            finally:
                if download.poll() is None:
                    download.kill()
        manifest = checked_document(data, args, target, expected_hash)
        bundle = assets[manifest["archiveAsset"]]
        require(bundle["size"] == manifest["archive"]["bytes"], "Draft bundle metadata contradicts the manifest")
        with stream_asset(bundle) as download:
            try:
                check_bundle(download.stdout, manifest)
                require(download.wait(timeout=45) == 0, "Bundle download failed")
            finally:
                if download.poll() is None:
                    download.kill()
        (args.output / name).write_bytes(data)
        receipt[target] = {
            "manifestAssetId": info["id"], "manifestSha256": expected_hash,
            "bundleAssetId": bundle["id"], "bundleSha256": manifest["archive"]["sha256"],
        }
    current = draft_assets(args.release_id, args.tag, args.source, approved)
    require({name: info["id"] for name, info in current.items()}
            == {name: info["id"] for name, info in assets.items()}, "Draft asset identity changed during verification")
    (args.output / "draft-asset-receipt.json").write_bytes(encode({
        "releaseId": args.release_id, "tag": args.tag, "build": args.source, "targets": receipt,
    }))


def openssl(*arguments, key=None):
    return subprocess.run(["openssl", *arguments], input=key, stdout=subprocess.PIPE,
                          check=True, timeout=20).stdout


def sign(args):
    approved = checked_inputs(args)
    public_key = os.environ.get("DEVWORKS_RELEASE_PUBLIC_KEY", "")
    key = os.environ.pop("DEVWORKS_RELEASE_MANIFEST_KEY", "").encode("ascii")
    require(hex_of(public_key) and key, "Configure the production release public and private key")
    expected_der = bytes.fromhex("302a300506032b6570032100" + public_key)
    require(openssl("pkey", "-passin", "pass:", "-pubout", "-outform", "DER", key=key) == expected_der,
            "Signing key does not match the DevWorks release public key")
    expected = {asset_name(target, "manifest.json") for target in approved} | {"draft-asset-receipt.json"}
    require({item.name for item in args.verified.iterdir()} == expected, "Unexpected signer input inventory")
    receipt_path = args.verified / "draft-asset-receipt.json"
    receipt = read_json(receipt_path)
    require(receipt["releaseId"] == args.release_id and receipt["tag"] == args.tag
            and receipt["build"] == args.source and receipt["targets"].keys() == approved.keys(),
            "Verified asset receipt has a different release identity")
    args.output.mkdir()
    (args.output / receipt_path.name).write_bytes(encode(receipt))
    with tempfile.TemporaryDirectory() as temp:
        verifier = Path(temp) / "public.der"
        verifier.write_bytes(expected_der)
        for target, expected_hash in sorted(approved.items()):
            name = asset_name(target, "manifest.json")
            source = args.verified / name
            require(source.is_file() and not source.is_symlink() and 0 < source.stat().st_size <= MAX_MANIFEST,
                    "Unexpected signer input file")
            data = source.read_bytes()
            document = checked_document(data, args, target, expected_hash)
            require(receipt["targets"][target]["manifestSha256"] == expected_hash
                    and receipt["targets"][target]["bundleSha256"] == document["archive"]["sha256"],
                    "Verified asset receipt does not match the manifest")
            manifest = Path(temp) / name
            manifest.write_bytes(data)
            signature = args.output / asset_name(target, "manifest.sig")
            openssl("pkeyutl", "-sign", "-rawin", "-passin", "pass:", "-inkey", "/dev/stdin", "-in", str(manifest),
                    "-out", str(signature), key=key)
            require(signature.stat().st_size == 64, "Unexpected Ed25519 signature size")
            openssl("pkeyutl", "-verify", "-rawin", "-pubin", "-keyform", "DER", "-inkey",
                    str(verifier), "-in", str(manifest), "-sigfile", str(signature))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(required=True)
    for name, function in (("prepare", prepare), ("inspect-draft", inspect_draft), ("sign", sign)):
        command = commands.add_parser(name)
        command.add_argument("--release-id", type=int, required=True)
        command.add_argument("--tag", required=True)
        command.add_argument("--source", required=True)
        command.add_argument("--output", type=Path, required=True)
        if name == "prepare":
            command.add_argument("--image", type=Path, required=True)
            command.add_argument("--evidence", type=Path, required=True)
        else:
            command.add_argument("--approved", required=True)
        if name == "sign":
            command.add_argument("--verified", type=Path, required=True)
        command.set_defaults(function=function)
    args = parser.parse_args()
    try:
        args.function(args)
    except (OSError, ValueError, KeyError, TypeError, AttributeError, subprocess.SubprocessError) as error:
        sys.exit(str(error))


if __name__ == "__main__":
    main()
