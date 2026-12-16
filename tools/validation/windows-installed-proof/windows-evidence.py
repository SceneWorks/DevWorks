"""Assemble the reviewed Windows case map from captured, redacted phase witnesses."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys

REFERENCE = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]*\Z")
# Same opaque identifier format as the common capture's text_id check.
ATTEMPT_ID = re.compile(r"[A-Za-z0-9_-]{1,128}\Z")
PROFILE_FIELDS = {"kind", "planSha256", "desktopSha256", "storeId", "disclosure", "boots", "attempts", "snapshotStates"}
DISCLOSURE_FIELDS = {"approvalId", "attemptId", "requestId", "sessionId", "connectionId", "modelId",
                     "sourceContextSha256", "localSnapshot", "localConnectionId", "transcriptSequence",
                     "inputSha256", "dispatchLineageSha256", "endpointSha256", "createdMs", "approvedMs",
                     "remoteAttemptIds"}
KINDS = {"profile": "DW-472InstalledProfile", "snapshot": "DW-472Snapshot", "offline": "DW-472Offline"}


def load(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def sha256(path):
    with path.open("rb") as handle:
        return hashlib.file_digest(handle, "sha256").hexdigest()


def make_reference(source, destination, name, kind, plan_sha, desktop_sha):
    if not isinstance(name, str) or REFERENCE.fullmatch(name) is None:
        raise ValueError("expected a simple case evidence filename")
    path = source / name
    if path.resolve() != path.absolute() or not path.is_file():
        raise ValueError("missing or redirected case evidence")
    evidence = load(path)
    if ((evidence["kind"], evidence["planSha256"]) != (kind, plan_sha)
            or ("desktopSha256" in evidence and evidence["desktopSha256"] != desktop_sha)):
        raise ValueError("case evidence did not bind the exact installed plan")
    if kind == "DW-472InstalledProfile":
        if set(evidence) != PROFILE_FIELDS:
            raise ValueError("unexpected data in redacted installed profile capture")
        disclosure = evidence["disclosure"]
        if disclosure is not None:
            if not isinstance(disclosure, dict) or set(disclosure) - DISCLOSURE_FIELDS:
                raise ValueError("unexpected data in redacted installed profile capture")
            attempts = evidence["attempts"]
            chain = disclosure.get("remoteAttemptIds")
            if (not isinstance(attempts, dict) or not isinstance(chain, list) or not chain
                    or any(not isinstance(attempt, str) or not ATTEMPT_ID.fullmatch(attempt) or attempt not in attempts
                           for attempt in chain)
                    or len(chain) != len(set(chain))
                    or any(not isinstance(attempts[attempt], dict) or attempts[attempt].get("attempt_id") != attempt
                           for attempt in chain)):
                raise ValueError("redacted disclosure must reference distinct captured remote attempts")
    dst = destination / name
    if dst.exists() and sha256(dst) != sha256(path):
        raise ValueError("different case witnesses reused an evidence filename")
    if not dst.exists():
        dst.write_bytes(path.read_bytes())
    return evidence, {"file": name, "sha256": sha256(dst)}


def assemble(work, specification, package):
    plan_path = work / "offline" / "prepared" / "plan.json"
    plan = load(plan_path)
    plan_sha = sha256(plan_path)
    desktop_sha = plan["installedExecutableSha256"]
    public = work / "evidence"
    assembly = work / "seal-input"
    assembly.mkdir()
    output = {"planSha256": plan_sha, "cases": {}}
    layout = load(specification)
    expected = {case["id"]: case for case in plan["cases"]}
    if set(layout) - set(expected):
        raise ValueError("unknown Windows installed-proof case")
    for name, entry in layout.items():
        if entry["state"] == "pending":
            output["cases"][name] = {"state": "pending", "code": entry["code"]}
            continue
        phase = work / ("mixed" if name == "owner-mixed-route" else "offline")
        _, profile = make_reference(phase, assembly, entry["profile"], KINDS["profile"], plan_sha, desktop_sha)
        mappings = load(phase / f"{entry['profile']}.roles")
        witnesses = {}
        case_scope = expected[name]["scope"]
        if set(entry["witnesses"]) - set(plan["scopes"][case_scope]["witnesses"]):
            raise ValueError("unknown proof witness")
        for witness, file in entry["witnesses"].items():
            observed, witnesses[witness] = make_reference(phase, assembly, file, KINDS.get(witness, "DW-472Observation"),
                                                          plan_sha, desktop_sha)
            if witness in {"snapshotUnreadable", "snapshotRepaired"}:
                key, kind = (("missingProfile", KINDS["profile"]) if witness == "snapshotUnreadable"
                             else ("verifiedSnapshot", KINDS["snapshot"]))
                _, reference = make_reference(phase, assembly, observed[key]["file"], kind, plan_sha, desktop_sha)
                if reference != observed[key]:
                    raise ValueError("linked Windows case evidence did not match its digest")
            if witness == "ownerGate":
                reference = observed["responderTrace"]
                trace = phase / "mixed-responder.jsonl"
                if (reference["file"] != trace.name or trace.resolve() != trace.absolute()
                        or sha256(trace) != reference["sha256"]):
                    raise ValueError("protected responder trace did not match its local fixture witness")
                (assembly / trace.name).write_bytes(trace.read_bytes())
        result = {"state": "observed", "profile": profile, "witnesses": witnesses,
                  "attempts": {role: mappings[value] for role, value in entry["attempts"].items()}}
        if "effortAttempts" in entry:
            result["effortAttempts"] = [mappings[role] for role in entry["effortAttempts"]]
        if name == "owner-mixed-route":
            result["expectedRemoteClassification"] = entry["expectedRemoteClassification"]
        output["cases"][name] = result
    observations = assembly / "observations.json"
    with observations.open("x", encoding="utf-8") as handle:
        json.dump(output, handle, indent=2)
        handle.write("\n")
    result = subprocess.run([sys.executable, "-I", "tools/validation/installed_local_proof.py", "seal",
                           "--package-receipt", package, "--plan", plan_path, "--plan-sha256", plan_sha,
                           "--observations", observations, "--output", public / "receipt.json"], check=False)
    # Original witnesses stay local. The public seal and a compact per-case status record carry
    # the actual attempt IDs, package/runtime identity and failures without arbitrary UI data.
    if (public / "receipt.json").is_file():
        receipt = load(public / "receipt.json")
        with (public / "observations.json").open("x", encoding="utf-8") as handle:
            json.dump({"planSha256": plan_sha, "observationsSha256": sha256(observations),
                       "cases": {name: row["state"] for name, row in receipt["cases"].items()}}, handle, indent=2)
            handle.write("\n")
    return result.returncode


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("work", "specification", "package-receipt"):
        parser.add_argument("--" + name, type=Path, required=True)
    args = parser.parse_args()
    try:
        return assemble(args.work.resolve(), args.specification, args.package_receipt)
    except (ValueError, KeyError, OSError, TypeError) as error:
        parser.exit(1, f"Windows installed evidence: {error}\n")


if __name__ == "__main__":
    sys.exit(main())
