#!/usr/bin/env python3
"""Bound the retained Cargo output for one self-hosted macOS runner.

Several runners on one Mac keep their caches on the same dev-host volume, under
hosts/<host>/cache/devworks-ci/<runner>/target-macos. A job needs the volume's free-space
minimum before it builds. When prepare finds less, it first removes other runners' caches on
this Mac, least recently started first, until the minimum is met. It removes a cache only
while it holds that runner's cache.lock and no Runner.Worker process of that runner is alive,
so a job in progress keeps its cache; each runner's own prepare takes its lock first, so a
job that starts meanwhile waits for the removal to finish. Only then does it clear this
runner's own cache, even when that cache is the oldest, because this job is about to reuse it.
If the volume is still short (busy runners, or other data on the volume), prepare
fails and an operator must free space on that Mac's dev-host volume.
"""

import argparse
import fcntl
import json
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


LOCK = "cache.lock"


def lock_runner(runner_directory, wait):
    """Lock one runner's cache; None when wait is false and another process holds it."""
    descriptor = os.open(runner_directory / LOCK, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    try:
        fcntl.flock(descriptor, fcntl.LOCK_EX | (0 if wait else fcntl.LOCK_NB))
    except BlockingIOError:
        os.close(descriptor)
        return None
    return descriptor


def last_started(runner_directory):
    try:
        return (runner_directory / LOCK).stat().st_mtime
    except FileNotFoundError:
        return 0


def busy_runners():
    """Names of this Mac's runners that are running a job, or None when one cannot be named.

    A busy runner has a live bin/Runner.Worker; the runner folder above bin names it in .runner.
    """
    names = set()
    for line in subprocess.check_output(["ps", "-axo", "comm="], text=True).splitlines():
        executable = Path(line.strip())
        if executable.name != "Runner.Worker":
            continue
        if not executable.is_absolute():
            return None
        try:
            settings = (executable.parent.parent / ".runner").read_text(encoding="utf-8-sig")
            names.add(json.loads(settings)["agentName"])
        except (OSError, ValueError, KeyError, TypeError):
            return None
    return names


def evict_idle_neighbors(target, device, minimum_free):
    """Remove idle runners' caches on this volume until minimum_free KiB are available."""
    free = available_kib(target)
    neighbors = sorted(
        (
            path
            for path in target.parent.parent.glob("*/target-macos")
            if path != target and re.fullmatch(r"[A-Za-z0-9_-]+", path.parent.name)
        ),
        key=lambda path: last_started(path.parent),
    )
    for neighbor in neighbors:
        if free >= minimum_free:
            break
        name = neighbor.parent.name
        lock = lock_runner(neighbor.parent, wait=False)
        if lock is None:
            print(f"prepare: keeping {name}'s cache: that runner is preparing or being cleared")
            continue
        try:
            busy = busy_runners()
            if busy is None:
                print("prepare: cannot tell which runners on this Mac are running jobs")
                break
            if name in busy:
                print(f"prepare: keeping {name}'s cache: that runner is running a job")
                continue
            check_target(neighbor)
            check_volume(neighbor, device)
            has_symbolic_output(neighbor, device)
            size = allocated_kib(neighbor)
            shutil.rmtree(neighbor)
            free = available_kib(target)
            print(f"prepare: removed idle runner {name}'s cache ({size} KiB); {free} KiB available")
        except (CacheError, OSError) as error:
            print(f"prepare: keeping {name}'s cache: {error}")
        finally:
            os.close(lock)
    return free


def enforce(phase, target, limit, minimum_free):
    check_target(target)
    target.parent.mkdir(parents=True, exist_ok=True)
    if phase != "prepare":
        return retain(phase, target, limit, minimum_free)
    # From here until the job ends, this runner's Runner.Worker keeps other runners from
    # removing the cache.
    lock = lock_runner(target.parent, wait=True)
    try:
        os.utime(target.parent / LOCK)
        return retain(phase, target, limit, minimum_free)
    finally:
        os.close(lock)


def retain(phase, target, limit, minimum_free):
    target.mkdir(exist_ok=True)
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
    if phase == "prepare" and free < minimum_free:
        free = evict_idle_neighbors(target, device, minimum_free)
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
            f"need at least {minimum_free} KiB after removing idle runners' caches. "
            "Free space on this Mac's dev-host volume and retry."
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
