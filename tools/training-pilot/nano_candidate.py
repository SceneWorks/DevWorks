"""Build only the private Nano producer against a named inference candidate.

Run from a clean, disposable DevWorks worktree. The normal product build keeps
the release pin. Cargo applies the patch file only to this pre-release check.
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import tomllib


ROOT = Path(__file__).resolve().parents[2]
ENGINE = Path("crates/devworks-engine")
EXAMPLE = "nano_bridge"


def git(root: Path, *args: str) -> str:
    return subprocess.check_output(["git", "-C", str(root), *args], text=True).strip()


def clean_revision(root: Path) -> str:
    if git(root, "status", "--porcelain", "--untracked-files=normal"):
        raise ValueError(f"candidate checkout has local changes: {root}")
    return git(root, "rev-parse", "--verify", "HEAD^{commit}")


def overlay(source: Path) -> str:
    engine = tomllib.loads((ROOT / ENGINE / "Cargo.toml").read_text(encoding="utf-8"))
    runtime = tomllib.loads((source / "Cargo.toml").read_text(encoding="utf-8"))
    repo = engine["dependencies"]["core-llm"]["git"]
    bindings = runtime["workspace"]["dependencies"]["mlx-rs"]
    records = [f'[patch.{json.dumps(repo)}]']
    paths = {
        "core-llm": "crates/contracts/core-llm",
        "runtime-macos": "crates/bundles/runtime-macos",
        "runtime-cuda": "crates/bundles/runtime-cuda",
    }
    records += [f"{name} = {{ path = {json.dumps((source / path).as_posix())} }}"
                for name, path in paths.items()]
    for url, crates in runtime["patch"].items():
        if "candle-core" not in crates:
            continue
        records.append(f'[patch.{json.dumps(url)}]')
        for name in ("candle-core", "candle-nn", "candle-kernels"):
            path = (source / crates[name]["path"]).resolve(strict=True)
            path.relative_to(source)
            records.append(f"{name} = {{ path = {json.dumps(path.as_posix())} }}")
    for table in engine["target"].values():
        direct = table["dependencies"].get("mlx-rs")
        if not direct:
            continue
        if direct["rev"] != bindings["rev"] or direct["package"] != bindings["package"]:
            raise ValueError("candidate MLX bindings differ from the observer")
        if direct["git"] != bindings["git"]:
            records += [f'[patch.{json.dumps(direct["git"])}]',
                        f'{direct["package"]} = {{ git = {json.dumps(bindings["git"])}, '
                        f'rev = {json.dumps(bindings["rev"])} }}']
    return "\n".join(records) + "\n"


def check_resolution(data: dict, source: Path) -> None:
    """Reject stale lockfile selection, including simultaneous old/new contracts."""
    selected = {node["id"] for node in data["resolve"]["nodes"]}
    for name, directory in (("core-llm", "contracts/core-llm"),
                            ("runtime-macos", "bundles/runtime-macos"),
                            ("runtime-cuda", "bundles/runtime-cuda")):
        matches = [p for p in data["packages"] if p["name"] == name and p["id"] in selected]
        expected = source / "crates" / directory / "Cargo.toml"
        if (len(matches) != 1 or matches[0]["source"] is not None
                or Path(matches[0]["manifest_path"]).resolve(strict=True) != expected):
            raise ValueError(f"wrong candidate binding for {name}")


def build(source: Path, commit: str) -> None:
    source = source.resolve(strict=True)
    if clean_revision(source) != commit:
        raise ValueError("candidate source revision must match the full approved SHA")
    engine_commit = clean_revision(ROOT)
    active = git(ROOT, "branch", "--show-current")
    if active or not os.environ.get("CARGO_TARGET_DIR"):
        raise ValueError("use an isolated dev-host build slot and a disposable candidate checkout")
    env = dict(os.environ, DW_NANO_RUNTIME_COMMIT=commit)
    with tempfile.TemporaryDirectory(prefix="nano-bridge-") as work:
        config = Path(work) / "candidate.toml"
        config.write_text(overlay(source), encoding="utf-8")
        cargo = ["cargo", "--config", str(config)]
        metadata = subprocess.check_output(
            [*cargo, "metadata", "--offline", "--format-version", "1",
             "--manifest-path", str(ROOT / ENGINE / "Cargo.toml"), "--features", "nano-proof"],
            cwd=ROOT, env=env,
        )
        resolved = json.loads(metadata)
        check_resolution(resolved, source)
        target = Path(resolved["target_directory"]).resolve()
        if target != Path(env["CARGO_TARGET_DIR"]).resolve():
            raise ValueError("Cargo target directory differs from the assigned build slot")
        lock = (ROOT / "Cargo.lock").read_bytes()
        subprocess.run(
            [*cargo, "build", "--offline", "--locked", "-p", "devworks-engine",
             "--features", "nano-proof", "--example", EXAMPLE],
            cwd=ROOT, env=env, check=True,
        )
    if (clean_revision(source) != commit or git(ROOT, "rev-parse", "HEAD") != engine_commit
            or git(ROOT, "status", "--porcelain", "--", ".", ":(exclude)Cargo.lock")
            or (ROOT / "Cargo.lock").read_bytes() != lock):
        raise ValueError("candidate identity changed during the build")
    print(json.dumps({"runtime": commit, "devworks": engine_commit, "target_directory": str(target)}))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("commit")
    args = parser.parse_args()
    build(args.source, args.commit)
