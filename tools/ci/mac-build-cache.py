#!/usr/bin/env python3
"""Bound the retained Cargo output for one self-hosted macOS runner."""

import argparse
import os
from pathlib import Path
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
    parser.add_argument("phase", choices=("prepare", "finish"))
    parser.add_argument("target", type=Path)
    parser.add_argument("max_retained_kib", type=positive_kib)
    parser.add_argument("min_free_kib", type=positive_kib)
    args = parser.parse_args()
    try:
        enforce(args.phase, args.target, args.max_retained_kib, args.min_free_kib)
    except (CacheError, OSError, subprocess.CalledProcessError, ValueError) as error:
        print(f"::error::macOS build cache: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
