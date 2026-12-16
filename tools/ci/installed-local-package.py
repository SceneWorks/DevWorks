"""Bind a verified native qualification package to its build, runtime, and runner."""
import argparse
from contextlib import ExitStack, contextmanager
import csv
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import tomllib
from types import SimpleNamespace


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


def native_host(selected, package_volume):
    architecture = platform.machine().lower()
    if selected == "cuda" and platform.system() == "Windows" and architecture in {"amd64", "x86_64"}:
        native = json.loads(command(
            "pwsh.exe", "-NoProfile", "-NonInteractive", "-Command",
            "@{ memoryBytes = (Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory; "
            "interactiveSession = [Environment]::UserInteractive -and (Get-Process -Id $PID).SessionId -ne 0 "
            "} | ConvertTo-Json -Compress",
        ))
        gpu_csv = command(
            "nvidia-smi.exe", "--query-gpu=uuid,name,driver_version,memory.total,memory.free,compute_cap",
            "--format=csv,noheader,nounits",
        )
        native["gpus"] = [
            {"uuid": uid, "name": name, "driver": driver, "memoryBytes": int(total) << 20,
             "freeMemoryBytes": int(free) << 20, "computeCapability": capability}
            for uid, name, driver, total, free, capability in csv.reader(gpu_csv.splitlines(), skipinitialspace=True)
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
        profile_volume = package_volume
    else:
        raise ValueError(f"{selected} qualification requires its native self-hosted OS and architecture")
    if not native["interactiveSession"]:
        raise ValueError("the runner does not have the interactive user session needed for desktop qualification")
    dev_host = Path(os.environ["DEV_HOST_ROOT"])
    if not (dev_host / ".dev-host-root").is_file():
        raise ValueError("the runner needs its verified DEV_HOST_ROOT")
    weights = dev_host / "weights"
    native.update({
        "hostname": platform.node(),
        "os": platform.platform(),
        "architecture": ARCHITECTURES[selected],
        "freeBytes": {
            "package": shutil.disk_usage(package_volume).free,
            "profile": shutil.disk_usage(profile_volume).free,
            "weights": shutil.disk_usage(weights if weights.is_dir() else dev_host).free,
        },
    })
    return native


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
    return shutdown[0]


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


def cuda_toolkit_version(report):
    version = re.search(r"\brelease (\d+\.\d+), V(\d+\.\d+\.\d+)\b", report)
    if not version or version[1] != "12.9" or not version[2].startswith("12.9."):
        raise ValueError("expected the NVIDIA CUDA Toolkit 12.9 runtime")
    return version[2]


def cuda_execution_host(package_volume, toolkit_release, minimum_capability, leased_uuid):
    host = native_host("cuda", package_volume)
    selected = [gpu for gpu in host["gpus"] if gpu["uuid"] == leased_uuid]
    if len(selected) != 1:
        raise ValueError("the leased CUDA UUID is missing from the live execution host inventory")

    def capability(value):
        match = re.fullmatch(r"(\d+)\.(\d+)", value)
        if not match:
            raise ValueError(f"invalid CUDA compute capability: {value}")
        return int(match[1]), int(match[2])

    if capability(selected[0]["computeCapability"]) < capability(minimum_capability):
        raise ValueError("the leased CUDA GPU does not meet the package's compute capability floor")
    toolkit_home = os.environ.get("CUDA_PATH_V12_9")
    program_files = Path(os.environ["ProgramFiles"])
    candidates = [Path(toolkit_home)] if toolkit_home else []
    candidates.append(program_files / "NVIDIA GPU Computing Toolkit" / "CUDA" / "v12.9")
    for root in candidates:
        bin_folder = root / "bin"
        if bin_folder.is_absolute() and (bin_folder / "cudart64_12.dll").is_file():
            version = cuda_toolkit_version(command(str(bin_folder / "nvcc.exe"), "--version"))
            if version.rsplit(".", 1)[0] != toolkit_release:
                raise ValueError("the execution host CUDA toolkit release differs from the package")
            return host, bin_folder, version
    raise ValueError("the execution host does not have the pinned CUDA Toolkit runtime")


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
    lockfile = Path("Cargo.lock")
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
        build = read_json(args.build_evidence)
        floor = re.fullmatch(r"(\d+)(\d)", build["computeCapabilityFloor"])
        if (build["source"] != source or build["target"] != native_target or build["executableSha256"] != desktop
                or build["lockSha256"] != sha256(lockfile) or not floor or int(floor[1]) == 0):
            raise ValueError("CUDA build evidence does not match the exact package or compute capability")
        version = cuda_toolkit_version("\n".join(build["cudaToolkit"]))
        accepted["cudaBuild"] = {
            "minimumComputeCapability": f"{floor[1]}.{floor[2]}",
            "toolkitRelease": version.rsplit(".", 1)[0],
            "toolkitVersion": version,
        }
    else:
        if (accepted["target"] != native_target or accepted["macQualificationSigning"] != "ad-hoc"
                or accepted["archiveSha256"] != package or accepted["desktop"]["sha256"] != desktop):
            raise ValueError("the app archive and desktop hashes do not match the installed acceptance receipt")
        boot = accepted.get("boot") or {}
        if (boot.get("runtimeBuild") != source or boot.get("runtimeTarget") != native_target
                or boot.get("renderedAndClosedCleanly") is not True):
            raise ValueError("the Apple Silicon package is missing its observed native boot")
        shutdown = validate_profile(args.profile, migrations)
        accepted.update({
            "source": source,
            "workflow": workflow,
            "boot": {**boot, "migrations": migrations, "latestBootShutdown": shutdown},
        })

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
        if key == "packageQualification":
            write_json(destination, accepted)
        else:
            shutil.copyfile(path, destination)
        files[key] = {"file": name, "sha256": sha256(destination)}
    if files["package"]["sha256"] != package:
        raise ValueError("package bytes changed while staging proof")
    write_json(args.output / "package-receipt.json", {
        "schemaVersion": 1, "source": source, "platform": selected, "target": native_target,
        "workflow": workflow, **files, "desktop": {"sha256": desktop},
        "runtime": pin, "host": read_json(args.host),
    })


@contextmanager
def cuda_runtime_tools(inference, revision, evidence):
    # Load only the modules used by an unconfigured CUDA claim from the authenticated
    # Git tree. Neither a stale working file nor an untracked Python module can shadow it.
    paths = (
        "scripts/ci/__init__.py",
        "scripts/ci/model_proof_resources.py",
        "scripts/release/__init__.py",
        "scripts/release/veda_cuda_guard.py",
    )
    if "scripts" in sys.modules:
        raise ValueError("installed CUDA admission requires an isolated runtime module import")
    with tempfile.TemporaryDirectory(prefix="runtime-", dir=evidence) as temporary:
        root = Path(temporary)
        for name in paths:
            path = root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            contents = subprocess.check_output([
                "git", "--no-replace-objects", "-C", inference, "show", f"{revision}:{name}",
            ], timeout=30)
            path.write_bytes(contents)
        # Make this directory the only root of the package, including for lazy imports.
        (root / "scripts/__init__.py").touch()
        sys.path.insert(0, str(root))
        try:
            from scripts.ci import model_proof_resources
            from scripts.release import veda_cuda_guard

            yield model_proof_resources, veda_cuda_guard
        finally:
            sys.path.remove(str(root))
            for name in tuple(sys.modules):
                if name == "scripts" or name.startswith("scripts."):
                    del sys.modules[name]


@contextmanager
def claim_cuda_device(resources, guard, evidence, required_free_mib):
    rows = command("nvidia-smi.exe", "--query-gpu=index,uuid", "--format=csv,noheader,nounits")
    candidates = [(int(index), uuid.strip()) for index, uuid in csv.reader(rows.splitlines(), skipinitialspace=True)]
    if (not candidates or len({index for index, _ in candidates}) != len(candidates)
            or len({uuid for _, uuid in candidates}) != len(candidates)
            or any(index < 0 or not re.fullmatch(r"GPU-[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}", uuid)
                   for index, uuid in candidates)):
        raise ValueError("could not enumerate distinct physical NVIDIA GPUs")
    # The CLI supplies one total floor. The shared claim takes two positive components.
    # Reserve one byte and put the remainder in the estimate to preserve that exact floor.
    estimate = (required_free_mib << 20) - 1
    refusals = []
    for index, uuid in sorted(candidates, reverse=True):
        card_evidence = evidence / f"gpu-{index}"
        card_evidence.mkdir()
        policy = SimpleNamespace(
            cuda_device_uuid=uuid, deadline_seconds=2 * guard.MAX_SAMPLING_SECONDS,
            poll_millis=int(guard.BASELINE_INTERVAL_SECONDS * 1000),
            gpu_free_reserve_bytes=1, child_gpu_cap_bytes=estimate,
            claim_gpu_estimate=("installed-proof-required-free-mib", estimate),
        )
        with ExitStack() as lease:
            try:
                claim = lease.enter_context(resources.execution_claim(
                    "candle-cuda", policy, card_evidence, dict(os.environ),
                    constraints={"required_cuda_device_uuid": uuid, "required_cuda_physical_index": index},
                    abandon_wait=lambda _reason: True,
                ))
            except resources.CudaClaimRejected as error:
                reason = error.diagnostic.get("admission_error", error.diagnostic.get("abandoned_wait", str(error)))
                refusals.append(f"GPU {index}: {reason}")
                continue
            try:
                samples = read_json(card_evidence / "model-proof-admission-samples.json")
                if len(samples) != guard.BASELINE_SAMPLES:
                    raise ValueError("CUDA claim lacks its complete selected-card sample window")
                [device] = samples[-1]["devices"]
                if ((claim["device_uuid"], claim["physical_index"]) != (uuid, index)
                        or (device["uuid"], device["index"]) != (uuid, index)
                        or not guard.has_headroom(device, required_free_mib)):
                    raise ValueError("CUDA claim and its selected-card evidence disagree")
                yield device
            except BaseException as error:
                try:
                    lease.close()
                except Exception as release_error:
                    error.add_note(f"CUDA lease release also failed: {release_error}")
                raise
        if claim.get("lease_released") is not True:
            raise ValueError("CUDA claim did not confirm lease release")
        write_json(card_evidence / "selected-cuda-lease-release.json", {
            "deviceUuid": uuid,
            "physicalIndex": index,
            "leaseReleased": True,
            "releaseMetadataStatus": claim["release_metadata_verification"]["status"],
        })
        return
    raise ValueError("no CUDA device passed installer admission: " + "; ".join(refusals))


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
    with (
        cuda_runtime_tools(inference, pin["commit"], claim_dir) as (resources, cuda_guard),
        claim_cuda_device(resources, cuda_guard, claim_dir, args.required_free_mib) as device,
    ):
        build = read_json(proof.parent / receipt["packageQualification"]["file"])["cudaBuild"]
        uuid = device["uuid"]
        host, cuda_bin, version = cuda_execution_host(
            proof.parent, build["toolkitRelease"], build["minimumComputeCapability"], uuid,
        )
        write_json(evidence / "execution-host.json", {
            "schemaVersion": 1, "platform": "cuda", "source": receipt["source"], "runtime": pin,
            "packageReceiptSha256": sha256(proof), "selectedCudaUuid": uuid,
            "minimumComputeCapability": build["minimumComputeCapability"], "cudaToolkitVersion": version,
            **host,
        })
        environment = {
            **os.environ,
            "CUDA_VISIBLE_DEVICES": uuid,
            "DEVWORKS_PROOF_CUDA_GPU": uuid,
            "CUDA_PATH_V12_9": str(cuda_bin.parent),
            "PATH": os.pathsep.join((str(cuda_bin), os.environ.get("PATH", ""))),
        }
        write_json(evidence / "selected-cuda-device.json", device)
        storage = ["-ProfileStorageWork", args.profile_storage_work.resolve(strict=True)] if args.profile_storage_work else []
        subprocess.run([
            "pwsh.exe", "-NoProfile", "-File", Path(__file__).with_name("with-installed-cuda-proof.ps1"),
            "-PackageReceipt", proof, "-Procedure", args.procedure.resolve(strict=True), "-Evidence", evidence, *storage,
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
    receipt.add_argument("--build-evidence", type=Path)
    cuda = sub.add_parser("use-cuda")
    for name in ("package-receipt", "inference-checkout", "procedure", "evidence"):
        cuda.add_argument("--" + name, type=Path, required=True)
    cuda.add_argument("--required-free-mib", type=int, required=True)
    cuda.add_argument("--profile-storage-work", type=Path)
    args = parser.parse_args()
    if args.action == "schema":
        write_json(args.output, latest_migration())
    elif args.action == "host":
        write_json(args.output, native_host(args.platform, args.output.parent))
    elif args.action == "runtime-commit":
        print(runtime_pin(args.platform)["commit"])
    elif args.action == "use-cuda":
        use_cuda(args)
    else:
        if args.platform == "mlx" and not args.profile:
            parser.error("the MLX receipt requires the verified installed profile")
        if args.platform == "cuda" and not args.build_evidence:
            parser.error("the CUDA receipt requires the exact native build evidence")
        seal(args)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, RuntimeError, subprocess.SubprocessError) as error:
        message = "\n".join((str(error), *getattr(error, "__notes__", ())))
        sys.exit(message)
