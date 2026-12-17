#!/usr/bin/env python3
"""Bound the retained Cargo output for one self-hosted macOS runner."""

import argparse
import os
from pathlib import Path
import plistlib
import re
import shutil
import subprocess
import sys


class CacheError(Exception):
    pass


def check_target(target):
    if (
        not target.is_absolute()
        or target.name != "target-macos"
        or ".." in target.parts
        or any(character in str(target) for character in "\r\n")
    ):
        raise CacheError("expected an absolute target-macos directory without traversal")
    for path in (*reversed(target.parents), target):
        if path.is_symlink():
            raise CacheError(f"cache path includes a symbolic link: {path}")
    if target.exists() and not target.is_dir():
        raise CacheError(f"cache path is not a directory: {target}")


def check_volume(directory, device):
    if directory.stat().st_dev != device or os.path.ismount(directory):
        raise CacheError(f"cache path includes a mounted directory: {directory}")


def plist_output(*command):
    return plistlib.loads(subprocess.check_output(command))


def require_local_dev_host(root):
    marker = root / ".dev-host-root"
    if marker.is_symlink() or not marker.is_file():
        raise CacheError(f"missing dev-host root marker: {marker}")
    mount = next(path for path in (root, *root.parents) if os.path.ismount(path))
    try:
        info = plist_output("diskutil", "info", "-plist", str(mount))
    except subprocess.CalledProcessError as error:
        raise CacheError(f"could not verify dev-host's local APFS volume: {mount}") from error
    if not info.get("Internal") or info.get("FilesystemType") != "apfs":
        raise CacheError(f"dev-host must be on a local internal APFS volume: {mount}")
    volumes = plist_output("diskutil", "apfs", "list", "-plist", info["APFSContainerReference"])
    quota = next(
        (
            volume.get("CapacityQuota", 0)
            for container in volumes["Containers"]
            for volume in container["Volumes"]
            if volume["DeviceIdentifier"] == info["DeviceIdentifier"]
        ),
        0,
    )
    if quota <= 0:
        raise CacheError(f"dev-host APFS volume has no capacity quota: {mount}")


def cache_target(root, host, runner):
    if not re.fullmatch(r"[A-Za-z0-9._-]+", host) or host in (".", ".."):
        raise CacheError("macOS build cache requires a safe local host name")
    if not re.fullmatch(r"[A-Za-z0-9_-]+", runner):
        raise CacheError("macOS build cache requires a safe runner name")
    host_directory = root / "hosts" / host
    target = host_directory / "cache" / "devworks-ci" / runner / "target-macos"
    check_target(target)
    require_local_dev_host(root)
    if not host_directory.is_dir():
        raise CacheError(f"dev-host has no initialized folder for this Mac: {host_directory}")
    device = root.stat().st_dev
    for path in (target, *target.parents):
        if path == root:
            break
        if path.exists():
            check_volume(path, device)
    return target


def has_symbolic_output(directory, device):
    """Check the whole output tree before trusting its size or removing it."""
    pending = [directory]
    found_link = False
    while pending:
        current = pending.pop()
        check_volume(current, device)
        with os.scandir(current) as entries:
            for entry in entries:
                if entry.is_symlink():
                    found_link = True
                elif entry.is_dir(follow_symlinks=False):
                    pending.append(Path(entry.path))
    return found_link


def allocated_kib(target):
    result = subprocess.run(
        ["du", "-skx", "--", str(target)],
        check=True,
        capture_output=True,
        text=True,
    )
    return int(result.stdout.split(maxsplit=1)[0])


def available_kib(target):
    return shutil.disk_usage(target).free // 1024


def enforce(phase, target, limit, minimum_free):
    check_target(target)
    target.mkdir(parents=True, exist_ok=True)
    device = target.parent.stat().st_dev
    check_volume(target, device)
    temporary = target / "tmp"
    if temporary.is_symlink() or temporary.is_file():
        temporary.unlink()
        print(f"{phase}: removed the previous build's tmp entry")
    elif temporary.is_dir():
        has_symbolic_output(temporary, device)
        shutil.rmtree(temporary)
        print(f"{phase}: removed the previous build's tmp directory")

    symbolic_output = has_symbolic_output(target, device)
    size = allocated_kib(target)
    free = available_kib(target)
    print(
        f"{phase}: cache {size} KiB (cap {limit} KiB), "
        f"available on volume {free} KiB (minimum {minimum_free} KiB)"
    )
    if size > limit:
        reason = "the cache exceeds its cap"
    elif symbolic_output:
        reason = "the cache contains an unexpected symbolic link"
    elif size > 0 and free < minimum_free:
        reason = "the volume is below its free-space minimum"
    else:
        reason = None
    if reason:
        print(f"{phase}: clearing only this runner's cache because {reason}")
        shutil.rmtree(target)
        target.mkdir()
        size = allocated_kib(target)
        free = available_kib(target)
        print(f"{phase}: after cleanup, cache {size} KiB, available on volume {free} KiB")
    else:
        print(f"{phase}: retaining the existing cache within its cap")

    if size > limit:
        raise CacheError(f"{phase}: cache uses {size} KiB after cleanup, above the {limit} KiB cap")
    if free < minimum_free:
        detail = (
            f"{phase}: {free} KiB available on the macOS build volume, "
            f"need at least {minimum_free} KiB. Free space on the runner volume and retry."
        )
        if phase == "prepare":
            raise CacheError(detail)
        print(f"::warning::{detail}")


def positive_kib(value):
    size = int(value)
    if size <= 0:
        raise argparse.ArgumentTypeError("limits must be positive KiB values")
    return size


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="phase", required=True)
    commands.add_parser("target", help="print the local dev-host target for this runner")
    for phase in ("prepare", "finish"):
        command = commands.add_parser(phase)
        command.add_argument("target", type=Path)
        command.add_argument("max_retained_kib", type=positive_kib)
        command.add_argument("min_free_kib", type=positive_kib)
    args = parser.parse_args()
    try:
        if args.phase == "target":
            host = subprocess.check_output(["scutil", "--get", "LocalHostName"], text=True).strip()
            print(cache_target(Path(os.environ["DEV_HOST_ROOT"]), host, os.environ["RUNNER_NAME"]))
        else:
            enforce(args.phase, args.target, args.max_retained_kib, args.min_free_kib)
    except (CacheError, OSError, subprocess.CalledProcessError, ValueError, KeyError) as error:
        print(f"::error::macOS build cache: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
