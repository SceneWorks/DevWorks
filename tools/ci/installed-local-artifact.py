#!/usr/bin/env python3
"""Admit a same-repository installed-proof package and verify the complete GitHub archive."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import tempfile
import zipfile

REPOSITORY = "SceneWorks/DevWorks"
BRANCH = "main"
WORKFLOW = ".github/workflows/windows-test-installer.yml"
PACKAGES = {"cuda": "DevWorks-Test-windows-x64.msi", "mlx": "DevWorks-apple-silicon.zip"}
RECEIPT = "package-receipt.json"
PACKAGE_MEMBERS = {RECEIPT, "qualification.json", "release-evidence.json", "sbom.cdx.json", "Cargo.lock",
                   "preflight.json"}
LIMIT = 8 * 1024**3


def require(condition, message):
    if not condition:
        raise ValueError(message)


def decimal(value):
    value = str(value)
    require(re.fullmatch(r"[1-9][0-9]{0,19}", value), "expected a positive decimal Actions identifier")
    return value


def digest(value, size=64):
    require(isinstance(value, str) and re.fullmatch(rf"[a-f0-9]{{{size}}}", value), "invalid lowercase SHA")
    return value


def api(repository, endpoint, *, paginated=False):
    require(repository == REPOSITORY, "installed proof is restricted to its owning repository")
    flags = ["--paginate", "--slurp"] if paginated else []
    return json.loads(subprocess.check_output(
        ["gh", "api", *flags, f"repos/{repository}/{endpoint}"], timeout=45
    ))


def select_artifact(repo, workflow, run, artifacts, platform, source, run_id):
    workflow_id = workflow["id"]
    require(workflow["path"] == WORKFLOW and type(workflow_id) is int and workflow_id > 0,
            "GitHub did not identify the reviewed package workflow")
    repository = run["repository"]
    head_repository = run["head_repository"]
    require((run["id"], run["workflow_id"], run["path"], run["head_sha"], run["head_branch"], run["event"],
             run["status"], run["conclusion"]) ==
            (int(run_id), workflow_id, WORKFLOW, source, BRANCH, "workflow_dispatch", "completed", "success")
            and repository["full_name"] == head_repository["full_name"] == repo
            and repository["id"] == head_repository["id"],
            "expected a successful package workflow run from protected main on the exact source")
    attempt = decimal(run["run_attempt"])
    name = f"installed-local-proof-{platform}-{attempt}"
    matches = [artifact for artifact in artifacts if artifact["name"] == name]
    require(len(matches) == 1, "missing or ambiguous exact package artifact")
    artifact = matches[0]
    run_identity = artifact["workflow_run"]
    sha = artifact["digest"]
    size = artifact["size_in_bytes"]
    require(artifact["expired"] is False and isinstance(sha, str) and sha.startswith("sha256:")
            and type(size) is int and 0 < size <= LIMIT
            and (run_identity["id"], run_identity["head_sha"], run_identity["head_branch"],
                 run_identity["repository_id"], run_identity["head_repository_id"]) ==
            (int(run_id), source, BRANCH, repository["id"], repository["id"]),
            "artifact repository, source, expiration, digest or size did not match its package run")
    return {"artifact_id": decimal(artifact["id"]), "artifact_sha256": digest(sha.removeprefix("sha256:")),
            "artifact_size": str(size), "package_source": source, "package_run": run_id,
            "package_attempt": attempt, "platform": platform}


def bind(args):
    require(args.repository == REPOSITORY and os.environ.get("GITHUB_REF") == f"refs/heads/{BRANCH}"
            and os.environ.get("GITHUB_REF_PROTECTED") == "true"
            and os.environ.get("GITHUB_EVENT_NAME") == "workflow_dispatch",
            "use a manual dispatch from protected main")
    run_id = decimal(args.run)
    source = digest(args.source, 40)
    head = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    require(head == os.environ.get("GITHUB_SHA") and
            subprocess.run(["git", "merge-base", "--is-ancestor", source, head], check=False).returncode == 0,
            "the exact package source is not an ancestor of the dispatched controller")
    workflow = api(args.repository, f"actions/workflows/{Path(WORKFLOW).name}")
    run = api(args.repository, f"actions/runs/{run_id}")
    pages = api(args.repository, f"actions/runs/{run_id}/artifacts?per_page=100", paginated=True)
    values = select_artifact(args.repository, workflow, run,
                             [artifact for page in pages for artifact in page["artifacts"]],
                             args.platform, source, run_id)
    with Path(os.environ["GITHUB_OUTPUT"]).open("a", encoding="utf-8") as out:
        for key, value in values.items():
            out.write(f"{key}={value}\n")


def checked_members(archive, platform):
    members = archive.infolist()
    expected = PACKAGE_MEMBERS | {PACKAGES[platform]}
    require(len(members) == len(expected) and {info.filename for info in members} == expected,
            "package archive must contain exactly the reviewed root-level files")
    require(all(stat.S_IFMT(info.external_attr >> 16) in (0, stat.S_IFREG)
                and info.file_size > 0 for info in members)
            and sum(info.file_size for info in members) <= LIMIT,
            "package archive contains an invalid file type or size")
    return members


def verify_receipt(receipt, args):
    provenance = receipt["workflow"]
    require((receipt["schemaVersion"], receipt["platform"], receipt["source"], provenance["revision"],
             str(provenance["runId"]), str(provenance["runAttempt"]), receipt["package"]["file"]) ==
            (1, args.platform, args.source, args.source, args.run, args.attempt, PACKAGES[args.platform]),
            "packaged native receipt does not belong to the admitted dispatch and artifact")


def download(args):
    require(args.repository == REPOSITORY, "installed proof is restricted to its owning repository")
    artifact_id = decimal(args.artifact_id)
    decimal(args.run)
    decimal(args.attempt)
    digest(args.source, 40)
    expected_sha = digest(args.sha256)
    require(0 < args.size <= LIMIT, "package archive exceeds the accepted size range")
    output = args.output
    require(not output.exists() and output.parent.is_dir(), "choose a new directory on the native work volume")
    require(shutil.disk_usage(output.parent).free >= 2 * args.size + 1024**3,
            "native work volume cannot hold both package transfer and extracted artifact")
    with tempfile.TemporaryDirectory(dir=output.parent) as temp:
        downloaded = Path(temp) / "package.zip"
        with downloaded.open("wb") as archive:
            subprocess.run(["gh", "api", f"repos/{REPOSITORY}/actions/artifacts/{artifact_id}/zip"],
                           stdout=archive, check=True, timeout=300)
        with downloaded.open("rb") as archive:
            require(downloaded.stat().st_size == args.size and
                    hashlib.file_digest(archive, "sha256").hexdigest() == expected_sha,
                    "downloaded Actions package ZIP does not match the authenticated digest and size")
        with zipfile.ZipFile(downloaded) as archive:
            members = checked_members(archive, args.platform)
            require(archive.getinfo(RECEIPT).file_size <= 1024**2, "package receipt is too large")
            verify_receipt(json.loads(archive.read(RECEIPT)), args)
            require(shutil.disk_usage(output.parent).free >= sum(info.file_size for info in members) + 1024**3,
                    "native work volume cannot hold the reviewed extracted artifact")
            staging = Path(temp) / "files"
            staging.mkdir()
            for member in members:
                with archive.open(member) as contents, (staging / member.filename).open("xb") as result:
                    shutil.copyfileobj(contents, result, length=1024**2)
            staging.rename(output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_subparsers(dest="action", required=True)
    for action in (bind, download):
        command = actions.add_parser(action.__name__)
        command.set_defaults(handler=action)
        command.add_argument("--repository", required=True)
        command.add_argument("--platform", choices=PACKAGES, required=True)
        command.add_argument("--source", required=True)
        command.add_argument("--run", required=True)
        if action is download:
            for name in ("artifact-id", "sha256", "attempt"):
                command.add_argument("--" + name, required=True)
            command.add_argument("--size", type=int, required=True)
            command.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    try:
        args.handler(args)
    except (KeyError, TypeError, ValueError, OSError, subprocess.SubprocessError, zipfile.BadZipFile) as error:
        parser.exit(1, f"installed local package admission: {error}\n")


if __name__ == "__main__":
    main()
