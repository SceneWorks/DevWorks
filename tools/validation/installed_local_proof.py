#!/usr/bin/env python3
"""Prepare and seal DW-472 evidence without driving or changing the installed application."""

import argparse
from contextlib import closing
import csv
from decimal import Decimal, InvalidOperation
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import platform as host_platform
import plistlib
import re
import shutil
import sqlite3
import struct
import subprocess
import sys
import time
import zipfile
import zlib

ROOT = Path(__file__).resolve().parents[2]
CASE_PATH = Path(__file__).with_name("installed_local_cases.json")
CATALOG_PATH = ROOT / "crates/devworks-adapters/src/local_inference/official_snapshots.json"
NATIVE = {
    "mlx": ("aarch64-apple-darwin", "macos", "mlx", "mlx-llama"),
    "cuda": ("x86_64-pc-windows-msvc", "cuda", "candle", "candle-llama"),
}
ARTIFACT_KEYS = ("package", "lock", "sbom", "releaseEvidence", "packageQualification")
PACKAGE_NAMES = {"cuda": "DevWorks-Test-windows-x64.msi", "mlx": "DevWorks-apple-silicon.zip"}
RUNTIME_NAMES = {"cuda": "runtime-cuda", "mlx": "runtime-macos"}
PACKAGE_RESERVE = 1024**3
PROVIDER_CONTEXT_MEDIA = "application/vnd.devworks.provider-context+json"
MAX_TOOL_ARTIFACT_BYTES = 8 * 1024 * 1024
MAX_NATIVE_TOOL_ITEM_BYTES = 1024 * 1024


def require(condition, message):
    if not condition:
        raise ValueError(message)


def load(path):
    with path.open(encoding="utf-8") as handle:
        return json.load(handle)


def sha256(path):
    with path.open("rb") as handle:
        return stream_sha256(handle)


def stream_sha256(handle, prefix=b""):
    digest = hashlib.sha256(prefix)
    for data in iter(lambda: handle.read(1024 * 1024), b""):
        digest.update(data)
    return digest.hexdigest()


def text_id(value):
    return isinstance(value, str) and bool(re.fullmatch(r"[A-Za-z0-9_-]{1,128}", value))


def hex_id(value, size=64):
    return isinstance(value, str) and bool(re.fullmatch(rf"[a-f0-9]{{{size}}}", value))


def digest_json(value):
    encoded = json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False)
    return hashlib.sha256(encoded.encode("utf-8")).hexdigest()


def integer(value, minimum=0):
    return type(value) is int and value >= minimum


def checked_file(root, name):
    require(isinstance(name, str) and re.fullmatch(r"[A-Za-z0-9_.-]+", name)
            and name not in (".", ".."), "expected a simple evidence filename")
    path = root / name
    require(path.is_file() and path.resolve() == root.resolve() / name, f"missing or linked evidence: {name}")
    return path


def verify_file(root, witness):
    path = checked_file(root, witness["file"])
    require(hex_id(witness["sha256"]) and sha256(path) == witness["sha256"],
            f"evidence digest did not match: {path.name}")
    return path


def emit(path, value):
    if path is None:
        print(json.dumps(value, sort_keys=True, indent=2))
        return
    with path.open("x", encoding="utf-8", newline="\n") as handle:
        json.dump(value, handle, sort_keys=True, indent=2)
        handle.write("\n")


def verify_qualification(platform, paths, receipt, release):
    accepted = load(paths["packageQualification"])
    runtime_build = receipt["source"]
    native_target = receipt["target"]
    workflow = receipt["workflow"]
    migrations = release["migrations"]
    require(workflow["revision"] == runtime_build, "package workflow did not run the exact candidate")
    require(all(row["version"] == index and hex_id(row["checksum"])
                and integer(row["minimumReader"], 1) and integer(row["minimumWriter"], 1)
                for index, row in enumerate(migrations, 1)), "invalid shipped compatibility ledger")
    if platform == "cuda":
        qualified = accepted["qualification"]
        cuda_build = accepted["cudaBuild"]
        require((accepted["source"], accepted["workflowRevision"], str(accepted["runId"]), str(accepted["runAttempt"]))
                == (runtime_build, workflow["revision"], str(workflow["runId"]), str(workflow["runAttempt"]))
                and accepted["architecture"] == qualified["architecture"] == "x64"
                and accepted["signing"] == "unsigned"
                and accepted["installer"]["sha256"] == receipt["package"]["sha256"]
                and accepted["payload"]["devworks-desktop.exe"] == receipt["desktop"]["sha256"]
                and (qualified["runtimeBuild"], qualified["runtimeTarget"]) == (runtime_build, native_target)
                and qualified["schemaVersion"] == migrations[-1]["version"] and qualified["migrations"] == migrations
                and qualified["localInference"] == release["localInference"]
                and qualified["scope"] == "per-user"
                and qualified["startShortcutOpenedAndClosedCleanly"] is True
                and qualified["renderedAndClosedCleanly"] is True and qualified["uninstallPreservedProfile"] is True
                and re.fullmatch(r"[1-9][0-9]*\.[0-9]+", cuda_build["minimumComputeCapability"])
                and re.fullmatch(r"[1-9][0-9]*\.[0-9]+\.[0-9]+", cuda_build["toolkitVersion"])
                and cuda_build["toolkitVersion"].rsplit(".", 1)[0] == cuda_build["toolkitRelease"],
                "MSI qualification did not bind the native boot, exact workflow and executable")
        with paths["package"].open("rb") as installer:
            require(installer.read(8) == bytes.fromhex("d0cf11e0a1b11ae1") and paths["package"].stat().st_size > 512,
                    "expected a native MSI package")
        return
    boot = accepted["boot"]
    require(accepted["source"] == runtime_build and accepted["workflow"] == workflow
            and accepted["target"] == native_target and accepted["macQualificationSigning"] == "ad-hoc"
            and accepted["archiveSha256"] == receipt["package"]["sha256"]
            and accepted["archiveBytes"] == paths["package"].stat().st_size
            and accepted["lockSha256"] == receipt["lock"]["sha256"]
            and accepted["desktop"]["sha256"] == receipt["desktop"]["sha256"]
            and (boot["runtimeBuild"], boot["runtimeTarget"]) == (runtime_build, native_target)
            and boot["renderedAndClosedCleanly"] is True and boot["latestBootShutdown"] == "Clean"
            and boot["migrations"] == migrations and accepted["localInference"] == release["localInference"],
            "app archive qualification did not bind the native boot, exact workflow and executable")
    prefix = "DevWorks.app/Contents"
    with zipfile.ZipFile(paths["package"]) as archive:
        members = archive.namelist()
        require(len(set(members)) == len(members), "duplicate path in native app archive")
        for key, executable in (("desktop", "devworks-desktop"), ("worker", "devworks-pdf-worker")):
            expected = f"{prefix}/MacOS/{executable}"
            row = accepted[key]
            require(row["path"] == expected and archive.getinfo(expected).file_size == row["bytes"],
                    "app archive installs different native executable paths")
            with archive.open(expected) as handle:
                header = handle.read(8)
                require(header == bytes.fromhex("cffaedfe0c000001"), "app archive is missing an arm64 Mach-O executable")
                require(stream_sha256(handle, header) == row["sha256"],
                        "app archive installs different executable bytes")
        with archive.open(f"{prefix}/Resources/notices/Cargo.lock") as handle:
            require(stream_sha256(handle) == receipt["lock"]["sha256"],
                    "app archive contains a different lockfile")
        info = plistlib.loads(archive.read(f"{prefix}/Info.plist"))
        require(info["CFBundlePackageType"] == "APPL" and info["CFBundleExecutable"] == "devworks-desktop"
                and info["LSMinimumSystemVersion"] == "26.2"
                and f"{prefix}/_CodeSignature/CodeResources" in members,
                "expected the qualified Apple Silicon app bundle")


def checked_package(path):
    receipt = load(path)
    require(receipt["schemaVersion"] == 1, "unexpected package receipt revision")
    platform = receipt["platform"]
    require(platform in NATIVE, "expected a native local-model package")
    target, catalog_platform, backend, provider = NATIVE[platform]
    source = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    require((receipt["source"], receipt["target"]) == (source, target),
            "package does not match the qualification checkout and target")
    workflow = receipt["workflow"]
    for key in ("runId", "runAttempt"):
        require(str(workflow[key]).isdigit() and int(workflow[key]) > 0, "invalid package workflow identity")
    require(hex_id(workflow["revision"], 40), "invalid package workflow revision")
    require(hex_id(receipt["desktop"]["sha256"]), "missing installed executable digest")
    paths = {key: verify_file(path.parent, receipt[key]) for key in ARTIFACT_KEYS}
    require(paths["package"].name == PACKAGE_NAMES[platform],
            "unexpected package type")
    runtime = receipt["runtime"]
    require(hex_id(runtime["commit"], 40) and re.fullmatch(r"runtime-\d{4}\.\d{2}\.\d+", runtime["tag"]),
            "expected an immutable final runtime tag")
    candidate_lock = ROOT / "Cargo.lock"
    require(receipt["lock"]["sha256"] == sha256(candidate_lock), "packaged Cargo lock differs from the checkout")
    lock = paths["lock"].read_text(encoding="utf-8")
    pins = set(re.findall(r'(?m)^source = "git\+https://github\.com/SceneWorks/inference\?tag=([^"#]+)#([a-f0-9]{40})"$', lock))
    require(pins == {(runtime["tag"], runtime["commit"])}, "runtime pin differs from the packaged Cargo lock")
    release = load(paths["releaseEvidence"])
    require((release["build"], release["target"]) == (source, target) and bool(release["migrations"]),
            "installed release identity differs from the package")
    catalog = release["localInference"]["catalog"]
    require((catalog["platform"], catalog["backend"]) == (catalog_platform, backend)
            and provider in catalog["text_llm_ids"]
            and not catalog["generator_ids"] and not catalog["audio_backend"],
            "installed application is missing the expected native LLM-only catalog")
    sbom = load(paths["sbom"])
    components = {component["name"] for component in sbom["components"]}
    other = RUNTIME_NAMES["mlx" if platform == "cuda" else "cuda"]
    require(sbom["bomFormat"] == "CycloneDX" and RUNTIME_NAMES[platform] in components
            and not components & {other, "candle-gen-catalog", "candle-audio-catalog",
                                  "mlx-gen-catalog", "mlx-audio-catalog"},
            "package SBOM does not describe only the selected LLM runtime")
    verify_qualification(platform, paths, receipt, release)
    host = receipt["host"]
    require(bool(host["os"]) and host["architecture"] == ("arm64" if platform == "mlx" else "x64")
            and integer(host["memoryBytes"], 1)
            and type(host["interactiveSession"]) is bool
            and all(integer(host["freeBytes"][key]) for key in ("package", "profile", "weights")),
            "missing package host identity")
    if platform == "cuda":
        require(bool(host["gpus"]) and all(
            gpu["uuid"].startswith("GPU-") and bool(gpu["name"]) and bool(gpu["driver"])
            and integer(gpu["memoryBytes"], 1) and integer(gpu["freeMemoryBytes"])
            and gpu["freeMemoryBytes"] <= gpu["memoryBytes"] for gpu in host["gpus"]),
            "missing CUDA inventory for the package host")
    else:
        require(bool(host["chip"]) and bool(host["hardwareModel"]), "missing Apple Silicon identity")
    return receipt


def case_plan(platform):
    spec = load(CASE_PATH)
    catalog = load(CATALOG_PATH)
    backend = NATIVE[platform][2]
    for case in spec["cases"]:
        if "model" not in case:
            continue
        model, build = case["model"], case["build"]
        [snapshot] = [row for row in catalog["snapshots"]
                      if (row["backend"], row["model"], row["build"]) == (backend, model, build)]
        artifact = catalog["artifacts"][snapshot["artifact"]]
        case["snapshot"] = {
            "identity": snapshot["identity"],
            "loadFloor": snapshot["estimated_load_floor"],
            **{key: artifact[key] for key in ("repository", "revision", "manifest_sha256", "total_bytes", "subfolder")},
        }
        efforts = catalog["capabilities"][model]["efforts"]
        case["requiredEfforts"] = ["Default", *efforts] if case["scope"] == "full" else [spec["shortEffort"]]
    return spec


def preflight(args):
    package = checked_package(args.package_receipt)
    emit(args.output, {
        "schemaVersion": 1, "kind": "DW-591Preflight", "learnedCasesObserved": 0,
        "packageReceiptSha256": sha256(args.package_receipt), "source": package["source"],
        "platform": package["platform"], "runtime": package["runtime"],
        "caseDefinitionSha256": sha256(CASE_PATH), "snapshotCatalogSha256": sha256(CATALOG_PATH),
        "cases": case_plan(package["platform"])["cases"],
    })


def image_fixture():
    """A deterministic PNG whose red square can be described without private data."""
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    rows = bytearray()
    for y in range(128):
        rows.append(0)
        for x in range(128):
            rows.extend((226, 24, 36) if 32 <= x < 96 and 32 <= y < 96 else (248, 248, 248))
    pixels = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", 128, 128, 8, 2, 0, 0, 0))
    return pixels + chunk(b"IDAT", zlib.compress(rows, 9)) + chunk(b"IEND", b"")


def execution_host(args, package):
    platform = package["platform"]
    if platform == "cuda":
        gpu_uuid = args.gpu_uuid
        require(isinstance(gpu_uuid, str) and bool(re.fullmatch(r"GPU-[A-Fa-f0-9-]+", gpu_uuid)),
                "supply the held NVIDIA GPU UUID")
        require(host_platform.system() == "Windows" and os.environ.get("DEVWORKS_PROOF_CUDA_GPU") == gpu_uuid
                and os.environ.get("CUDA_VISIBLE_DEVICES") == gpu_uuid and args.execution_host is not None,
                "prepare under the Windows installed qualification wrapper's selected device lease")
        host = load(args.execution_host)
        cuda_build = load(verify_file(args.package_receipt.parent, package["packageQualification"]))["cudaBuild"]
        require((host["schemaVersion"], host["source"], host["platform"], host["runtime"], host["packageReceiptSha256"],
                 host["selectedCudaUuid"]) == (1, package["source"], platform, package["runtime"],
                                                sha256(args.package_receipt), gpu_uuid)
                and host["architecture"] == "x64" and host["hostname"] == host_platform.node()
                and host["minimumComputeCapability"] == cuda_build["minimumComputeCapability"]
                and host["cudaToolkitVersion"].rsplit(".", 1)[0] == cuda_build["toolkitRelease"],
                "execution host receipt differs from this installation or GPU lease")
        [recorded] = [row for row in host["gpus"] if row["uuid"] == gpu_uuid]
        sample = subprocess.check_output([
            "nvidia-smi", "--id", gpu_uuid, "--query-gpu=uuid,name,driver_version,memory.total,memory.free,compute_cap",
            "--format=csv,noheader,nounits",
        ], text=True, timeout=20)
        [(selected, name, driver, memory, free_memory, capability)] = csv.reader(sample.splitlines(), skipinitialspace=True)
        require((selected, name, driver, int(memory) * 1024**2, capability)
                == (gpu_uuid, recorded["name"], recorded["driver"], recorded["memoryBytes"], recorded["computeCapability"])
                and tuple(map(int, capability.split("."))) >= tuple(map(int, host["minimumComputeCapability"].split("."))),
                "selected live GPU differs from the installed-wrapper evidence")
        device = {"uuid": selected, "name": name, "driver": driver,
                  "memoryBytes": int(memory) * 1024**2, "freeMemoryBytes": int(free_memory) * 1024**2,
                  "computeCapability": recorded["computeCapability"]}
    else:
        require(args.gpu_uuid is None and args.execution_host is None and host_platform.system() == "Darwin"
                and host_platform.machine() == "arm64", "prepare on the native Apple Silicon execution host")
        def native(*argv):
            return subprocess.check_output(argv, encoding="utf-8", timeout=30).strip()

        chip = native("sysctl", "-n", "machdep.cpu.brand_string")
        hardware = native("sysctl", "-n", "hw.model")
        host = {
            "os": "macOS " + native("sw_vers", "-productVersion") + " (" + native("sw_vers", "-buildVersion") + ")",
            "architecture": "arm64", "memoryBytes": int(native("sysctl", "-n", "hw.memsize")),
            "interactiveSession": Path("/dev/console").stat().st_uid == os.getuid(),
            "accessibilityTrusted": native("swift", "-e", "import ApplicationServices; print(AXIsProcessTrusted())") == "true",
        }
        device = {"chip": chip, "hardwareModel": hardware}
    require(bool(host["os"]) and integer(host["memoryBytes"], 1) and host["interactiveSession"] is True,
            "the execution host does not have a qualified interactive desktop")
    identity = {key: host[key] for key in ("os", "architecture", "memoryBytes", "interactiveSession")}
    identity["hostnameSha256"] = digest_json(host_platform.node())
    if platform == "mlx":
        identity["accessibilityTrusted"] = host["accessibilityTrusted"]
    else:
        identity["wrapperReceiptSha256"] = sha256(args.execution_host)
        identity["cudaToolkitVersion"] = host["cudaToolkitVersion"]
    return identity, device


def prepare(args):
    package = checked_package(args.package_receipt)
    platform = package["platform"]
    host, device = execution_host(args, package)
    free = {label: shutil.disk_usage(volume).free for label, volume in
            (("profile", args.profile_volume), ("weights", args.weights_volume), ("staging", args.staging_volume))}
    spec = case_plan(platform)
    for case in spec["cases"]:
        if "snapshot" in case:
            size = case["snapshot"]["total_bytes"]
            same_volume = os.stat(args.weights_volume).st_dev == os.stat(args.staging_volume).st_dev
            weights_required = size * (2 if same_volume else 1) + PACKAGE_RESERVE
            case["diskCheck"] = {"weightsRequiredBytes": weights_required, "stagingRequiredBytes": size + PACKAGE_RESERVE,
                                 "ready": free["weights"] >= weights_required and free["staging"] >= size + PACKAGE_RESERVE
                                 and free["profile"] >= PACKAGE_RESERVE}
    args.output.mkdir()
    fixture = args.output / "authorized-red-square.png"
    fixture.write_bytes(image_fixture())
    prompt = args.output / "coordinator-input.txt"
    lines = [
        f"Workstream {index:03d}. The owner accepted the inventory comparison. The next activity is to reconcile "
        "the access assumptions, record the observed evidence, and ask the reviewer to confirm release readiness. "
        "Keep proposal, measured result, and open dependency separate."
        for index in range(1, 241)
    ]
    prompt.write_bytes((
        "Prepare a coordinator handoff for this synthetic project. Identify the recurring blocker and the next two "
        "actions in no more than three sentences. Do not start a tool or perform the actions.\n\n"
        + "\n".join(lines) + "\n"
    ).encode("utf-8"))
    release = load(checked_file(args.package_receipt.parent, package["releaseEvidence"]["file"]))
    emit(args.output / "plan.json", {
        **spec, "kind": "DW-472Plan", "source": package["source"], "platform": platform,
        "runtime": package["runtime"], "packageReceiptSha256": sha256(args.package_receipt),
        "installedExecutableSha256": package["desktop"]["sha256"], "device": device, "executionHost": host,
        "migrations": release["migrations"],
        "caseDefinitionSha256": sha256(CASE_PATH), "snapshotCatalogSha256": sha256(CATALOG_PATH),
        "freeBytesAtPreparation": free,
        "fixtures": [{"file": path.name, "sha256": sha256(path)} for path in (fixture, prompt)],
    })
    print(sha256(args.output / "plan.json"))


def checked_plan(path, digest):
    require(hex_id(digest) and sha256(path) == digest, "frozen plan digest did not match")
    plan = load(path)
    require(plan["kind"] == "DW-472Plan" and plan["schemaVersion"] == 1
            and plan["caseDefinitionSha256"] == sha256(CASE_PATH)
            and plan["snapshotCatalogSha256"] == sha256(CATALOG_PATH), "case or snapshot catalogue changed")
    for fixture in plan["fixtures"]:
        verify_file(path.parent, fixture)
    expected = case_plan(plan["platform"])
    require(plan["scopes"] == expected["scopes"]
            and plan["minimumRenderedPlusReservedTokens"] == expected["minimumRenderedPlusReservedTokens"]
            and [{key: value for key, value in case.items() if key != "diskCheck"} for case in plan["cases"]]
            == expected["cases"], "cases differ from the reviewed native plan")
    return plan


def require_execution_scope(plan):
    require(plan["executionHost"]["hostnameSha256"] == digest_json(host_platform.node())
            and (plan["platform"] != "cuda" or os.environ.get("DEVWORKS_PROOF_CUDA_GPU") == plan["device"]["uuid"]),
            "capture is outside the prepared execution host or CUDA lease")


def verify_snapshot(args):
    plan = checked_plan(args.plan, args.plan_sha256)
    require_execution_scope(plan)
    [case] = [row for row in plan["cases"] if row["id"] == args.case and "snapshot" in row]
    expected = case["snapshot"]
    source = load(CATALOG_PATH)
    [snapshot] = [row for row in source["snapshots"] if row["identity"] == expected["identity"]]
    artifact = source["artifacts"][snapshot["artifact"]]
    root = args.snapshot
    require(root.name == expected["identity"] and root.resolve() == root.absolute(),
            "select the exact installed snapshot directory")
    paths = {str(PurePosixPath(name).relative_to(artifact["subfolder"] or "."))
             for name, _, _ in artifact["files"]}
    directories = {str(parent) for name in paths for parent in PurePosixPath(name).parents if str(parent) != "."}
    files = set()
    for directory, subdirs, names in os.walk(root):
        for name in subdirs + names:
            path = Path(directory) / name
            relative = path.relative_to(root).as_posix()
            require(path.resolve() == path.absolute(), "linked or redirected snapshot member")
            if path.is_dir():
                require(relative in directories, "unexpected directory in installed snapshot")
            else:
                files.add(relative)
    require(files == paths, "installed snapshot file inventory differs from the official catalogue")
    for name, size, digest in artifact["files"]:
        path = root / PurePosixPath(name).relative_to(artifact["subfolder"] or ".")
        require(path.is_file() and path.stat().st_size == size and sha256(path) == digest,
                f"installed snapshot does not match catalogue member: {name}")
    emit(args.output, {"kind": "DW-472Snapshot", "case": args.case, "planSha256": args.plan_sha256,
                       "snapshot": expected["identity"], "artifactRevision": expected["revision"],
                       "catalogSha256": plan["snapshotCatalogSha256"], "fileCount": len(files),
                       "verifiedBytes": artifact["total_bytes"], "verifiedAtMs": time.time_ns() // 1_000_000})


def coordinator_purpose(database, attempt_id, dispatch, boot):
    if not isinstance(dispatch, dict) or type(dispatch.get("implementation")) is not bool:
        return None
    ids = tuple(dispatch.get(key) for key in ("root_id", "execution_id", "assignment_id"))
    if not all(text_id(value) for value in (*ids, dispatch.get("turn_id"), boot)):
        return None
    # The ledger calls both native Work and ordinary chat Conversation. The admitted
    # dispatch records the original purpose even if the execution later moves to implementation.
    execution = database.execute("""
        SELECT 1 FROM usage_attempts u
        JOIN executions e ON e.id = u.execution_id AND e.root_id = u.execution_root_id
        JOIN router_requests r ON r.request_id = u.request_id AND r.operation_id = u.operation_id
            AND r.session_id = u.session_id AND r.purpose = u.purpose
        JOIN operations o ON o.id = r.operation_id AND o.root_id = e.root_id
            AND o.capability = 'router.request'
        WHERE u.attempt_id = ? AND e.root_id = ? AND e.id = ? AND u.assignment_id = ?
            AND e.boot_id = ? AND u.purpose = 'Conversation'
            AND u.role IN ('FeatureCoordinator', 'IssueCoordinator')
    """, (attempt_id, *ids, boot)).fetchone()
    if execution is None:
        return None
    return "Implementation" if dispatch["implementation"] else "Planning"


def read_attempt(database, attempt_id, materials=None):
    require(text_id(attempt_id), "invalid attempt ID")
    attempt = database.execute("""
        SELECT a.attempt_id, a.request_id, a.session_id, a.connection_id, a.endpoint_profile, a.catalog_model_id,
               a.provider_model_id, a.purpose, a.state, a.execution_root_id, a.created_at, a.pricing_snapshot_json,
               b.classification, b.priced_micro_usd, b.monetary_complete, b.local_quiescent, b.unknown_tail, b.summary_json
        FROM usage_attempts a JOIN usage_attempt_balances b USING(attempt_id) WHERE a.attempt_id = ?
    """, (attempt_id,)).fetchone()
    require(attempt is not None, f"attempt missing from installed profile: {attempt_id}")
    row = dict(attempt)
    admitted = json.loads(row.pop("pricing_snapshot_json"))
    summary = json.loads(row.pop("summary_json"))
    native = admitted.get("selection", {}).get("NativeGeneration", {})
    row.update(
        boot=admitted.get("admitted_boot_id"), processId=(admitted.get("host_process") or {}).get("pid"),
        contextEpoch=admitted.get("context_epoch"), requestedEffort=native.get("requested_effort"),
        effectiveEffort=native.get("effective_effort"), outcome=summary.get("outcome"),
        finishedAtMs=summary.get("finished_at_ms"), cancellationRequested=summary.get("cancellation_requested"),
    )
    purpose = coordinator_purpose(database, attempt_id, admitted.get("dispatch"), row["boot"])
    if purpose:
        row["coordinatorPurpose"] = purpose
    observation = database.execute("""
        SELECT observation_key, payload_json FROM usage_observations WHERE attempt_id = ?
        ORDER BY sequence DESC LIMIT 1
    """, (attempt_id,)).fetchone()
    quantities = summary.get("meter", {}).get("quantities", {})
    row["usage"] = {key: quantities.get(key) for key in ("input_tokens", "output_tokens", "cached_read_tokens")}
    row["usageObservation"] = observation["observation_key"] if observation else None
    if observation and observation["observation_key"] == "embedded-local-final":
        quantities = json.loads(observation["payload_json"])["quantities"]
        row["renderedPromptTokens"] = quantities.get("input_tokens")
    result = database.execute("""
        SELECT id, payload_json FROM events
        WHERE aggregate_kind = 'provider_result' AND aggregate_id = ? AND kind = 'ProviderResultRecorded'
    """, (attempt_id,)).fetchall()
    require(len(result) <= 1, f"duplicate provider result for attempt: {attempt_id}")
    body = json.loads(result[0]["payload_json"]) if result else {}
    require(not body or body["attemptId"] == attempt_id, "provider result has a different attempt ID")
    if materials is not None:
        completed_calls = {}
        materials[attempt_id] = (body, completed_calls)
    row["providerResultId"] = result[0]["id"] if result else None
    row["effectiveOutputReservationTokens"] = body.get("effectiveOutputReservationTokens")
    row["sourceContextSha256"] = digest_json(body["sourceContext"]) if body.get("sourceContext") else None
    row["providerAccountRevision"] = (body.get("binding") or {}).get("accountRevision")
    row["toolResultDigests"] = (body.get("evalContext") or {}).get("toolResults", [])
    row["faults"] = [fault for fault in body.get("faults", []) if isinstance(fault, str)
                     and re.fullmatch(r"[A-Za-z0-9_]+:[A-Za-z0-9_-]+", fault)]
    replies = database.execute("""
        SELECT o.id, json_extract(o.payload_json,'$.thinkingOffModel') AS thinking_off_model,
               json_extract(o.payload_json,'$.userEntryId') AS user_entry_id,
               json_extract(o.payload_json,'$.outputSchema.schemaId') AS schema_id,
               json_extract(o.payload_json,'$.outputSchema.revision') AS schema_revision,
               json_extract(o.payload_json,'$.outputSchema.sha256') AS schema_sha256,
               max(CASE WHEN o.state = 'ObservedComplete' AND a.state = 'ObservedComplete' AND (
                   (json_extract(entry.value,'$.replySettlement.kind') = 'WorkspaceReplyCompleted'
                    AND json_extract(entry.value,'$.replySettlement.attemptId') = ?)
                   OR (json_extract(entry.value,'$.reconciliation.evidence.kind') = 'WorkspaceReplyCompleted'
                       AND json_extract(entry.value,'$.reconciliation.evidence.attemptId') = ?)
               ) THEN 1 ELSE 0 END) AS completed
        FROM operations o JOIN operation_attempts a ON o.id = a.operation_id
        JOIN json_each(a.observations_json) AS entry
        WHERE o.capability = 'workspace.reply' AND json_extract(o.payload_json,'$.sessionId') = ? AND entry.type = 'object'
          AND (json_extract(entry.value,'$.requestId') = ?
               OR json_extract(entry.value,'$.replySettlement.attemptId') = ?
               OR json_extract(entry.value,'$.reconciliation.evidence.attemptId') = ?)
        GROUP BY o.id
    """, (attempt_id, attempt_id, row["session_id"], row["request_id"], attempt_id, attempt_id)).fetchall()
    require(len(replies) <= 1, f"attempt was bound to multiple owner replies: {attempt_id}")
    row["ownerReply"] = dict(replies[0]) if replies else None
    if row["ownerReply"]:
        observe_owner_content(database, row)
    row["stopOperationIds"] = [stop["id"] for stop in database.execute("""
        SELECT id FROM operations WHERE capability = 'runs.stop' AND root_id = ?
          AND created_at BETWEEN ? AND ? ORDER BY created_at, id
    """, (row["execution_root_id"], row["created_at"], row["finishedAtMs"]))]
    row["toolCalls"] = []
    for tool in database.execute("""
        SELECT c.native_call_id, c.ordinal, c.capability_id, c.call_seq, c.response_seq, c.outcome, c.operation_id,
               t.payload_json, r.payload_json AS response_json
        FROM session_tool_calls c JOIN transcript_chunks t ON c.session_id = t.session_id AND c.call_seq = t.seq
        LEFT JOIN transcript_chunks r ON c.session_id = r.session_id AND c.response_seq = r.seq
          AND r.kind = 'ToolResponseRecorded'
        WHERE c.session_id = ? AND c.attempt_id = ? AND t.kind = 'ToolCallRecorded' ORDER BY c.ordinal
    """, (row["session_id"], attempt_id)):
        tool = dict(tool)
        recorded = json.loads(tool.pop("payload_json"))["toolCall"]
        arguments = recorded["arguments"]
        # Native call IDs and ArtifactRef fields here are ASCII IDs, digests and application/json.
        tool["bindingSha256"] = digest_json(["native-tool-call-arguments", tool["native_call_id"], arguments])
        response = json.loads(tool.pop("response_json") or "null")
        tool["textResultSha256s"] = []
        require(recorded["call"]["nativeCallId"] == tool["native_call_id"]
                and recorded["call"]["attemptId"] == attempt_id and int(recorded["call"]["ordinal"]) == tool["ordinal"],
                "projected tool call differs from the transcript")
        if tool["response_seq"] is not None:
            require(response and response["call"] == recorded["call"] and response["outcome"]["kind"] == tool["outcome"],
                    "projected tool outcome differs from the transcript")
            if tool["outcome"] == "Completed":
                artifacts = response["outcome"]["artifacts"]
                tool["textResultSha256s"] = [artifact["sha256"] for artifact in artifacts
                                             if (artifact["mediaType"] == "application/json" or
                                                 artifact["mediaType"].startswith("text/")) and hex_id(artifact["sha256"])]
                if materials is not None:
                    completed_calls[tool["call_seq"]] = (recorded, artifacts)
        row["toolCalls"].append(tool)
    return row


def proof_json(data):
    def object_from_pairs(pairs):
        result = dict(pairs)
        require(len(pairs) == len(result), "tool proof contains duplicate JSON fields")
        return result

    try:
        return json.loads(data, object_pairs_hook=object_from_pairs, parse_float=Decimal,
                          parse_constant=lambda _: require(False, "tool proof contains a non-JSON number"))
    except InvalidOperation as error:
        raise ValueError("tool proof contains a decimal outside the supported range") from error


def same_proof_json(left, right):
    if type(left) is not type(right):
        return False
    if isinstance(left, dict):
        return left.keys() == right.keys() and all(same_proof_json(value, right[key]) for key, value in left.items())
    if isinstance(left, list):
        return len(left) == len(right) and all(same_proof_json(a, b) for a, b in zip(left, right))
    if isinstance(left, Decimal):
        return left == right and left.is_signed() == right.is_signed()
    return left == right


def read_host_tool_artifact(database, profile, reference, media_type, max_bytes=MAX_TOOL_ARTIFACT_BYTES):
    require(isinstance(reference, dict)
            and set(reference) == {"artifactId", "versionId", "sha256", "byteLength", "mediaType"}
            and text_id(reference["artifactId"]) and text_id(reference["versionId"])
            and hex_id(reference["sha256"]) and reference["mediaType"] == media_type,
            "invalid tool proof artifact reference")
    row = database.execute("""
        SELECT a.provenance_json, v.source_json, b.digest, b.generation, b.byte_count, b.relative_path
        FROM artifacts a JOIN artifact_versions v ON v.artifact_id = a.id
        JOIN blobs b ON b.digest = v.blob_digest
        JOIN actors h ON h.id = json_extract(a.provenance_json,'$.producedBy') AND h.kind = 'host'
        WHERE a.id = ? AND v.id = ? AND v.media_type = ? AND a.state = 'Live'
          AND v.deleted_at IS NULL AND b.state = 'Present'
    """, (reference["artifactId"], reference["versionId"], media_type)).fetchone()
    require(row is not None and row["digest"] == reference["sha256"]
            and integer(row["byte_count"], 1) and row["byte_count"] <= max_bytes
            and str(row["byte_count"]) == reference["byteLength"] and text_id(row["generation"]),
            "tool proof artifact did not match its stored version")
    digest = row["digest"]
    relative = PurePosixPath("artifacts", "sha256", digest[:2], f'{digest}.{row["generation"]}')
    path = profile.joinpath(*relative.parts)
    require(row["relative_path"] == relative.as_posix()
            and path.is_file() and path.resolve() == profile.resolve().joinpath(*relative.parts),
            "tool proof artifact is missing or linked")
    with path.open("rb") as handle:
        data = handle.read(row["byte_count"] + 1)
    require(len(data) == row["byte_count"] and hashlib.sha256(data).hexdigest() == digest,
            "tool proof artifact bytes did not match their stored digest")
    provenance, source = proof_json(row["provenance_json"]), proof_json(row["source_json"])
    require(provenance["principalKind"] == source["principalKind"] == "Host"
            and provenance["producedBy"] == source["producedBy"], "tool proof artifact lacks host provenance")
    return proof_json(data.decode("utf-8")), provenance["derived"], source["source"]


def recorded_tool_wire_name(database, profile, reference, producer, binding):
    native, provenance, source = read_host_tool_artifact(
        database, profile, reference, "application/json", MAX_NATIVE_TOOL_ITEM_BYTES)
    require(provenance["kind"] == "ProviderEvidence" and provenance["sessionId"] == producer["session_id"]
            and provenance["attemptId"] == producer["attempt_id"] and provenance["requestId"] == producer["request_id"]
            and bool(binding) and same_proof_json(provenance["nativeBinding"], binding)
            and source == {"kind": "ProviderOutput", "attemptId": producer["attempt_id"], "requestId": producer["request_id"]},
            "native tool alias does not bind the exact producer request")
    require(isinstance(native, dict), "recorded native tool alias missing")
    function = native.get("function")
    name = native.get("name", function.get("name") if isinstance(function, dict) else None)
    require(isinstance(name, str) and 1 <= len(name.encode("utf-8")) <= 128, "recorded native tool alias missing")
    return name


def materialized_tool_text(context, call_id, arguments, wire_name):
    require(type(context["version"]) is int and context["version"] == 1, "unsupported tool proof provider context")
    blocks = [(message["role"], block) for message in context["messages"] for block in message["content"]
              if block.get("callId") == call_id and block["kind"] in ("ToolCall", "ToolResult")]
    require(len(blocks) == 2, "provider context does not carry one exact tool call and response")
    (call_role, call), (result_role, result) = blocks
    require((call_role, call["kind"], result_role, result["kind"]) == ("Assistant", "ToolCall", "User", "ToolResult")
            and call["arguments"] == arguments and call.get("wireName") == wire_name
            and result["isError"] is False and not result.get("operationId")
            and len(result["content"]) == 1, "provider context does not carry the exact successful tool exchange")
    [content] = result["content"]
    require(set(content) == {"kind", "text"} and content["kind"] == "Text" and isinstance(content["text"], str),
            "provider context does not carry an exact tool result text block")
    return content["text"]


def coordinator_tool_witness(database, profile, producer, continuation, recorded, raw_ref, producer_binding, receipt,
                             captured_attempts):
    [call] = producer["toolCalls"]
    session, attempt_id = producer["session_id"], producer["attempt_id"]
    binding = receipt["binding"]
    workspace_reply = continuation["ownerReply"]["id"]
    require(receipt["sessionId"] == session and receipt["attemptId"] == continuation["attempt_id"]
            and bool(binding) and integer(receipt["turnStartSequence"]), "provider receipt does not bind the tool response")
    context, context_provenance, context_source = read_host_tool_artifact(
        database, profile, receipt["sourceContext"], PROVIDER_CONTEXT_MEDIA)
    context_kind, observed_seq = context_provenance["kind"], context_provenance["observedSequence"]
    expected_source = {"kind": context_kind, "sessionId": session, "binding": binding, "observedSequence": observed_seq}
    if context_kind == "ProviderTurnContinuation":
        require(text_id(context_provenance.get("attemptId")), "provider context lacks its producing attempt")
        expected_source["attemptId"] = context_provenance["attemptId"]
    require(context_kind in ("ProviderTurnContinuation", "ProviderOperationUpdateContext")
            and context_provenance["workspaceReply"] == workspace_reply
            and integer(observed_seq) and observed_seq <= receipt["turnStartSequence"]
            and same_proof_json(context_source, expected_source)
            and all(same_proof_json(context_provenance.get(key), value) for key, value in expected_source.items()),
            "materialized provider context does not bind the exact tool session and response")
    # A later native window can publish a fresh context that still carries this exact result.
    if context_kind == "ProviderTurnContinuation" and context_provenance["attemptId"] != attempt_id:
        prior_id = context_provenance["attemptId"]
        prior = captured_attempts.get(prior_id) or read_attempt(database, prior_id)
        require(prior["attempt_id"] == prior_id and prior["session_id"] == session
                and (prior["ownerReply"] or {}).get("id") == workspace_reply and prior["state"] == "Settled"
                and integer(prior["created_at"], producer["finishedAtMs"])
                and integer(prior["finishedAtMs"], prior["created_at"])
                and prior["finishedAtMs"] <= continuation["created_at"],
                "the provider context predecessor is outside the exact owner reply and tool interval")
    require(integer(call["response_seq"], call["call_seq"] + 1) and call["response_seq"] <= observed_seq,
            "materialized provider context does not include the tool response sequence")
    require(recorded["capabilityId"] == call["capability_id"]
            and recorded["call"] == {"attemptId": attempt_id, "nativeCallId": call["native_call_id"],
                                     "ordinal": str(call["ordinal"])},
            "tool call or capability differs from the transcript")
    mode, operation = call["capability_id"].split("/", 1)
    raw, raw_provenance, raw_source = read_host_tool_artifact(database, profile, raw_ref, "application/json")
    observation = raw_provenance["coordinatorObservation"]
    require(raw_provenance["kind"] == "ToolResult" and raw_provenance["sessionId"] == session
            and raw_provenance["call"] == recorded["call"]
            and raw_source == {"kind": "ToolResult", "sessionId": session, "attemptId": attempt_id,
                               "nativeCallId": call["native_call_id"]}
            and set(observation) == {"operation", "outcomeKind", "observedAtMs"}
            and observation["operation"] == operation
            and isinstance(observation["observedAtMs"], str)
            and re.fullmatch(r"0|[1-9][0-9]{0,18}", observation["observedAtMs"])
            and int(observation["observedAtMs"]) <= 2**63 - 1,
            "raw coordinator tool result does not bind the exact host observation")
    require(isinstance(raw, dict) and "coordinatorEvidence" not in raw,
            "raw tool result contains a coordinator evidence field")
    if observation["outcomeKind"] == "ObservedResult":
        confirmed = mode != "devworks-command" and raw["kind"] == "Result" and raw["result"]["kind"] == operation
    else:
        confirmed = (observation["outcomeKind"] == "ToolAttempt" and mode != "devworks-query"
                     and raw["kind"] == "Recorded" and raw["receipt"]["decision"]["kind"] in ("Applied", "NoChange", "Accepted"))
    require(confirmed, "raw coordinator tool result does not confirm the selected operation")
    wire_name = recorded_tool_wire_name(database, profile, recorded["nativeItem"], producer, producer_binding)
    text = materialized_tool_text(context, call["native_call_id"], recorded["arguments"], wire_name)
    materialized = proof_json(text)
    expected_evidence = {"sessionId": session, "observation": observation, "resultArtifact": raw_ref,
                         "transcriptSequence": str(call["response_seq"])}
    require(isinstance(materialized, dict) and same_proof_json(materialized.pop("coordinatorEvidence", None), expected_evidence)
            and same_proof_json(materialized, raw),
            "materialized tool result differs beyond its exact coordinator evidence")
    # Record hashes of the verified artifacts and provider text without exporting their contents.
    return {"sessionId": session, "producerAttemptId": attempt_id, "continuationAttemptId": continuation["attempt_id"],
            "bindingSha256": call["bindingSha256"],
            "responseSequence": call["response_seq"], "rawResultSha256": raw_ref["sha256"],
            "sourceContextSha256": digest_json(receipt["sourceContext"]),
            "textSha256": hashlib.sha256(text.encode("utf-8")).hexdigest()}


def observe_coordinator_tool_results(database, profile, attempts, materials):
    for producer in attempts.values():
        calls = producer["toolCalls"]
        owner = producer["ownerReply"]
        if producer["outcome"] != "ToolCallsReady" or not owner or len(calls) != 1 or calls[0]["outcome"] != "Completed":
            continue
        [call] = calls
        if not call["capability_id"].startswith(("devworks/", "devworks-query/", "devworks-command/")):
            continue
        producer_receipt, completed_calls = materials[producer["attempt_id"]]
        recorded, artifacts = completed_calls[call["call_seq"]]
        if len(artifacts) != 1 or artifacts[0]["mediaType"] != "application/json":
            continue
        [raw_ref] = artifacts
        for continuation in attempts.values():
            reply = continuation["ownerReply"] or {}
            if (continuation["outcome"] != "Completed" or not reply.get("completed") or reply["id"] != owner["id"]
                    or continuation["session_id"] != producer["session_id"]
                    or continuation["created_at"] < producer["finishedAtMs"]):
                continue
            digests = {digest for binding, digest in continuation["toolResultDigests"] if binding == call["bindingSha256"]}
            if not digests or raw_ref["sha256"] in digests:
                continue
            # Work replies may add host evidence to the raw gateway result before rendering.
            receipt = materials[continuation["attempt_id"]][0]
            witness = coordinator_tool_witness(database, profile, producer, continuation, recorded, raw_ref,
                                               producer_receipt["binding"], receipt, attempts)
            require(digests == {witness["textSha256"]}, "provider receipt did not record the exact materialized tool result digest")
            continuation.setdefault("coordinatorToolResults", []).append(witness)


def observe_owner_content(database, row):
    reply = row["ownerReply"]
    user = database.execute("""
        SELECT payload_json FROM transcript_chunks WHERE session_id = ? AND entry_id = ? AND kind = 'UserMessage'
    """, (row["session_id"], reply["user_entry_id"])).fetchone()
    reply["imageAttachments"] = []
    if user:
        for item in json.loads(user["payload_json"])["content"]:
            artifact = item.get("artifact") or {}
            if item["kind"] == "Attachment" and artifact.get("mediaType", "").startswith("image/"):
                reply["imageAttachments"].append({"versionId": artifact["versionId"], "sha256": artifact["sha256"]})
    if not reply["schema_sha256"]:
        return
    chunks = database.execute("""
        SELECT json_extract(payload_json,'$.visibleText') AS text FROM transcript_chunks
        WHERE session_id = ? AND kind = 'AssistantAttempt' AND json_extract(payload_json,'$.attemptId') = ?
        ORDER BY seq
    """, (row["session_id"], row["attempt_id"]))
    answer = "".join(chunk["text"] for chunk in chunks)
    reply["answerSha256"] = hashlib.sha256(answer.encode("utf-8")).hexdigest()
    try:
        parsed = json.loads(answer, object_pairs_hook=lambda pairs: dict(pairs) if len(dict(pairs)) == len(pairs) else None)
    except json.JSONDecodeError:
        parsed = None
    reply["answerMatched"] = isinstance(parsed, dict) and set(parsed) == {"reply"} and isinstance(parsed["reply"], str)


def transitioned_source(database, head, remote, proposed_ms):
    sealed = head["sealedContext"]
    epoch = remote["contextEpoch"]
    require(sealed and sealed[2] <= head["transcriptSequence"] and head["epoch"] == epoch,
            "owner grant does not match the exact dispatched session, destination, and sealed input")
    if sealed[1] == epoch:
        return digest_json(sealed[3])
    transition = database.execute("""
        SELECT context_json FROM session_context_epochs
        WHERE session_id = ? AND epoch = ? AND previous_epoch = ? AND reason = 'ProviderChange'
          AND seq > ? AND seq <= ? AND created_at <= ?
    """, (remote["session_id"], epoch, sealed[1], sealed[2], head["transcriptSequence"], proposed_ms)).fetchone()
    require(transition is not None and epoch == sealed[1] + 1,
            "owner grant lacks the exact provider context transition")
    return digest_json(json.loads(transition["context_json"]))


def mixed_reply_attempts(database, attempts):
    replies = [attempt for attempt in attempts.values() if attempt["endpoint_profile"] == "CompatibleChat"
               and (attempt["ownerReply"] or {}).get("completed")]
    require(len(replies) == 1, "mixed capture needs the exact completed remote workspace reply")
    reply = replies[0]
    for row in database.execute("""
        SELECT DISTINCT u.attempt_id
        FROM operation_attempts a JOIN json_each(a.observations_json) AS entry
        JOIN usage_attempts u ON u.request_id = json_extract(entry.value, '$.requestId')
        WHERE a.operation_id = ? AND u.session_id = ? AND u.purpose = 'Conversation'
          AND u.endpoint_profile = 'CompatibleChat' AND entry.type = 'object'
    """, (reply["ownerReply"]["id"], reply["session_id"])):
        attempt_id = row["attempt_id"]
        if attempt_id not in attempts:
            attempts[attempt_id] = read_attempt(database, attempt_id)
    return reply


def read_disclosure(database, approval_id, attempts, store):
    require(re.fullmatch(r"disclosure-[a-f0-9]{64}", approval_id), "invalid protected route approval ID")
    approval = database.execute("""
        SELECT a.target_id, a.content_digest, a.scope_digest, a.payload_json, a.restore_epoch, a.created_at, a.decided_at,
               h.reviewed_snapshot_json, h.actor_id
        FROM decision_approvals a
        JOIN human_decisions h ON h.proposal_id = a.id AND h.source = 'Generic'
        JOIN protected_route_dispatches d ON d.approval_id = a.id
        JOIN actors owner ON owner.id = h.actor_id AND owner.kind = 'human'
        WHERE a.id = ? AND a.operation_kind = 'router.disclose_context'
          AND a.state = 'Approved' AND h.decision = 'Approved'
          AND a.content_digest = h.content_digest AND a.scope_digest = h.scope_digest
          AND a.decided_by = h.actor_id AND a.decided_at = h.decided_at
          AND a.revision = h.reviewed_revision + 1
    """, (approval_id,)).fetchone()
    require(approval is not None, "no exact persisted owner decision and consumed disclosure")
    proposal = json.loads(approval["payload_json"])
    reviewed = proposal["reviewed"]
    matching_attempts = [attempt for attempt in attempts.values() if attempt["request_id"] == reviewed["intent"]["request"]]
    require(len(matching_attempts) == 1, "owner grant does not identify one captured request")
    remote = matching_attempts[0]
    session = remote["session_id"]
    lineage = reviewed["lineage"]
    [head] = [entry for entry in lineage if entry["session"] == session]
    destination = reviewed["destination"]
    provider = destination["provider"]
    endpoint = provider["endpoint"]
    require(proposal["binding"] == reviewed
            and approval_id == "disclosure-" + digest_json(reviewed) == "disclosure-" + approval["content_digest"]
            and approval["scope_digest"] == digest_json({"owner": reviewed, "authority": None})
            and json.loads(approval["reviewed_snapshot_json"])["reviewedContent"] == reviewed
            and (approval["target_id"], reviewed["session"]) == (session, session)
            and reviewed["store"] == store["store_id"]
            and approval["restore_epoch"] == reviewed["restoreEpoch"] == provider["restoreEpoch"] == store["restore_epoch"]
            and remote["purpose"] == reviewed["purpose"] == "Conversation"
            and (provider["connection"], provider["profile"], destination["model"], str(provider["accountRevision"]))
            == (remote["connection_id"], remote["endpoint_profile"], remote["catalog_model_id"], str(remote["providerAccountRevision"]))
            and re.fullmatch(r"http://127\.0\.0\.1:[1-9][0-9]{0,4}/v1", endpoint)
            and hex_id(reviewed["inputSha256"])
            and transitioned_source(database, head, remote, approval["created_at"]) == remote["sourceContextSha256"],
            "owner grant does not match the exact dispatched session, destination, and sealed input")
    # Consuming this Conversation grant increments just the source session's protection revision.
    pins = [[entry["session"], entry["protectionRevision"] + int(entry["session"] == session),
             entry["pin"][:2] if entry["pin"] else None] for entry in lineage]
    stamp = digest_json([session, pins])
    owner = remote["ownerReply"]
    require(owner and text_id(owner["id"]) and text_id(owner["user_entry_id"]),
            "approved request lacks its exact workspace reply")
    exact_owner = database.execute("""
        SELECT 1 FROM operations o JOIN transcript_chunks t ON t.session_id = ? AND t.entry_id = ?
        WHERE o.id = ? AND o.capability = 'workspace.reply' AND t.kind = 'UserMessage'
          AND json_extract(o.payload_json,'$.sessionId') = t.session_id
          AND json_extract(o.payload_json,'$.userEntryId') = t.entry_id
          AND json_extract(o.payload_json,'$.creatorId') = ?
    """, (session, owner["user_entry_id"], owner["id"], approval["actor_id"])).fetchone()
    require(exact_owner is not None, "disclosure approver did not own the workspace reply")
    windows = sorted((row for row in attempts.values() if row["endpoint_profile"] == "CompatibleChat"
                      and (row["ownerReply"] or {}).get("id") == owner["id"]),
                     key=lambda row: (row["created_at"], row["attempt_id"]))
    require(windows and windows[0] == remote and [row for row in windows if row["ownerReply"]["completed"]] == [windows[-1]]
            and all(a["finishedAtMs"] <= b["created_at"] for a, b in zip(windows, windows[1:])),
            "mixed request chain does not end in the exact durable workspace reply")
    keys = ("session_id", "connection_id", "catalog_model_id", "provider_model_id", "contextEpoch", "providerAccountRevision")
    for row in windows:
        fence = database.execute("""
            SELECT lineage_sha256 FROM protected_attempt_routes WHERE attempt_id = ?
        """, (row["attempt_id"],)).fetchone()
        require(fence and fence["lineage_sha256"] == stamp
                and all(row[key] == remote[key] for key in keys) and row["purpose"] == "Conversation"
                and row["ownerReply"]["user_entry_id"] == owner["user_entry_id"]
                and (row["state"], row["outcome"]) == ("Settled", "Completed"),
                "attempt lacks the matching final disclosure dispatch fence")
    return {
        "approvalId": approval_id, "createdMs": approval["created_at"], "approvedMs": approval["decided_at"],
        "requestId": remote["request_id"], "attemptId": remote["attempt_id"], "sessionId": session,
        "localSnapshot": head["lastLocalPin"]["model"], "localConnectionId": head["lastLocalPin"]["connection"],
        "connectionId": remote["connection_id"], "modelId": remote["catalog_model_id"],
        "endpointSha256": hashlib.sha256(endpoint.encode("ascii")).hexdigest(),
        "transcriptSequence": head["transcriptSequence"], "sourceContextSha256": remote["sourceContextSha256"],
        "inputSha256": reviewed["inputSha256"], "dispatchLineageSha256": stamp,
        "remoteAttemptIds": [row["attempt_id"] for row in windows],
    }


def capture(args):
    plan = checked_plan(args.plan, args.plan_sha256)
    require(sha256(args.desktop) == plan["installedExecutableSha256"], "installed executable digest did not match")
    require_execution_scope(plan)
    database = args.profile / "workspace.sqlite"
    require(database.is_file() and not database.is_symlink(), "expected a stopped desktop profile database")
    wal = database.with_name("workspace.sqlite-wal")
    require(not wal.exists() or wal.stat().st_size == 0, "close DevWorks and checkpoint the stopped profile first")
    require(len(set(args.attempt)) == len(args.attempt), "duplicate attempt IDs")
    with closing(sqlite3.connect(database.resolve().as_uri() + "?mode=ro&immutable=1", uri=True)) as connection:
        connection.row_factory = sqlite3.Row
        migrations = [(row["version"], row["checksum"]) for row in connection.execute(
            "SELECT version, checksum FROM schema_migrations ORDER BY version")]
        require(migrations == [(row["version"], row["checksum"]) for row in plan["migrations"]],
                "profile schema differs from the installed candidate")
        boots = [dict(row) for row in connection.execute(
            "SELECT id, stopped_at, shutdown_state FROM app_boots ORDER BY started_at DESC, rowid DESC LIMIT 32")]
        require(boots and boots[0]["stopped_at"] is not None and boots[0]["shutdown_state"] == "Clean",
                "latest installed desktop boot did not close cleanly")
        materials = {}
        attempts = {attempt_id: read_attempt(connection, attempt_id, materials) for attempt_id in args.attempt}
        observe_coordinator_tool_results(connection, args.profile, attempts, materials)
        if args.approval_id:
            mixed_reply_attempts(connection, attempts)
        require({attempt["boot"] for attempt in attempts.values()} <= {row["id"] for row in boots},
                "attempts did not belong to the captured profile boots")
        store = connection.execute("SELECT store_id, restore_epoch FROM store_meta WHERE singleton = 1").fetchone()
        disclosure = read_disclosure(connection, args.approval_id, attempts, store) if args.approval_id else None
        snapshot_states = {}
        for row in connection.execute("SELECT identity, state, enabled, publication, pin_json FROM local_snapshots"):
            pin = json.loads(row["pin_json"])
            snapshot_states[row["identity"]] = {"state": row["state"], "enabled": row["enabled"],
                                                "publication": row["publication"], "pinSha256": digest_json(pin),
                                                "manifestSha256": pin["manifestSha256"],
                                                "artifactRevision": pin["artifactRevision"]}
    emit(args.output, {"kind": "DW-472InstalledProfile", "planSha256": args.plan_sha256,
                       "desktopSha256": plan["installedExecutableSha256"],
                       "storeId": store["store_id"], "disclosure": disclosure, "boots": boots, "attempts": attempts,
                       "snapshotStates": snapshot_states})


def check_witnesses(case, spec, attempts, witnesses, plan_sha, desktop_sha):
    contracts = {
        "stream": ("stream", lambda w: integer(w["previewUpdates"], 2) and integer(w["firstPreviewMs"])
                   and w["firstPreviewMs"] < w["finalMs"]),
        "schema": ("schema", lambda w: check_schema_witness(w, attempts["schema"]["ownerReply"])),
        "image": ("image", lambda w: w["attachmentSha256"] == spec["fixtures"][0]["sha256"]
                  and {"versionId": w["artifactVersionId"], "sha256": w["attachmentSha256"]}
                  in attempts["image"]["ownerReply"]["imageAttachments"] and w["observedColor"] == "red"),
        "stop": ("cancel", lambda w: w["operation"] == "runs.stop" and text_id(w["operationId"])
                 and w["operationId"] in attempts["cancel"]["stopOperationIds"]
                 and w["latePublications"] == 0 and w["lateToolEffects"] == 0),
        "reasoning": ("stream", lambda w: integer(w["reasoningPreviewUpdates"], 1)
                      and w["separateFromAnswer"] is True),
        "recovery": ("recovery", lambda w: w["replayedToolResults"] == 1 and w["repeatedToolEffects"] == 0),
        "thinkingOff": ("thinkingOff", lambda w: w["operationId"] == attempts["thinkingOff"]["ownerReply"]["id"]
                        and w["reasoningPreviewUpdates"] == 0),
        "release": ("afterSwitch", lambda w: w["releasedAttemptId"] == attempts["beforeSwitch"]["attempt_id"]
                    and integer(w["releasedMs"]) and w["releasedMs"] <= w["newLoadMs"]
                    and w["deviceId"] == (spec["device"].get("uuid") or spec["device"]["hardwareModel"])),
        "memoryRefusal": ("memoryRefusal", lambda w: w["refusalCode"] == "LocalMemoryUnavailable"
                          and (integer(w["requiredBytes"], 1) and integer(w["availableBytes"])
                               and w["requiredBytes"] > w["availableBytes"])),
        "ownerGate": ("remote", lambda w: w["localAttemptId"] == attempts["local"]["attempt_id"]),
        "snapshotUnreadable": ("snapshotUnreadable", lambda w: integer(w["generationStartedMs"])
                              and integer(w["disturbedMs"]) and w["generationStartedMs"] <= w["disturbedMs"]
                              and hex_id(w["disturbedFileSha256"])),
        "snapshotRepaired": ("afterRepair", lambda w: integer(w["restoredMs"])),
    }
    for name, witness in witnesses.items():
        if name not in contracts:
            continue
        role, check = contracts[name]
        require((witness["kind"], witness["check"], witness["case"], witness["planSha256"],
                 witness["desktopSha256"], witness["attemptId"])
                == ("DW-472Observation", name, case["id"], plan_sha, desktop_sha, attempts[role]["attempt_id"])
                and check(witness), f"missing or mismatched {name} observation")


def check_schema_witness(witness, reply):
    return (reply["schema_id"] == "devworks.chat/reply" and reply["schema_revision"] == "1"
            and hex_id(reply["schema_sha256"]) and witness["schemaSha256"] == reply["schema_sha256"]
            and witness["replySha256"] == reply["answerSha256"] and reply["answerMatched"] is True)


def profile_capture(root, reference, plan_sha, desktop_sha):
    native = load(verify_file(root, reference))
    require((native["kind"], native["planSha256"], native["desktopSha256"])
            == ("DW-472InstalledProfile", plan_sha, desktop_sha) and text_id(native["storeId"]),
            "profile capture belongs to a different run")
    return native


def verify_mixed(native, attempts, witness, root):
    disclosure = native["disclosure"]
    local, final = attempts["local"], attempts["remote"]
    require(disclosure and disclosure["approvalId"] == witness["approvalId"],
            "mixed route did not consume the owner's exact persisted disclosure")
    window_ids = disclosure["remoteAttemptIds"]
    windows = [native["attempts"][attempt_id] for attempt_id in window_ids]
    require(windows and windows[-1] == final and len(set(window_ids)) == len(window_ids)
            and [row["attempt_id"] for row in windows] == window_ids
            and all((row["state"], row["outcome"]) == ("Settled", "Completed") for row in windows)
            and all(a["finishedAtMs"] <= b["created_at"] for a, b in zip(windows, windows[1:])),
            "mixed route does not have distinct settled attempts ending at the selected remote reply")
    remote = windows[0]
    require((disclosure["attemptId"], disclosure["requestId"], disclosure["sessionId"], disclosure["connectionId"],
                 disclosure["modelId"], disclosure["sourceContextSha256"], disclosure["localSnapshot"],
                 disclosure["localConnectionId"])
            == (remote["attempt_id"], remote["request_id"], remote["session_id"], remote["connection_id"],
                remote["catalog_model_id"], remote["sourceContextSha256"], local["catalog_model_id"], local["connection_id"])
            and integer(disclosure["transcriptSequence"], 1)
            and all(hex_id(disclosure[key]) for key in ("sourceContextSha256", "inputSha256", "dispatchLineageSha256"))
            and local["finishedAtMs"] <= disclosure["createdMs"] <= disclosure["approvedMs"] <= remote["created_at"],
            "mixed route did not consume the owner's exact persisted disclosure")
    trace = witness["responderTrace"]
    with verify_file(root, trace).open(encoding="utf-8") as handle:
        events = [json.loads(line) for line in handle]
    require(len(events) >= 6 and events[0]["event"] == "start" and events[-1]["event"] == "stop"
            and events[0]["protectedRouting"] is True and events[0]["endpointSha256"] == disclosure["endpointSha256"]
            and hex_id(events[0]["manifestSha256"])
            and all("endpoint" not in row and row["sequence"] == index
                    and integer(row["unixNs"], 1) and integer(row["monotonicNs"], 1)
                    for index, row in enumerate(events, 1))
            and all(a["monotonicNs"] <= b["monotonicNs"] and a["unixNs"] <= b["unixNs"]
                    for a, b in zip(events, events[1:]))
            and events[0]["unixNs"] <= local["created_at"] * 1_000_000
            and final["finishedAtMs"] * 1_000_000 <= events[-1]["unixNs"],
            "responder trace does not span the whole mixed case at the approved destination")
    received = [row for row in events if row["event"] == "chat_request_received"]
    kinds = ["admitted", "terminal", "closed"]
    by_request = {}
    for row in events:
        if row["event"] in kinds:
            by_request.setdefault(row["request"], []).append(row)
    require(len(received) == len(windows) and set(by_request) == set(range(1, len(windows) + 1))
            and all([row["event"] for row in group] == kinds for group in by_request.values()),
            "responder did not record exactly one remote request and completed stream per captured attempt")
    for index, (attempt, post) in enumerate(zip(windows, received, strict=True), 1):
        admitted, terminal, closed = by_request[index]
        require(disclosure["approvedMs"] * 1_000_000 <= post["unixNs"]
                and attempt["created_at"] <= post["unixNs"] // 1_000_000 <= attempt["finishedAtMs"]
                and post["sequence"] < admitted["sequence"]
                and (index == len(received) or admitted["sequence"] < received[index]["sequence"])
                and all(row["model"] == attempt["provider_model_id"] for row in (admitted, terminal, closed))
                and closed["outcome"] == "completed"
                and all(integer(terminal[key], 1) and terminal[key] == attempt["usage"][quantity]
                        for key, quantity in (("promptTokens", "input_tokens"), ("completionTokens", "output_tokens"))),
                "remote request was sent before approval or did not complete for the approved model")
    return {**disclosure, "responderTraceSha256": trace["sha256"],
            "preApprovalRemoteRequests": 0, "authorizedRemoteRequests": len(windows)}


def verify_snapshot_repair(native, attempts, witness, repaired, spec, root, plan_sha, desktop_sha):
    snapshot = next(case["snapshot"] for case in spec["cases"] if case["id"] == "qwen4-q4")
    identity = snapshot["identity"]
    failed, restored = attempts["snapshotUnreadable"], attempts["afterRepair"]
    prior = profile_capture(root, witness["missingProfile"], plan_sha, desktop_sha)
    missing = prior["snapshotStates"][identity]
    ready = native["snapshotStates"][identity]
    require(prior["storeId"] == native["storeId"] and prior["attempts"][failed["attempt_id"]] == failed
            and restored["attempt_id"] not in prior["attempts"] and failed["boot"] != restored["boot"]
            and any(boot["id"] == failed["boot"] and failed["finishedAtMs"] <= boot["stopped_at"]
                    <= repaired["restoredMs"] for boot in prior["boots"] if boot["stopped_at"] is not None)
            and failed["created_at"] <= witness["generationStartedMs"] <= witness["disturbedMs"]
            <= failed["finishedAtMs"] <= repaired["restoredMs"] <= restored["created_at"]
            and failed["outcome"] == "Failed" and not failed["toolCalls"]
            and any(fault.endswith(":LocalSnapshotUnreadable") for fault in failed["faults"])
            and restored["outcome"] == "Completed" and restored["usageObservation"] == "embedded-local-final"
            and integer(restored["renderedPromptTokens"], 1) and integer(restored["usage"]["output_tokens"], 1)
            and all((attempt["catalog_model_id"], attempt["endpoint_profile"], attempt["classification"],
                     attempt["state"], attempt["local_quiescent"], attempt["priced_micro_usd"])
                    == (identity, "EmbeddedLocal", "LocalFree", "Settled", 1, 0) for attempt in (failed, restored)),
            "missing positioned native unreadable fault or successful same-profile repair")
    require(missing["state"] == "missing" and ready["state"] == "ready" and ready["enabled"] == 1
            and missing["publication"] < ready["publication"] and missing["pinSha256"] == ready["pinSha256"]
            and all((row["manifestSha256"], row["artifactRevision"]) == (snapshot["manifest_sha256"], snapshot["revision"])
                    for row in (missing, ready)), "durable snapshot state did not move from Missing to Ready on the same pin")
    verified = load(verify_file(root, repaired["verifiedSnapshot"]))
    catalog = load(CATALOG_PATH)
    [artifact] = [data for data in catalog["artifacts"].values() if all(data[key] == snapshot[key]
                  for key in ("repository", "revision", "total_bytes", "subfolder"))]
    require(witness["disturbedFileSha256"] in {digest for _, _, digest in artifact["files"]}
            and repaired["restoredMs"] <= verified["verifiedAtMs"] <= restored["created_at"]
            and (verified["kind"], verified["case"], verified["planSha256"], verified["snapshot"],
                 verified["artifactRevision"], verified["catalogSha256"], verified["verifiedBytes"], verified["fileCount"])
            == ("DW-472Snapshot", "qwen4-q4", plan_sha, identity, snapshot["revision"], spec["snapshotCatalogSha256"],
                snapshot["total_bytes"], len(artifact["files"])),
            "restored snapshot does not match the complete frozen catalogue")
    return {"snapshot": identity, "manifestSha256": ready["manifestSha256"],
            "missingPublication": missing["publication"], "readyPublication": ready["publication"],
            "restoredSnapshotSha256": repaired["verifiedSnapshot"]["sha256"]}


def check_case(case, spec, result, plan_sha, desktop_sha, root):
    scope = case["scope"]
    roles = spec["scopes"][scope]
    witnesses = {name: load(verify_file(root, witness)) for name, witness in result["witnesses"].items()}
    selected = result["attempts"]
    expected_witnesses, expected_attempts = set(roles["witnesses"]), set(roles["attempts"])
    if case.get("optionalThinkingOff") and "thinkingOff" not in (set(witnesses) | set(selected)):
        expected_witnesses.remove("thinkingOff")
        expected_attempts.remove("thinkingOff")
    require(set(witnesses) == expected_witnesses, "required case witnesses are missing or unexpected")
    native = profile_capture(root, result["profile"], plan_sha, desktop_sha)
    require(set(selected) == expected_attempts, "required attempt roles are missing or unexpected")
    attempts = {role: native["attempts"][attempt_id] for role, attempt_id in selected.items()}
    require(all(attempt["attempt_id"] == selected[role] for role, attempt in attempts.items()),
            "profile attempt identity mismatch")
    check_witnesses(case, spec, attempts, witnesses, plan_sha, desktop_sha)
    if "snapshot" not in case:
        check_cross_model(scope, attempts, result, spec)
        evidence = (verify_mixed(native, attempts, witnesses["ownerGate"], root) if scope == "mixed" else
                    verify_snapshot_repair(native, attempts, witnesses["snapshotUnreadable"], witnesses["snapshotRepaired"],
                                           spec, root, plan_sha, desktop_sha))
        return {"attempts": selected, "storeId": native["storeId"], scope: evidence}
    snap = case["snapshot"]["identity"]
    all_attempts = [*attempts.values(), *(native["attempts"][key] for key in result["effortAttempts"])]
    for attempt in all_attempts:
        require(attempt["state"] == "Settled" and attempt["catalog_model_id"] == snap
                and attempt["endpoint_profile"] == "EmbeddedLocal" and attempt["classification"] == "LocalFree"
                and attempt["priced_micro_usd"] == 0 and attempt["local_quiescent"] == 1,
                "local attempt did not settle on the exact snapshot at zero spend after quiescence")
    completed = ("stream", "continuation", "schema", "image")
    if scope == "full":
        completed += ("capacity", "recovery")
    if "thinkingOff" in attempts:
        completed += ("thinkingOff",)
    require(all(attempts[role]["outcome"] == "Completed"
                and attempts[role]["usageObservation"] == "embedded-local-final"
                and integer(attempts[role]["renderedPromptTokens"], 1)
                and integer(attempts[role]["usage"]["output_tokens"], 1) for role in completed),
            "completed turn lacks native prompt or output measurements")
    collected_efforts = set()
    for effort_id in result["effortAttempts"]:
        attempt = native["attempts"][effort_id]
        requested = attempt["requestedEffort"]
        require(attempt["outcome"] == "Completed" and attempt["effectiveEffort"] == requested
                and attempt["usageObservation"] == "embedded-local-final",
                "an effort turn did not serve its recorded selection")
        collected_efforts.add(requested or "Default")
    require({effort.lower() for effort in case["requiredEfforts"]} <= {effort.lower() for effort in collected_efforts},
            "required effort choices were not observed")
    require(attempts["cancel"]["outcome"] == "Cancelled" and attempts["cancel"]["cancellationRequested"] is True
            and not attempts["cancel"]["toolCalls"], "Work Stop did not fence and settle the named attempt")
    tool, continuation = attempts["tool"], attempts["continuation"]
    calls = tool["toolCalls"]
    require(tool["outcome"] == "ToolCallsReady" and len(calls) == 1 and calls[0]["response_seq"] is not None
            and calls[0]["outcome"] == "Completed"
            and tool["session_id"] == continuation["session_id"] and tool["attempt_id"] != continuation["attempt_id"]
            and tool["finishedAtMs"] <= continuation["created_at"], "missing serial durable tool effect and continuation")
    [call] = calls
    result_digests = set(call["textResultSha256s"])
    continuation_digests = {digest for binding, digest in continuation["toolResultDigests"] if binding == call["bindingSha256"]}
    for witness in continuation.get("coordinatorToolResults", []):
        owner, reply = tool["ownerReply"], continuation["ownerReply"]
        if (owner and reply and reply["completed"] and owner["id"] == reply["id"]
                and witness["sessionId"] == tool["session_id"] and witness["producerAttemptId"] == tool["attempt_id"]
                and witness["continuationAttemptId"] == continuation["attempt_id"]
                and witness["bindingSha256"] == call["bindingSha256"]
                and witness["responseSequence"] == call["response_seq"]
                and witness["rawResultSha256"] in call["textResultSha256s"]
                and hex_id(witness["sourceContextSha256"])
                and witness["sourceContextSha256"] == continuation["sourceContextSha256"]
                and hex_id(witness["textSha256"]) and continuation_digests == {witness["textSha256"]}):
            result_digests.add(witness["textSha256"])
    continued_result_digests = continuation_digests & result_digests
    require(bool(continued_result_digests), "continuation did not carry the recorded tool result")
    offline = witnesses["offline"]
    require(offline["kind"] == "DW-472Offline" and offline["desktopSha256"] == desktop_sha
            and offline["case"] == case["id"] and offline["planSha256"] == plan_sha
            and offline["nonLoopbackAllowed"] == 0 and offline["blockedProbe"] is True
            and bool(offline["method"]) and set(offline["processIds"]) >= {a["processId"] for a in all_attempts}
            and all(integer(a["processId"], 1) and offline["startedMs"] <= a["created_at"]
                    and a["finishedAtMs"] <= offline["endedMs"] for a in all_attempts),
            "offline evidence does not cover the installed attempt processes and times")
    snapshot = witnesses["snapshot"]
    require((snapshot["kind"], snapshot["planSha256"], snapshot["case"], snapshot["snapshot"])
            == ("DW-472Snapshot", plan_sha, case["id"], snap)
            and snapshot["catalogSha256"] == spec["snapshotCatalogSha256"]
            and snapshot["verifiedBytes"] == case["snapshot"]["total_bytes"]
            and snapshot["artifactRevision"] == case["snapshot"]["revision"],
            "verified snapshot witness differs from this case")
    recorded = {"attempts": selected, "storeId": native["storeId"], "snapshot": snap, "efforts": sorted(collected_efforts)}
    if scope == "full":
        capacity, recovery = attempts["capacity"], attempts["recovery"]
        reserve = capacity["effectiveOutputReservationTokens"]
        require(capacity["execution_root_id"] and capacity.get("purpose") == "Conversation"
                and capacity.get("coordinatorPurpose") in ("Planning", "Implementation")
                and integer(reserve, 1)
                and capacity["renderedPromptTokens"] + reserve >= spec["minimumRenderedPlusReservedTokens"],
                "coordinator turn lacks actual rendered prompt plus effective reserve of at least 16,384")
        require(recovery["session_id"] == tool["session_id"] and recovery["boot"] != tool["boot"]
                and recovery["boot"] and tool["boot"] and not recovery["toolCalls"]
                and any(binding == call["bindingSha256"] and digest in continued_result_digests
                        for binding, digest in recovery["toolResultDigests"]),
                "no recovery of the same recorded tool result in a different boot")
        recorded["capacity"] = {"attemptId": capacity["attempt_id"], "renderedPromptTokens": capacity["renderedPromptTokens"],
                                "effectiveOutputReservationTokens": reserve,
                                "renderedPlusReservedTokens": capacity["renderedPromptTokens"] + reserve}
    if "thinkingOff" in attempts:
        disabled = attempts["thinkingOff"]
        require(disabled["effectiveEffort"] == "none" and disabled["ownerReply"]["thinking_off_model"] == snap,
                "no durable native thinking-off selection was observed")
    return recorded


def check_cross_model(scope, attempts, result, spec):
    snapshots = {case["id"]: case["snapshot"]["identity"] for case in spec["cases"] if "snapshot" in case}
    if scope == "device":
        before, after, refusal = (attempts[key] for key in ("beforeSwitch", "afterSwitch", "memoryRefusal"))
        require({before["catalog_model_id"], after["catalog_model_id"]} ==
                {snapshots["qwen4-q4"], snapshots["qwen38-bf16"]}
                and all(a["endpoint_profile"] == "EmbeddedLocal" and a["local_quiescent"] == 1
                        and a["outcome"] == "Completed" for a in (before, after))
                and before["boot"] == after["boot"] and before["finishedAtMs"] <= after["created_at"],
                "missing an in-process, quiescent switch between the full snapshots")
        require(refusal["endpoint_profile"] == "EmbeddedLocal" and refusal["catalog_model_id"] in snapshots.values()
                and refusal["outcome"] == "Failed" and refusal["local_quiescent"] == 1
                and any(fault.endswith(":LocalMemoryUnavailable") for fault in refusal["faults"]),
                "missing actionable native memory refusal")
        return
    local, remote = attempts["local"], attempts["remote"]
    require(local["endpoint_profile"] == "EmbeddedLocal" and local["classification"] == "LocalFree"
            and local["catalog_model_id"] in snapshots.values()
            and remote["endpoint_profile"] == "CompatibleChat" and remote["session_id"] == local["session_id"]
            and remote["connection_id"] != local["connection_id"]
            and remote["contextEpoch"] > local["contextEpoch"]
            and remote["classification"] == result["expectedRemoteClassification"]
            and all(a["outcome"] == "Completed" and integer(a["usage"]["output_tokens"], 1)
                    for a in (local, remote)), "mixed route did not preserve the session and record both usage paths")


def seal(args):
    plan = checked_plan(args.plan, args.plan_sha256)
    package = checked_package(args.package_receipt)
    require(plan["packageReceiptSha256"] == sha256(args.package_receipt),
            "frozen plan belongs to a different package receipt")
    report = load(args.observations)
    require(report["planSha256"] == args.plan_sha256, "observations belong to a different frozen plan")
    cases = {case["id"]: case for case in plan["cases"]}
    require(set(report["cases"]) <= set(cases), "observations contain an unknown case")
    results = {}
    for name, case in cases.items():
        row = report["cases"].get(name)
        if not row or row.get("state") != "observed":
            results[name] = {"state": "pending", "code": row.get("code") if row else None}
            continue
        try:
            checked = check_case(case, plan, row, args.plan_sha256, package["desktop"]["sha256"], args.observations.parent)
        except (IndexError, KeyError, OSError, TypeError, ValueError) as error:
            results[name] = {"state": "unverified", "reason": str(error)}
        else:
            results[name] = {"state": "verified", **checked}
    mixed = results["owner-mixed-route"]
    if mixed["state"] == "verified" and any(other.get("storeId") == mixed["storeId"]
                                             for name, other in results.items() if name != "owner-mixed-route"):
        results["owner-mixed-route"] = {"state": "unverified", "reason": "mixed case reused the offline profile"}
    verified = all(case["state"] == "verified" for case in results.values())
    emit(args.output, {"kind": "DW-472Receipt", "schemaVersion": 1, "passed": verified, "cases": results,
                       "packageReceiptSha256": plan["packageReceiptSha256"], "planSha256": args.plan_sha256,
                       "observationsSha256": sha256(args.observations), "source": package["source"],
                       "platform": package["platform"], "runtime": package["runtime"],
                       "executionHost": plan["executionHost"], "device": plan["device"]})
    return 0 if verified else 2


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_subparsers(dest="command", required=True)
    for action in (preflight, prepare, verify_snapshot, capture, seal):
        sub = actions.add_parser(action.__name__.replace("_", "-"))
        sub.set_defaults(action=action)
        if action in (preflight, prepare, seal):
            sub.add_argument("--package-receipt", type=Path, required=True)
        if action in (verify_snapshot, capture, seal):
            sub.add_argument("--plan", type=Path, required=True)
            sub.add_argument("--plan-sha256", required=True)
        sub.add_argument("--output", type=Path, required=action in (prepare, capture, seal))
        if action is prepare:
            for name in ("profile-volume", "weights-volume", "staging-volume"):
                sub.add_argument(f"--{name}", type=Path, required=True)
            sub.add_argument("--gpu-uuid")
            sub.add_argument("--execution-host", type=Path)
        elif action is verify_snapshot:
            sub.add_argument("--case", required=True)
            sub.add_argument("--snapshot", type=Path, required=True)
        elif action is capture:
            sub.add_argument("--profile", type=Path, required=True)
            sub.add_argument("--desktop", type=Path, required=True)
            sub.add_argument("--attempt", required=True, action="append")
            sub.add_argument("--approval-id")
        elif action is seal:
            sub.add_argument("--observations", type=Path, required=True)
    args = parser.parse_args()
    try:
        return args.action(args) or 0
    except (IndexError, KeyError, OSError, TypeError, ValueError, sqlite3.Error, subprocess.SubprocessError,
            plistlib.InvalidFileException, zipfile.BadZipFile) as error:
        print(f"installed local proof: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
