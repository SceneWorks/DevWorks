#!/usr/bin/env python3
"""Prepare and seal DW-472 evidence without driving or changing the installed application."""

import argparse
from contextlib import closing
import csv
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import sqlite3
import struct
import subprocess
import sys
import zlib

ROOT = Path(__file__).resolve().parents[2]
CASE_PATH = Path(__file__).with_name("installed_local_cases.json")
CATALOG_PATH = ROOT / "crates/devworks-adapters/src/local_inference/official_snapshots.json"
NATIVE = {
    "mlx": ("aarch64-apple-darwin", "macos", "mlx", "mlx-llama"),
    "cuda": ("x86_64-pc-windows-msvc", "cuda", "candle", "candle-llama"),
}
ARTIFACT_KEYS = ("package", "lock", "sbom", "releaseEvidence", "packageQualification")
PACKAGE_RESERVE = 1024**3


def require(condition, message):
    if not condition:
        raise ValueError(message)


def load(path):
    with path.open(encoding="utf-8") as handle:
        return json.load(handle)


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for data in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(data)
    return digest.hexdigest()


def text_id(value):
    return isinstance(value, str) and bool(re.fullmatch(r"[A-Za-z0-9_-]{1,128}", value))


def hex_id(value, size=64):
    return isinstance(value, str) and bool(re.fullmatch(rf"[a-f0-9]{{{size}}}", value))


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
    require(paths["package"].suffix == (".zip" if platform == "mlx" else ".msi"),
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
    require(load(paths["sbom"])["bomFormat"] == "CycloneDX", "expected a CycloneDX package SBOM")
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


def prepare(args):
    package = checked_package(args.package_receipt)
    platform = package["platform"]
    gpu_uuid = args.gpu_uuid
    device = {"chip": package["host"].get("chip"), "hardwareModel": package["host"].get("hardwareModel")}
    if platform == "cuda":
        require(isinstance(gpu_uuid, str) and bool(re.fullmatch(r"GPU-[A-Fa-f0-9-]+", gpu_uuid)),
                "supply the held NVIDIA GPU UUID")
        require(any(gpu["uuid"] == gpu_uuid for gpu in package["host"]["gpus"]),
                "the selected GPU did not appear in the package host inventory")
        sample = subprocess.check_output([
            "nvidia-smi", "--id", gpu_uuid, "--query-gpu=uuid,name,driver_version,memory.total,memory.free",
            "--format=csv,noheader,nounits",
        ], text=True, timeout=20)
        [(selected, name, driver, memory, free_memory)] = csv.reader(sample.splitlines(), skipinitialspace=True)
        require(selected == gpu_uuid and bool(name) and bool(driver), "CUDA device identity changed")
        device = {"uuid": selected, "name": name, "driver": driver,
                  "memoryBytes": int(memory) * 1024**2, "freeMemoryBytes": int(free_memory) * 1024**2}
    else:
        require(gpu_uuid is None, "GPU UUID applies only to CUDA")
    require(package["host"]["interactiveSession"], "the installed learned campaign needs an interactive desktop")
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
        "installedExecutableSha256": package["desktop"]["sha256"], "device": device,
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


def verify_snapshot(args):
    plan = checked_plan(args.plan, args.plan_sha256)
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
                       "verifiedBytes": artifact["total_bytes"]})


def read_attempt(database, attempt_id):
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
    row["providerResultId"] = result[0]["id"] if result else None
    row["effectiveOutputReservationTokens"] = body.get("effectiveOutputReservationTokens")
    row["toolResultDigests"] = (body.get("evalContext") or {}).get("toolResults", [])
    row["faults"] = [fault for fault in body.get("faults", []) if isinstance(fault, str)
                     and re.fullmatch(r"[A-Za-z0-9_]+:[A-Za-z0-9_-]+", fault)]
    replies = database.execute("""
        SELECT DISTINCT o.id, json_extract(o.payload_json,'$.thinkingOffModel') AS thinking_off_model,
               json_extract(o.payload_json,'$.userEntryId') AS user_entry_id,
               json_extract(o.payload_json,'$.outputSchema.schemaId') AS schema_id,
               json_extract(o.payload_json,'$.outputSchema.revision') AS schema_revision,
               json_extract(o.payload_json,'$.outputSchema.sha256') AS schema_sha256
        FROM operations o JOIN operation_attempts a ON o.id = a.operation_id
        JOIN json_each(a.observations_json) AS entry
        WHERE o.capability = 'workspace.reply' AND json_extract(o.payload_json,'$.sessionId') = ? AND entry.type = 'object'
          AND (json_extract(entry.value,'$.requestId') = ?
               OR json_extract(entry.value,'$.replySettlement.attemptId') = ?)
    """, (row["session_id"], row["request_id"], attempt_id)).fetchall()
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
        SELECT c.native_call_id, c.capability_id, c.call_seq, c.response_seq, c.outcome, c.operation_id,
               t.payload_json
        FROM session_tool_calls c JOIN transcript_chunks t ON c.session_id = t.session_id AND c.call_seq = t.seq
        WHERE c.session_id = ? AND c.attempt_id = ? AND t.kind = 'ToolCallRecorded' ORDER BY c.ordinal
    """, (row["session_id"], attempt_id)):
        tool = dict(tool)
        arguments = json.loads(tool.pop("payload_json"))["toolCall"]["arguments"]
        # Native call IDs and ArtifactRef fields here are ASCII IDs, digests and application/json.
        canonical = json.dumps(["native-tool-call-arguments", tool["native_call_id"], arguments],
                               sort_keys=True, separators=(",", ":"), ensure_ascii=False)
        tool["bindingSha256"] = hashlib.sha256(canonical.encode("utf-8")).hexdigest()
        row["toolCalls"].append(tool)
    return row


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


def capture(args):
    plan = checked_plan(args.plan, args.plan_sha256)
    require(sha256(args.desktop) == plan["installedExecutableSha256"], "installed executable digest did not match")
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
        attempts = {attempt_id: read_attempt(connection, attempt_id) for attempt_id in args.attempt}
        require({attempt["boot"] for attempt in attempts.values()} <= {row["id"] for row in boots},
                "attempts did not belong to the captured profile boots")
    emit(args.output, {"kind": "DW-472InstalledProfile", "planSha256": args.plan_sha256,
                       "desktopSha256": plan["installedExecutableSha256"],
                       "boots": boots, "attempts": attempts})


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
        "ownerGate": ("remote", lambda w: w["preApprovalRemoteRequests"] == 0
                      and w["authorizedRemoteRequests"] == 1 and text_id(w["approvalOperationId"])
                      and w["approvedConnectionId"] == attempts["remote"]["connection_id"]
                      and integer(w["approvedTranscriptSequence"], 1)
                      and w["localAttemptId"] == attempts["local"]["attempt_id"]
                      and w["separateSyntheticProfile"] is True),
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
    native = load(verify_file(root, result["profile"]))
    require((native["kind"], native["planSha256"], native["desktopSha256"])
            == ("DW-472InstalledProfile", plan_sha, desktop_sha), "profile capture belongs to a different run")
    require(set(selected) == expected_attempts, "required attempt roles are missing or unexpected")
    attempts = {role: native["attempts"][attempt_id] for role, attempt_id in selected.items()}
    require(all(attempt["attempt_id"] == selected[role] for role, attempt in attempts.items()),
            "profile attempt identity mismatch")
    check_witnesses(case, spec, attempts, witnesses, plan_sha, desktop_sha)
    if "snapshot" not in case:
        check_cross_model(scope, attempts, result, spec)
        return {"attempts": selected}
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
            and (calls[0]["outcome"] == "Completed"
                 or (calls[0]["outcome"] == "OperationAccepted" and calls[0]["operation_id"]))
            and tool["session_id"] == continuation["session_id"] and tool["attempt_id"] != continuation["attempt_id"]
            and tool["finishedAtMs"] <= continuation["created_at"], "missing serial durable tool effect and continuation")
    continued_result_digests = {digest for binding, digest in continuation["toolResultDigests"]
                                if binding == calls[0]["bindingSha256"] and hex_id(digest)}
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
    recorded = {"attempts": selected, "snapshot": snap, "efforts": sorted(collected_efforts)}
    if scope == "full":
        capacity, recovery = attempts["capacity"], attempts["recovery"]
        reserve = capacity["effectiveOutputReservationTokens"]
        require(capacity["execution_root_id"] and capacity["purpose"] in ("Planning", "Implementation")
                and integer(reserve, 1)
                and capacity["renderedPromptTokens"] + reserve >= spec["minimumRenderedPlusReservedTokens"],
                "coordinator turn lacks actual rendered prompt plus effective reserve of at least 16,384")
        require(recovery["session_id"] == tool["session_id"] and recovery["boot"] != tool["boot"]
                and recovery["boot"] and tool["boot"] and not recovery["toolCalls"]
                and any(binding == calls[0]["bindingSha256"] and digest in continued_result_digests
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
        except (KeyError, OSError, TypeError, ValueError) as error:
            results[name] = {"state": "unverified", "reason": str(error)}
        else:
            results[name] = {"state": "verified", **checked}
    verified = all(case["state"] == "verified" for case in results.values())
    emit(args.output, {"kind": "DW-472Receipt", "schemaVersion": 1, "passed": verified, "cases": results,
                       "packageReceiptSha256": plan["packageReceiptSha256"], "planSha256": args.plan_sha256,
                       "observationsSha256": sha256(args.observations), "source": package["source"],
                       "platform": package["platform"], "runtime": package["runtime"], "device": plan["device"]})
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
        elif action is verify_snapshot:
            sub.add_argument("--case", required=True)
            sub.add_argument("--snapshot", type=Path, required=True)
        elif action is capture:
            sub.add_argument("--profile", type=Path, required=True)
            sub.add_argument("--desktop", type=Path, required=True)
            sub.add_argument("--attempt", required=True, action="append")
        elif action is seal:
            sub.add_argument("--observations", type=Path, required=True)
    args = parser.parse_args()
    try:
        return args.action(args) or 0
    except (KeyError, OSError, TypeError, ValueError, sqlite3.Error, subprocess.SubprocessError) as error:
        print(f"installed local proof: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
