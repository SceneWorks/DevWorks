"""Bind a verified native qualification package to its build, runtime, and runner."""
import argparse
import csv
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import runpy
import shutil
import sqlite3
import subprocess
import sys
import tomllib


TARGETS = {"cuda": "x86_64-pc-windows-msvc", "mlx": "aarch64-apple-darwin"}
RUNTIMES = {"cuda": "runtime-cuda", "mlx": "runtime-macos"}
ARCHITECTURES = {"cuda": "x64", "mlx": "arm64"}
PACKAGE_NAMES = {"cuda": "DevWorks-Test-windows-x64.msi", "mlx": "DevWorks-apple-silicon.zip"}


def write_json(path, value):
    with path.open("x", encoding="utf-8") as stream:
        json.dump(value, stream, indent=2)
        stream.write("\n")


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def command(*argv):
    return subprocess.check_output(argv, encoding="utf-8", timeout=30).strip()


def latest_migration():
    path = Path("crates/devworks-adapters/src/storage/sqlite/migrations.rs")
    source = path.read_text(encoding="utf-8")
    rows = re.findall(
        r'Migration\s*\{\s*version:\s*(\d+),\s*minimum_reader:\s*(\d+),\s*minimum_writer:\s*(\d+),'
        r'\s*sql:\s*([^{}]*?),\s*expected_sha256:\s*("[0-9a-f]{64}"|[A-Z0-9_]+),',
        source.split("pub const MIGRATIONS:", 1)[1].split("];", 1)[0],
    )
    if not rows or [int(row[0]) for row in rows] != list(range(1, len(rows) + 1)):
        raise ValueError("the pinned candidate migration catalogue did not parse consecutively")
    version, reader, writer, sql, checksum = rows[-1]
    constants = dict(re.findall(r'\bconst\s+(\w+)\s*:\s*&str\s*=\s*"([0-9a-f]{64})"', source))
    checksum = constants.get(checksum, checksum.strip('"'))
    files = re.findall(r'include_str!\("(migrations/[^"]+)"\)', sql)
    if not files or hashlib.sha256(b"".join((path.parent / name).read_bytes() for name in files)).hexdigest() != checksum:
        raise ValueError("the candidate's latest migration SQL does not match its declared checksum")
    return {
        "version": int(version), "minimumReader": int(reader),
        "minimumWriter": int(writer), "checksum": checksum,
    }


def host_receipt(selected, output):
    architecture = platform.machine().lower()
    if selected == "cuda" and platform.system() == "Windows" and architecture in {"amd64", "x86_64"}:
        native = json.loads(command(
            "pwsh.exe", "-NoProfile", "-NonInteractive", "-Command",
            "@{ memoryBytes = (Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory; "
            "interactiveSession = [Environment]::UserInteractive -and (Get-Process -Id $PID).SessionId -ne 0 "
            "} | ConvertTo-Json -Compress",
        ))
        gpu_csv = command(
            "nvidia-smi.exe", "--query-gpu=uuid,name,driver_version,memory.total,memory.free",
            "--format=csv,noheader,nounits",
        )
        native["gpus"] = [
            {"uuid": uid, "name": name, "driver": driver, "memoryBytes": int(total) << 20,
             "freeMemoryBytes": int(free) << 20}
            for uid, name, driver, total, free in csv.reader(gpu_csv.splitlines(), skipinitialspace=True)
        ]
        if not native["gpus"] or len({gpu["uuid"] for gpu in native["gpus"]}) != len(native["gpus"]):
            raise ValueError("could not enumerate distinct physical NVIDIA GPUs")
        profile_volume = Path(os.environ["LOCALAPPDATA"])
    elif selected == "mlx" and platform.system() == "Darwin" and architecture == "arm64":
        native = {
            "chip": command("sysctl", "-n", "machdep.cpu.brand_string"),
            "hardwareModel": command("sysctl", "-n", "hw.model"),
            "memoryBytes": int(command("sysctl", "-n", "hw.memsize")),
            "interactiveSession": Path("/dev/console").stat().st_uid == os.getuid(),
            "accessibilityTrusted": command(
                "swift", "-e", "import ApplicationServices; print(AXIsProcessTrusted())"
            ) == "true",
        }
        profile_volume = output.parent
    else:
        raise ValueError(f"{selected} qualification requires its native self-hosted OS and architecture")
    if not native["interactiveSession"]:
        raise ValueError("the runner does not have the interactive user session needed for desktop qualification")
    dev_host = Path(os.environ["DEV_HOST_ROOT"])
    if not (dev_host / ".dev-host-root").is_file():
        raise ValueError("the runner needs its verified DEV_HOST_ROOT")
    weights = dev_host / "weights"
    native.update({
        "os": platform.platform(),
        "architecture": ARCHITECTURES[selected],
        "freeBytes": {
            "package": shutil.disk_usage(output.parent).free,
            "profile": shutil.disk_usage(profile_volume).free,
            "weights": shutil.disk_usage(weights if weights.is_dir() else dev_host).free,
        },
    })
    write_json(output, native)


def validate_profile(path, migrations):
    latest = migrations[-1]
    with sqlite3.connect((path / "workspace.sqlite").resolve().as_uri() + "?mode=ro", uri=True) as db:
        meta = db.execute("SELECT schema_version, minimum_reader, minimum_writer FROM store_meta").fetchone()
        version = db.execute("PRAGMA user_version").fetchone()
        ledger = db.execute("SELECT version, checksum FROM schema_migrations ORDER BY version").fetchall()
        shutdown = db.execute("SELECT shutdown_state FROM app_boots ORDER BY started_at DESC LIMIT 1").fetchone()
    if (meta != (latest["version"], latest["minimumReader"], latest["minimumWriter"])
            or version != (latest["version"],) or shutdown != ("Clean",)
            or ledger != [(row["version"], row["checksum"]) for row in migrations]):
        raise ValueError("the empty-profile launch did not verify its exact migration ledger and shutdown")


def runtime_pin(selected):
    locked = tomllib.loads(Path("Cargo.lock").read_text(encoding="utf-8"))
    locked_runtime = next(package for package in locked["package"] if package["name"] == RUNTIMES[selected])
    match = re.fullmatch(
        r"git\+https://github\.com/SceneWorks/inference\?tag=(runtime-[\w.\-]+)#([0-9a-f]{40})",
        locked_runtime["source"],
    )
    if not match:
        raise ValueError("Cargo.lock does not pin an immutable SceneWorks runtime release")
    return {"tag": match[1], "commit": match[2]}


def seal(args):
    selected = args.platform
    source = os.environ["GITHUB_SHA"]
    workflow = {"runId": os.environ["GITHUB_RUN_ID"], "runAttempt": os.environ["GITHUB_RUN_ATTEMPT"],
                "revision": source}
    native_target = TARGETS[selected]
    if (not re.fullmatch(r"[0-9a-f]{40}", source)
            or command("git", "rev-parse", "HEAD") != source
            or args.package.name != PACKAGE_NAMES[selected]):
        raise ValueError("expected the exact feature checkout and package")

    desktop = sha256(args.desktop)
    package = sha256(args.package)
    accepted = read_json(args.qualification)
    release = read_json(args.release_evidence)
    migrations = release["migrations"]
    runtime = release["localInference"]["catalog"]
    runtime_platform, backend = ("cuda", "candle") if selected == "cuda" else ("macos", "mlx")
    if (release["build"] != source or release["target"] != native_target
            or migrations[-1] != latest_migration()
            or len(migrations) != migrations[-1]["version"]
            or runtime["platform"] != runtime_platform or runtime["backend"] != backend
            or not runtime["text_llm_ids"] or runtime.get("generator_ids") or runtime.get("audio_backend")):
        raise ValueError("installed release evidence does not match the declared native build and migration")
    if selected == "cuda":
        if (accepted["source"] != source or accepted["workflowRevision"] != source
                or accepted["runId"] != workflow["runId"] or accepted["runAttempt"] != workflow["runAttempt"]
                or accepted["signing"] != "unsigned" or accepted["installer"]["sha256"] != package
                or accepted["payload"]["devworks-desktop.exe"] != desktop
                or not accepted["qualification"]["startShortcutOpenedAndClosedCleanly"]
                or not accepted["qualification"]["uninstallPreservedProfile"]):
            raise ValueError("the isolated MSI and desktop hashes do not match the installed acceptance receipt")
    else:
        if (accepted["target"] != native_target or accepted["macQualificationSigning"] != "ad-hoc"
                or accepted["archiveSha256"] != package or accepted["desktop"]["sha256"] != desktop):
            raise ValueError("the app archive and desktop hashes do not match the installed acceptance receipt")
        validate_profile(args.profile, migrations)

    lockfile = Path("Cargo.lock")
    pin = runtime_pin(selected)
    sbom = read_json(args.sbom)
    components = {component["name"] for component in sbom["components"]}
    opposite = RUNTIMES["mlx" if selected == "cuda" else "cuda"]
    if (sbom["bomFormat"] != "CycloneDX" or RUNTIMES[selected] not in components
            or components & {opposite, "candle-gen-catalog", "candle-audio-catalog", "mlx-gen-catalog", "mlx-audio-catalog"}):
        raise ValueError("SBOM and locked source must describe only the native LLM runtime")

    args.output.mkdir()
    files = {}
    for key, path, name in (
        ("package", args.package, args.package.name),
        ("lock", lockfile, "Cargo.lock"),
        ("sbom", args.sbom, "sbom.cdx.json"),
        ("releaseEvidence", args.release_evidence, "release-evidence.json"),
        ("packageQualification", args.qualification, "qualification.json"),
    ):
        destination = args.output / name
        shutil.copyfile(path, destination)
        files[key] = {"file": name, "sha256": sha256(destination)}
    if files["package"]["sha256"] != package:
        raise ValueError("package bytes changed while staging proof")
    write_json(args.output / "package-receipt.json", {
        "schemaVersion": 1, "source": source, "platform": selected, "target": native_target,
        "workflow": workflow, **files, "desktop": {"sha256": desktop},
        "runtime": pin, "host": read_json(args.host),
    })


def use_cuda(args):
    if platform.system() != "Windows" or args.required_free_mib <= 0:
        raise ValueError("installed CUDA proof needs native Windows and a positive CUDA memory requirement")
    proof = args.package_receipt.resolve()
    receipt = read_json(proof)
    pin = runtime_pin("cuda")
    if (command("git", "rev-parse", "HEAD") != receipt["source"] or receipt["runtime"] != pin
            or receipt["workflow"]["revision"] != receipt["source"] or receipt["platform"] != "cuda"):
        raise ValueError("the package receipt must match the exact DevWorks candidate and CUDA runtime pin")
    validation = Path("tools/validation/installed_local_proof.py").resolve()
    subprocess.run([sys.executable, "-I", validation, "preflight", "--package-receipt", proof], check=True)
    inference = args.inference_checkout.resolve()
    guard = "scripts/release/veda_cuda_guard.py"
    if (command("git", "-C", str(inference), "rev-parse", "HEAD") != pin["commit"]
            or subprocess.run(["git", "-C", inference, "diff", "--quiet", "HEAD", "--", guard]).returncode):
        raise ValueError("the NVIDIA card guard must come from the package's exact inference checkout")
    evidence = args.evidence.resolve()
    evidence.mkdir()
    claim_dir = evidence / "cuda-admission"
    claim_dir.mkdir()
    claim = runpy.run_path(str(inference / guard))["claim_device"]
    device, lease, _ = claim(claim_dir, args.required_free_mib)
    with lease:
        if device["uuid"] not in {gpu["uuid"] for gpu in receipt["host"]["gpus"]}:
            raise ValueError("the claimed CUDA card was not present on the qualified package host")
        environment = {**os.environ, "CUDA_VISIBLE_DEVICES": device["uuid"], "DEVWORKS_PROOF_CUDA_GPU": device["uuid"]}
        write_json(evidence / "selected-cuda-device.json", device)
        subprocess.run([
            "pwsh.exe", "-NoProfile", "-File", Path(__file__).with_name("with-installed-cuda-proof.ps1"),
            "-PackageReceipt", proof, "-Procedure", args.procedure.resolve(strict=True), "-Evidence", evidence,
        ], env=environment, check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    schema = sub.add_parser("schema")
    schema.add_argument("--output", type=Path, required=True)
    host = sub.add_parser("host")
    host.add_argument("--platform", choices=TARGETS, required=True)
    host.add_argument("--output", type=Path, required=True)
    runtime = sub.add_parser("runtime-commit")
    runtime.add_argument("--platform", choices=TARGETS, required=True)
    receipt = sub.add_parser("seal")
    receipt.add_argument("--platform", choices=TARGETS, required=True)
    for name in ("package", "desktop", "qualification", "release-evidence", "sbom", "host", "output"):
        receipt.add_argument("--" + name, type=Path, required=True)
    receipt.add_argument("--profile", type=Path)
    cuda = sub.add_parser("use-cuda")
    for name in ("package-receipt", "inference-checkout", "procedure", "evidence"):
        cuda.add_argument("--" + name, type=Path, required=True)
    cuda.add_argument("--required-free-mib", type=int, required=True)
    args = parser.parse_args()
    if args.action == "schema":
        write_json(args.output, latest_migration())
    elif args.action == "host":
        host_receipt(args.platform, args.output)
    elif args.action == "runtime-commit":
        print(runtime_pin(args.platform)["commit"])
    elif args.action == "use-cuda":
        use_cuda(args)
    else:
        if args.platform == "mlx" and not args.profile:
            parser.error("the MLX receipt requires the verified installed profile")
        seal(args)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, RuntimeError, subprocess.SubprocessError) as error:
        sys.exit(str(error))
