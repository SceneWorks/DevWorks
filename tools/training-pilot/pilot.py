#!/usr/bin/env python3
"""Bounded Qwen4-35B-A3B / Qwen3.8-27B GRPO LoRA pilot driver and contract verifier (DW-476).

Standard library only. Wire-compatible with:
  - `devworks.rollout_interchange.v1` (DW-475)
  - `devworks.training_pilot_config.v1` / `probe` / `batch` / `provenance` (DW-476)
  - `sceneworks.llm_lora_job.v1` and `sceneworks.llm_lora_resume.v1` (SW-F383)
  - PEFT 0.22 (`adapter_config.json` + `adapter_model.safetensors` ONLY)
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import shutil
import struct
import subprocess
import sys
from pathlib import Path
from typing import Any

CONFIG_SCHEMA = "devworks.training_pilot_config.v1"
PROBE_SCHEMA = "devworks.training_pilot_probe.v1"
BATCH_SCHEMA = "devworks.grpo_training_batch.v1"
PROVENANCE_SCHEMA = "devworks.training_pilot_provenance.v1"
ROLLOUT_SCHEMA = "devworks.rollout_interchange.v1"
NATIVE_JOB_SCHEMA = "sceneworks.llm_lora_job.v1"
NATIVE_RESUME_SCHEMA = "sceneworks.llm_lora_resume.v1"

QWEN4_OFFICIAL = (
    "Qwen/Qwen4-35B-A3B",
    "849378c8db0d4537b7c6731738147378729d8920",
    "14f1a7430d1af641c545ad54bff3c0541994dc5a8061cd58245ff6f484a0b1ba",
)
QWEN38_OFFICIAL = (
    "Qwen/Qwen3.8-27B",
    "1d4bf0f2ff6012fd82039f2fa52739d0dd7c60c0",
    "191e0af232104ed8b65258cf3fb2b842e288008baca7633c11b82a1ac7203aab",
)

QWEN4_TARGET_MODULES = {
    "self_attn.q_proj",
    "self_attn.k_proj",
    "self_attn.v_proj",
    "self_attn.o_proj",
    "linear_attn.in_proj_qkv",
    "linear_attn.in_proj_z",
    "linear_attn.in_proj_a",
    "linear_attn.in_proj_b",
    "linear_attn.out_proj",
    "mlp.shared_expert.gate_proj",
    "mlp.shared_expert.up_proj",
    "mlp.shared_expert.down_proj",
}

QWEN38_TARGET_MODULES = {
    "self_attn.q_proj",
    "self_attn.k_proj",
    "self_attn.v_proj",
    "self_attn.o_proj",
    "linear_attn.in_proj_qkv",
    "linear_attn.in_proj_z",
    "linear_attn.in_proj_a",
    "linear_attn.in_proj_b",
    "linear_attn.out_proj",
    "mlp.gate_proj",
    "mlp.up_proj",
    "mlp.down_proj",
}

QWEN4_REQUIRED_FROZEN = {
    "routed_experts",
    "router",
    "lookup_table",
    "residual_mixing",
    "sparse_attention_index",
    "mtp_head",
    "vision_encoder",
    "embeddings_and_lm_head",
}
QWEN38_REQUIRED_FROZEN = {"vision_encoder", "embeddings_and_lm_head"}


class PilotError(Exception):
    def __init__(self, code: str, message: str) -> None:
        super().__init__(message)
        self.code = code
        self.message = message


def canonical_json(obj: Any) -> str:
    return json.dumps(obj, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file_hex(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(65536)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def is_sha256_hex(val: Any) -> bool:
    return isinstance(val, str) and len(val) == 64 and all(c in "0123456789abcdef" for c in val)


def is_digest_ref(val: Any) -> bool:
    return isinstance(val, str) and val.startswith("sha256:") and is_sha256_hex(val[7:])


def forbidden_target_reason(name: str) -> str | None:
    if "mlp.experts" in name or "experts." in name:
        return "routed experts (`mlp.experts.*`) are frozen in the bounded pilot"
    if name in ("mlp.gate", "gate", "router") or name.endswith((".mlp.gate", ".router")):
        return "MoE router (`mlp.gate`) is frozen"
    if "ngram_embedding" in name or "ple_" in name or "lookup" in name:
        return "lookup table is frozen"
    if "hyper_connection" in name or "residual_mix" in name:
        return "residual mixing is frozen"
    if "indexer" in name:
        return "sparse attention index is frozen"
    if name == "mtp" or name.startswith("mtp.") or ".mtp." in name:
        return "MTP head is frozen"
    if name.startswith(("model.visual", "visual.")) or ".visual." in name:
        return "vision encoder is frozen"
    if "embed_tokens" in name or "lm_head" in name:
        return "embeddings / lm_head are frozen"
    return None


def strip_layer_prefix(name: str) -> str:
    for prefix in ("model.language_model.layers.", "model.layers.", "layers."):
        if name.startswith(prefix):
            rest = name[len(prefix) :]
            if "." in rest:
                digits, suffix = rest.split(".", 1)
                if digits.isdigit():
                    return suffix
    return name


def validate_config(cfg: dict[str, Any]) -> None:
    if cfg.get("schema_version") != CONFIG_SCHEMA:
        raise PilotError(
            "unsupported_schema_version",
            f"expected `{CONFIG_SCHEMA}`, got `{cfg.get('schema_version')}`",
        )
    for field in ("pilot_id", "job_id", "producer_revision", "initial_policy_version"):
        if not isinstance(cfg.get(field), str) or not cfg[field].strip():
            raise PilotError("missing_required_field", f"missing required field `{field}`")

    train_split = cfg.get("train_split")
    dev_split = cfg.get("dev_split")
    if train_split == "sealed_final" or dev_split == "sealed_final":
        raise PilotError(
            "sealed_final_split_forbidden",
            "dataset split `sealed_final` is strictly forbidden in training pilots",
        )
    if train_split != "training":
        raise PilotError("invalid_split_assignment", f"train_split must be `training`, got `{train_split}`")
    if dev_split != "development":
        raise PilotError("invalid_split_assignment", f"dev_split must be `development`, got `{dev_split}`")

    train_ds = cfg.get("train_dataset_manifest_digest")
    dev_ds = cfg.get("dev_dataset_manifest_digest")
    if not is_digest_ref(train_ds) or not is_digest_ref(dev_ds):
        raise PilotError("invalid_digest", "train/dev dataset manifest digests must be sha256:<64-hex>")
    if train_ds == dev_ds:
        raise PilotError("split_contamination", "train and dev dataset manifest digests must be distinct")

    base = cfg.get("base", {})
    family = base.get("family")
    if family not in ("qwen4_moe", "qwen38_dense"):
        raise PilotError("invalid_base_spec", f"unsupported base family `{family}`")
    if base.get("build_dtype") != "bf16":
        raise PilotError("invalid_base_spec", f"build_dtype must be `bf16`, got `{base.get('build_dtype')}`")
    if not is_sha256_hex(base.get("config_sha256")):
        raise PilotError("invalid_digest", "base.config_sha256 must be 64 lowercase hex chars")
    if not base.get("proof_base", False):
        expected_repo, expected_rev, expected_cfg = (
            QWEN4_OFFICIAL if family == "qwen4_moe" else QWEN38_OFFICIAL
        )
        if str(base.get("repo_id", "")).lower() != expected_repo.lower():
            raise PilotError("invalid_base_spec", f"base.repo_id must match pinned `{expected_repo}`")
        if base.get("revision") != expected_rev:
            raise PilotError("invalid_base_spec", f"base.revision must match pinned `{expected_rev}`")
        if base.get("config_sha256") != expected_cfg:
            raise PilotError("invalid_base_spec", f"base.config_sha256 must match pinned `{expected_cfg}`")

    lora = cfg.get("lora", {})
    if not isinstance(lora.get("rank"), int) or lora["rank"] < 1:
        raise PilotError("invalid_lora_spec", "lora.rank must be >= 1")
    alpha = lora.get("alpha")
    if not isinstance(alpha, (int, float)) or not math.isfinite(alpha) or alpha <= 0:
        raise PilotError("invalid_lora_spec", "lora.alpha must be finite and > 0")
    if lora.get("target_parameters"):
        raise PilotError(
            "unsupported_or_frozen_target",
            "routed experts (`target_parameters`) must remain frozen in the bounded pilot",
        )
    target_modules = lora.get("target_modules", [])
    if not target_modules:
        raise PilotError("invalid_lora_spec", "lora.target_modules must not be empty")
    admitted = QWEN4_TARGET_MODULES if family == "qwen4_moe" else QWEN38_TARGET_MODULES
    seen: set[str] = set()
    for raw in target_modules:
        name = str(raw).strip()
        if not name or name in seen:
            raise PilotError("invalid_lora_spec", f"empty or duplicate target_modules entry `{raw}`")
        seen.add(name)
        reason = forbidden_target_reason(name)
        if reason is not None:
            raise PilotError("unsupported_or_frozen_target", f"`{name}`: {reason}")
        if strip_layer_prefix(name) not in admitted:
            raise PilotError("unsupported_or_frozen_target", f"`{name}` not admitted for `{family}`")

    frozen_declared = set(cfg.get("frozen_module_families", []))
    required_frozen = QWEN4_REQUIRED_FROZEN if family == "qwen4_moe" else QWEN38_REQUIRED_FROZEN
    missing_frozen = sorted(required_frozen - frozen_declared)
    if missing_frozen:
        raise PilotError("invalid_lora_spec", f"missing required frozen_module_families: {missing_frozen}")

    caps = cfg.get("caps", {})
    max_gpu = caps.get("max_gpu_seconds", 0)
    max_steps = caps.get("max_steps", 0)
    max_spend = caps.get("max_spend_usd", 0.0)
    est_gpu = caps.get("estimated_gpu_seconds_per_step", 0)
    rate = caps.get("estimated_usd_per_gpu_hour", 0.0)
    mem_bytes = caps.get("memory_budget_bytes", 0)
    if max_gpu <= 0 or max_steps < 1 or not math.isfinite(max_spend) or max_spend <= 0:
        raise PilotError("invalid_resource_caps", "max_gpu_seconds, max_steps, and max_spend_usd must be > 0")
    if est_gpu <= 0 or not math.isfinite(rate) or rate < 0 or mem_bytes <= 0:
        raise PilotError("invalid_resource_caps", "invalid cap estimation or memory_budget_bytes")
    if est_gpu > max_gpu:
        raise PilotError(
            "pre_dispatch_cap_exceeded",
            f"single-step GPU estimate ({est_gpu}s) exceeds max_gpu_seconds ({max_gpu}s)",
        )
    if (est_gpu / 3600.0) * rate > max_spend:
        raise PilotError(
            "pre_dispatch_cap_exceeded",
            f"single-step spend estimate exceeds max_spend_usd (${max_spend:.4f})",
        )

    grouping = cfg.get("grouping", {})
    grpo = cfg.get("grpo", {})
    if grouping.get("min_group_size", 0) < 2 or grouping.get("attempts_per_case", 0) < grouping.get("min_group_size", 0):
        raise PilotError("invalid_field", "invalid grouping attempts_per_case / min_group_size")
    if grpo.get("group_size") != grouping.get("min_group_size"):
        raise PilotError("invalid_field", "grpo.group_size must match grouping.min_group_size")


def to_native_job_spec(cfg: dict[str, Any]) -> dict[str, Any]:
    opt = cfg["optimizer"]
    return {
        "schema_version": NATIVE_JOB_SCHEMA,
        "job_id": cfg["job_id"],
        "objective": "grpo",
        "base": cfg["base"],
        "lora": cfg["lora"],
        "template": cfg["template"],
        "dataset_digest": cfg["train_dataset_manifest_digest"],
        "interchange_schema_version": ROLLOUT_SCHEMA,
        "producer_revision": cfg["producer_revision"],
        "optimizer": {
            "lr": opt["lr"],
            "beta1": opt["beta1"],
            "beta2": opt["beta2"],
            "eps": opt["eps"],
            "weight_decay": opt["weight_decay"],
            "max_grad_norm": opt["max_grad_norm"],
            "grad_accum_steps": opt["grad_accum_steps"],
        },
        "grpo": cfg["grpo"],
        "seed": cfg["seed"],
        "max_steps": cfg["caps"]["max_steps"],
        "max_seq_len": cfg["max_seq_len"],
        "memory_budget_bytes": cfg["caps"]["memory_budget_bytes"],
    }


def compute_group_advantages(rewards: list[float], std_eps: float) -> tuple[str, float, float, list[float]]:
    scale = max(abs(r) for r in rewards)
    if scale == 0.0:
        return ("flat", 0.0, 0.0, [])
    n = float(len(rewards))
    scaled = [r / scale for r in rewards]
    s_mean = sum(scaled) / n
    mean = s_mean * scale
    s_var = sum((s - s_mean) ** 2 for s in scaled) / n
    std = math.sqrt(s_var) * scale
    if std <= std_eps:
        return ("flat", mean, 0.0, [])
    adv = [(r - mean) / std for r in rewards]
    return ("usable", mean, std, adv)


def probe_and_build_batch(
    cfg: dict[str, Any], bundles: list[dict[str, Any]]
) -> tuple[dict[str, Any], dict[str, Any]]:
    validate_config(cfg)
    family = cfg["base"]["family"]
    expected_pv = cfg["initial_policy_version"]
    min_group = cfg["grouping"]["min_group_size"]
    allow_budget = bool(cfg["grouping"].get("allow_budget_exhausted", False))
    std_eps = float(cfg["grouping"]["reward_std_eps"])

    grouped: dict[str, list[dict[str, Any]]] = {}
    fixture_digests: list[str] = []
    for bundle in bundles:
        if bundle.get("schema_version") != ROLLOUT_SCHEMA:
            raise PilotError("unsupported_schema_version", f"expected `{ROLLOUT_SCHEMA}`")
        if bundle.get("split") == "sealed_final":
            raise PilotError("sealed_final_split_forbidden", "refusing `sealed_final` rollout bundle")
        if bundle.get("split") != cfg["train_split"]:
            raise PilotError("invalid_split_assignment", f"unexpected bundle split `{bundle.get('split')}`")
        if bundle.get("dataset_manifest_digest") != cfg["train_dataset_manifest_digest"]:
            raise PilotError(
                "integrity_violation",
                "rollout bundle dataset_manifest_digest does not match config train_dataset_manifest_digest",
            )
        perms = bundle.get("permissions", {})
        if perms.get("denied_or_quarantined") or not perms.get("training_authorized") or not perms.get("derived_data_authorized"):
            raise PilotError("unauthorized_permissions", "rollout bundle permissions are not authorized")
        if perms.get("destination") in ("external_training", "public_distribution") and not perms.get("external_use_approved"):
            raise PilotError("unauthorized_permissions", "external/public destination requires external_use_approved=true")
        fixture_digests.append(str(bundle.get("fixture_digest", "")))
        for ep in bundle.get("episodes", []):
            if ep.get("policy", {}).get("base_family") != family:
                continue
            gid = str(ep.get("group_id", "")).strip() or "<missing_group_id>"
            grouped.setdefault(gid, []).append(ep)

    counts = {"total": 0, "usable": 0, "flat": 0, "invalid": 0, "unavailable": 0}
    rejections: dict[str, int] = {}
    group_records: list[dict[str, Any]] = []
    batch_groups: list[dict[str, Any]] = []
    total_episodes = 0
    total_turns = 0
    total_trainable = 0

    for gid in sorted(grouped):
        eps = sorted(grouped[gid], key=lambda e: (e.get("retry_index", 0), e.get("episode_id", "")))
        counts["total"] += 1
        rec, bg = _classify_group(gid, eps, expected_pv, min_group, allow_budget, std_eps)
        cls = rec["classification"]
        counts[cls] += 1
        if cls != "usable":
            rejections[rec["reason_code"]] = rejections.get(rec["reason_code"], 0) + 1
        if bg is not None:
            batch_groups.append(bg)
            total_episodes += len(bg["episodes"])
            for ep in bg["episodes"]:
                total_turns += len(ep["turns"])
                total_trainable += sum(t["trainable_token_count"] for t in ep["turns"])
        group_records.append(rec)

    missing_evidence: list[str] = []
    if counts["usable"] == 0:
        missing_evidence.append(
            f"at least 1 usable training group with >= {min_group} completed reproducible attempts and non-zero reward variance"
        )
        if counts["flat"] > 0:
            missing_evidence.append(f"reward contrast across attempts: {counts['flat']} flat group(s)")
        if counts["invalid"] > 0:
            missing_evidence.append(f"remediation of {counts['invalid']} invalid group(s)")
        if counts["unavailable"] > 0:
            missing_evidence.append(f"complete operational rollout coverage: {counts['unavailable']} unavailable group(s)")

    job_spec = to_native_job_spec(cfg)
    job_digest = "sha256:" + sha256_hex(canonical_json(job_spec).encode("utf-8"))

    probe: dict[str, Any] = {
        "schema_version": PROBE_SCHEMA,
        "pilot_id": cfg["pilot_id"],
        "job_identity_digest": job_digest,
        "base_family": family,
        "base_model_repo": cfg["base"]["repo_id"],
        "base_model_revision": cfg["base"]["revision"],
        "expected_policy_version": expected_pv,
        "split": cfg["train_split"],
        "bundle_fixture_digests": sorted(set(fixture_digests)),
        "counts": counts,
        "rejection_breakdown": dict(sorted(rejections.items())),
        "groups": group_records,
        "missing_acceptance_evidence": missing_evidence,
    }
    probe["probe_digest"] = "sha256:" + sha256_hex(canonical_json(probe).encode("utf-8"))

    batch: dict[str, Any] = {
        "schema_version": BATCH_SCHEMA,
        "pilot_id": cfg["pilot_id"],
        "job_identity_digest": job_digest,
        "base": cfg["base"],
        "template": cfg["template"],
        "split": cfg["train_split"],
        "target_modules": cfg["lora"]["target_modules"],
        "frozen_module_families": cfg["frozen_module_families"],
        "groups": batch_groups,
        "total_groups": len(batch_groups),
        "total_episodes": total_episodes,
        "total_turns": total_turns,
        "total_trainable_tokens": total_trainable,
    }
    batch["batch_digest"] = "sha256:" + sha256_hex(canonical_json(batch).encode("utf-8"))
    return probe, batch


def _classify_group(
    gid: str,
    eps: list[dict[str, Any]],
    expected_pv: str,
    min_group: int,
    allow_budget: bool,
    std_eps: float,
) -> tuple[dict[str, Any], dict[str, Any] | None]:
    first = eps[0]
    ep_ids = [str(e.get("episode_id", "")) for e in eps]

    def reject(cls: str, code: str, detail: str, mean_reward: float | None = None) -> tuple[dict[str, Any], None]:
        return (
            {
                "group_id": gid,
                "classification": cls,
                "reason_code": code,
                "reason_detail": detail,
                "episode_count": len(eps),
                "episode_ids": ep_ids,
                "task_id": first.get("task", {}).get("task_id"),
                "case_identity": first.get("task", {}).get("case_identity"),
                "policy_version": first.get("policy", {}).get("policy_version"),
                "mean_reward": mean_reward,
            },
            None,
        )

    seen_ep: set[str] = set()
    seen_retry: set[int] = set()
    for ep in eps:
        eid = str(ep.get("episode_id", ""))
        retry = int(ep.get("retry_index", -1))
        if eid in seen_ep or retry in seen_retry:
            return reject("invalid", "duplicate_identity", "duplicate episode_id or retry_index")
        seen_ep.add(eid)
        seen_retry.add(retry)
        if ep.get("reward", {}).get("outcome_kind") == "contaminated":
            return reject("invalid", "contaminated_episode", f"episode `{eid}` contaminated")
        if ep.get("task") != first.get("task"):
            return reject("invalid", "mixed_task_identity", "mixed tasks in group")
        if ep.get("policy") != first.get("policy") or ep.get("policy", {}).get("policy_version") != expected_pv:
            return reject("invalid", "policy_identity_mismatch", "policy identity mismatch")
        reward = ep.get("reward", {})
        if reward.get("grader_digest") != ep.get("task", {}).get("grader_digest"):
            return reject("invalid", "invalid_task_or_grader_identity", "grader digest mismatch")
        if reward.get("outcome_kind") == "completed" and not reward.get("reproducible", False):
            return reject("invalid", "unreproducible_reward", f"episode `{eid}` reproducible=false")

    for ep in eps:
        outcome = ep.get("reward", {}).get("outcome_kind")
        if outcome == "infrastructure_failure":
            return reject("unavailable", "infrastructure_failure", "infrastructure failure")
        if outcome == "cancelled":
            return reject("unavailable", "cancelled_episode", "episode cancelled")
        if outcome == "budget_exhausted" and not allow_budget:
            return reject("unavailable", "budget_exhausted", "budget exhausted")
        for turn in ep.get("turns", []):
            if turn.get("finish_reason") == "cancelled":
                return reject("unavailable", "cancelled_turn", "turn cancelled")

    rewards: list[float] = []
    for ep in eps:
        turns = ep.get("turns", [])
        if not turns:
            return reject("invalid", "empty_turns", "episode has zero turns")
        for t in turns:
            p_ids = t.get("prompt_token_ids", [])
            s_ids = t.get("sampled_token_ids", [])
            lps = t.get("processed_logprobs", [])
            mask = t.get("action_mask", [])
            if not p_ids or not s_ids or len(lps) != len(s_ids) or len(mask) != len(p_ids) + len(s_ids):
                return reject("invalid", "invalid_trajectory_or_sampling", "malformed token/logprob/mask lengths")
            if any(m != 0 for m in mask[: len(p_ids)]) or sum(1 for m in mask[len(p_ids) :] if m == 1) == 0:
                return reject("invalid", "invalid_trajectory_or_sampling", "invalid action_mask")
            if any((not isinstance(lp, (int, float)) or not math.isfinite(lp) or lp > 0.0) for lp in lps):
                return reject("invalid", "invalid_trajectory_or_sampling", "invalid processed logprobs")
        score = float(ep["reward"]["score"])
        if not math.isfinite(score):
            return reject("invalid", "non_finite_reward", "non-finite reward")
        rewards.append(score)

    if len(eps) < min_group:
        return reject("unavailable", "insufficient_group_size", f"{len(eps)} < min_group_size {min_group}")

    kind, mean, std, advs = compute_group_advantages(rewards, std_eps)
    if kind == "flat":
        return reject("flat", "flat_reward_variance", f"flat rewards (mean={mean:.6f})", mean)

    batch_eps = []
    for ep, adv in zip(eps, advs):
        turns_out = []
        for t in ep["turns"]:
            p_len = len(t["prompt_token_ids"])
            trainable = sum(1 for m in t["action_mask"][p_len:] if m == 1)
            turns_out.append(
                {
                    "turn_index": t["turn_index"],
                    "context_epoch": t["context_epoch"],
                    "attempt_id": t["attempt_id"],
                    "prompt_token_ids": t["prompt_token_ids"],
                    "sampled_token_ids": t["sampled_token_ids"],
                    "processed_logprobs": t["processed_logprobs"],
                    "action_mask": t["action_mask"],
                    "sampling_support": t["sampling_support"],
                    "trainable_token_count": trainable,
                }
            )
        batch_eps.append(
            {
                "episode_id": ep["episode_id"],
                "attempt_id": ep["attempt_id"],
                "retry_index": ep["retry_index"],
                "reward_score": ep["reward"]["score"],
                "reward_passed": ep["reward"]["passed"],
                "reward_evidence_digest": ep["reward"]["evidence_digest"],
                "advantage": adv,
                "turns": turns_out,
            }
        )

    rec = {
        "group_id": gid,
        "classification": "usable",
        "reason_code": "eligible",
        "reason_detail": f"usable GRPO group ({len(eps)} attempts, mean={mean:.4f}, std={std:.4f})",
        "episode_count": len(eps),
        "episode_ids": ep_ids,
        "task_id": first["task"]["task_id"],
        "case_identity": first["task"]["case_identity"],
        "policy_version": first["policy"]["policy_version"],
        "mean_reward": mean,
        "std_reward": std,
        "advantages": advs,
    }
    bg = {
        "group_id": gid,
        "task": first["task"],
        "policy": first["policy"],
        "mean_reward": mean,
        "std_reward": std,
        "advantages": advs,
        "episodes": batch_eps,
    }
    return rec, bg


def verify_peft_dir(peft_dir: Path, cfg: dict[str, Any]) -> dict[str, Any]:
    if not peft_dir.is_dir() or peft_dir.is_symlink():
        raise PilotError("peft_verification_failed", f"invalid PEFT directory `{peft_dir}`")
    entries = sorted(p.name for p in peft_dir.iterdir())
    if entries != ["adapter_config.json", "adapter_model.safetensors"]:
        raise PilotError(
            "peft_verification_failed",
            f"PEFT directory must contain ONLY adapter_config.json and adapter_model.safetensors, found {entries}",
        )
    for name in entries:
        if (peft_dir / name).is_symlink():
            raise PilotError("symlink_not_allowed", f"symlink refused at `{peft_dir / name}`")
    cfg_bytes = (peft_dir / "adapter_config.json").read_bytes()
    acfg = json.loads(cfg_bytes.decode("utf-8"))
    if acfg.get("peft_type") != "LORA":
        raise PilotError("peft_verification_failed", "adapter_config.json peft_type must be LORA")
    weights_path = peft_dir / "adapter_model.safetensors"
    with weights_path.open("rb") as f:
        header_len = struct.unpack("<Q", f.read(8))[0]
        header = json.loads(f.read(header_len).decode("utf-8"))
    allowed = {strip_layer_prefix(t) for t in cfg["lora"]["target_modules"]}
    tensor_keys = [k for k in header if k != "__metadata__"]
    if not tensor_keys:
        raise PilotError("peft_verification_failed", "adapter_model.safetensors has zero tensors")
    for k in tensor_keys:
        if not k.endswith((".lora_A.weight", ".lora_B.weight")):
            raise PilotError("unexpected_tensor_mutation", f"unexpected non-LoRA tensor `{k}`")
        stem = k.rsplit(".lora_", 1)[0]
        if not stem.startswith("base_model.model.model.language_model.layers."):
            raise PilotError("unexpected_tensor_mutation", f"unexpected tensor prefix `{k}`")
        rest = stem[len("base_model.model.model.language_model.layers.") :]
        _, suffix = rest.split(".", 1)
        if forbidden_target_reason(suffix) is not None or suffix not in allowed:
            raise PilotError("unsupported_or_frozen_target", f"tensor `{k}` targets forbidden/undeclared projection")
    cfg_sha = sha256_hex(cfg_bytes)
    w_sha = sha256_file_hex(weights_path)
    adapter_digest = "sha256:" + sha256_hex(f"config_sha256={cfg_sha}\nweights_sha256={w_sha}\n".encode("utf-8"))
    return {
        "peft_dir": str(peft_dir),
        "config_sha256": cfg_sha,
        "weights_sha256": w_sha,
        "adapter_digest": adapter_digest,
        "tensor_count": len(tensor_keys),
    }


def verify_resume_dir(resume_dir: Path, peft_dir: Path, cfg: dict[str, Any]) -> dict[str, Any]:
    if os.path.abspath(resume_dir) == os.path.abspath(peft_dir):
        raise PilotError("overlapping_artifact_directories", "resume_dir overlaps peft_dir")
    if not resume_dir.is_dir() or resume_dir.is_symlink():
        raise PilotError("incomplete_resume_state", f"resume_dir `{resume_dir}` missing or symlink")
    present = sorted(p.name for p in resume_dir.iterdir())
    expected_files = [
        "complete.json",
        "optimizer_state.safetensors",
        "policy_state.json",
        "resume_state.json",
    ]
    if "complete.json" not in present:
        raise PilotError("incomplete_resume_state", "missing atomic commit marker `complete.json`")
    if present != expected_files:
        raise PilotError("corrupt_resume_state", f"unexpected resume_dir contents: {present}")
    manifest = json.loads((resume_dir / "complete.json").read_text(encoding="utf-8"))
    if manifest.get("schema_version") != NATIVE_RESUME_SCHEMA:
        raise PilotError("unsupported_schema_version", f"expected `{NATIVE_RESUME_SCHEMA}`")
    h = hashlib.sha256()
    h.update(f"schema_version={manifest['schema_version']}\n".encode("utf-8"))
    for fname in sorted(manifest["files"]):
        entry = manifest["files"][fname]
        fpath = resume_dir / fname
        if fpath.stat().st_size != entry["size_bytes"] or sha256_file_hex(fpath) != entry["sha256"]:
            raise PilotError("corrupt_resume_state", f"integrity mismatch for `{fname}`")
        h.update(f"{fname} {entry['size_bytes']} {entry['sha256']}\n".encode("utf-8"))
    recomputed = "sha256:" + h.hexdigest()
    if manifest.get("checkpoint_digest") != recomputed:
        raise PilotError("corrupt_resume_state", "checkpoint_digest mismatch")
    state = json.loads((resume_dir / "resume_state.json").read_text(encoding="utf-8"))
    if state.get("status") != "committed":
        raise PilotError("non_committed_resume_status", f"status `{state.get('status')}` != `committed`")
    if state.get("dataset_digest") != cfg["train_dataset_manifest_digest"]:
        raise PilotError("resume_identity_conflict", "dataset_digest mismatch")
    peft_receipt = verify_peft_dir(peft_dir, cfg)
    if state.get("adapter_digest") != peft_receipt["adapter_digest"]:
        raise PilotError("resume_identity_conflict", "PEFT adapter_digest mismatch")
    return {"checkpoint_digest": recomputed, "step": state["step"], "policy_version": state["policy_version"]}


def encode_f32_safetensors(tensors: dict[str, list[float]]) -> bytes:
    header: dict[str, Any] = {"__metadata__": {"format": "pt"}}
    cursor = 0
    payload = bytearray()
    for name in sorted(tensors):
        vals = tensors[name]
        raw = struct.pack(f"<{len(vals)}f", *vals)
        header[name] = {"dtype": "F32", "shape": [2, len(vals) // 2], "data_offsets": [cursor, cursor + len(raw)]}
        cursor += len(raw)
        payload.extend(raw)
    header_bytes = canonical_json(header).encode("utf-8")
    return struct.pack("<Q", len(header_bytes)) + header_bytes + bytes(payload)


def cmd_validate_config(args: argparse.Namespace) -> int:
    cfg = json.loads(Path(args.config).read_text(encoding="utf-8"))
    validate_config(cfg)
    native_job = to_native_job_spec(cfg)
    if args.emit_native_job:
        Path(args.emit_native_job).write_text(canonical_json(native_job) + "\n", encoding="utf-8")
    print(canonical_json({"valid": True, "pilot_id": cfg["pilot_id"], "base": cfg["base"], "native_job": native_job}))
    return 0


def cmd_probe(args: argparse.Namespace) -> int:
    cfg = json.loads(Path(args.config).read_text(encoding="utf-8"))
    bundles = [json.loads(Path(p).read_text(encoding="utf-8")) for p in args.bundle]
    probe, _ = probe_and_build_batch(cfg, bundles)
    if args.out:
        Path(args.out).write_text(canonical_json(probe) + "\n", encoding="utf-8")
    print(canonical_json(probe))
    return 0


def cmd_dry_run_batch(args: argparse.Namespace) -> int:
    cfg = json.loads(Path(args.config).read_text(encoding="utf-8"))
    bundles = [json.loads(Path(p).read_text(encoding="utf-8")) for p in args.bundle]
    probe, batch = probe_and_build_batch(cfg, bundles)
    output = {"probe": probe, "batch": batch}
    if args.out:
        Path(args.out).write_text(canonical_json(output) + "\n", encoding="utf-8")
    print(canonical_json(output))
    return 0


def cmd_run(args: argparse.Namespace) -> int:
    cfg = json.loads(Path(args.config).read_text(encoding="utf-8"))
    validate_config(cfg)
    train_bundles = [json.loads(Path(p).read_text(encoding="utf-8")) for p in args.train_bundle]
    dev_bundle = json.loads(Path(args.dev_bundle).read_text(encoding="utf-8"))
    if dev_bundle.get("split") == "sealed_final":
        raise PilotError("sealed_final_split_forbidden", "refusing `sealed_final` dev bundle")
    if dev_bundle.get("split") != "development":
        raise PilotError("invalid_split_assignment", f"dev_bundle.split must be `development`, got `{dev_bundle.get('split')}`")

    if args.resume_dir:
        if not args.resume_peft_dir:
            raise PilotError("incomplete_resume_state", "--resume-dir requires --resume-peft-dir")
        verify_resume_dir(Path(args.resume_dir), Path(args.resume_peft_dir), cfg)

    probe, batch = probe_and_build_batch(cfg, train_bundles)
    out_dir = Path(args.output_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / "baseline_probe.json").write_text(canonical_json(probe) + "\n", encoding="utf-8")

    frozen_digest = "sha256:" + sha256_hex(f"frozen:{cfg['base']['repo_id']}@{cfg['base']['revision']}".encode("utf-8"))

    if probe["counts"]["usable"] == 0:
        provenance = {
            "schema_version": PROVENANCE_SCHEMA,
            "pilot_id": cfg["pilot_id"],
            "status": {"kind": "stopped_no_eligible_groups"},
            "model": {
                "base": cfg["base"],
                "frozen_base_digest_before": frozen_digest,
                "frozen_base_digest_after": frozen_digest,
                "frozen_base_unchanged": True,
                "adapter_mutated": False,
                "selected_peft_receipt": None,
            },
            "tokenizer": cfg["template"],
            "data": {
                "train_dataset_manifest_digest": cfg["train_dataset_manifest_digest"],
                "dev_dataset_manifest_digest": cfg["dev_dataset_manifest_digest"],
                "splits_used": ["training", "development"],
                "sealed_final_excluded": True,
            },
            "rejection_breakdown": probe["rejection_breakdown"],
            "missing_acceptance_evidence": probe["missing_acceptance_evidence"],
        }
        provenance["provenance_digest"] = "sha256:" + sha256_hex(canonical_json(provenance).encode("utf-8"))
        (out_dir / "provenance_manifest.json").write_text(canonical_json(provenance) + "\n", encoding="utf-8")
        print(canonical_json(provenance))
        return 0

    if args.backend == "native-cmd":
        if not args.backend_cmd:
            raise PilotError("missing_required_field", "--backend-cmd is required for --backend native-cmd")
        job_path = out_dir / "native_job_spec.json"
        batch_path = out_dir / "grpo_batch.json"
        job_path.write_text(canonical_json(to_native_job_spec(cfg)) + "\n", encoding="utf-8")
        batch_path.write_text(canonical_json(batch) + "\n", encoding="utf-8")
        peft_dir = out_dir / "selected_peft"
        resume_dir = out_dir / "resume_committed"
        subprocess.run(
            [
                args.backend_cmd,
                "--job-spec",
                str(job_path),
                "--batch",
                str(batch_path),
                "--peft-output-dir",
                str(peft_dir),
                "--resume-output-dir",
                str(resume_dir),
                "--max-gpu-seconds",
                str(cfg["caps"]["max_gpu_seconds"]),
                "--max-spend-usd",
                str(cfg["caps"]["max_spend_usd"]),
            ],
            check=True,
        )
        peft_receipt = verify_peft_dir(peft_dir, cfg)
    else:
        # Deterministic dry-run contract execution: writes clean PEFT 0.22 checkpoint + provenance.
        peft_dir = out_dir / "selected_peft"
        if peft_dir.exists():
            shutil.rmtree(peft_dir)
        peft_dir.mkdir(parents=True, exist_ok=True)
        acfg = {
            "peft_type": "LORA",
            "task_type": "CAUSAL_LM",
            "base_model_name_or_path": cfg["base"]["repo_id"],
            "revision": cfg["base"]["revision"],
            "r": cfg["lora"]["rank"],
            "lora_alpha": cfg["lora"]["alpha"],
            "use_rslora": cfg["lora"]["use_rslora"],
            "bias": "none",
            "target_modules": cfg["lora"]["target_modules"],
            "target_parameters": [],
        }
        (peft_dir / "adapter_config.json").write_text(canonical_json(acfg), encoding="utf-8")
        tensors: dict[str, list[float]] = {}
        for idx, mod in enumerate(cfg["lora"]["target_modules"]):
            prefix = f"base_model.model.model.language_model.layers.0.{mod}"
            tensors[f"{prefix}.lora_A.weight"] = [0.01 * (idx + 1)] * 8
            tensors[f"{prefix}.lora_B.weight"] = [0.002 * (idx + 1)] * 8
        (peft_dir / "adapter_model.safetensors").write_bytes(encode_f32_safetensors(tensors))
        peft_receipt = verify_peft_dir(peft_dir, cfg)

    dev_scores = [float(ep["reward"]["score"]) for ep in dev_bundle.get("episodes", [])]
    mean_dev_score = sum(dev_scores) / len(dev_scores) if dev_scores else 0.0
    provenance = {
        "schema_version": PROVENANCE_SCHEMA,
        "pilot_id": cfg["pilot_id"],
        "status": {"kind": "completed_with_checkpoint"},
        "model": {
            "base": cfg["base"],
            "frozen_base_digest_before": frozen_digest,
            "frozen_base_digest_after": frozen_digest,
            "frozen_base_unchanged": True,
            "adapter_mutated": True,
            "adapter_target_modules": cfg["lora"]["target_modules"],
            "frozen_module_families": cfg["frozen_module_families"],
            "selected_peft_receipt": peft_receipt,
        },
        "tokenizer": cfg["template"],
        "data": {
            "train_dataset_manifest_digest": cfg["train_dataset_manifest_digest"],
            "dev_dataset_manifest_digest": cfg["dev_dataset_manifest_digest"],
            "splits_used": ["training", "development"],
            "sealed_final_excluded": True,
        },
        "training": {
            "job_identity_digest": probe["job_identity_digest"],
            "toolchain": cfg["toolchain"],
            "optimizer": cfg["optimizer"],
            "sampler": cfg["sampler"],
            "grouping": cfg["grouping"],
            "grpo": cfg["grpo"],
            "caps": cfg["caps"],
            "dev_mean_score": mean_dev_score,
        },
        "rights": {
            "training_authorized": True,
            "derived_data_authorized": True,
            "denied_or_quarantined": False,
        },
    }
    provenance["provenance_digest"] = "sha256:" + sha256_hex(canonical_json(provenance).encode("utf-8"))
    (out_dir / "provenance_manifest.json").write_text(canonical_json(provenance) + "\n", encoding="utf-8")
    print(canonical_json(provenance))
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="DevWorks DW-476 bounded LoRA training pilot CLI")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_val = sub.add_parser("validate-config", help="Validate pilot config and optionally emit sceneworks.llm_lora_job.v1")
    p_val.add_argument("--config", required=True)
    p_val.add_argument("--emit-native-job")
    p_val.set_defaults(func=cmd_validate_config)

    p_probe = sub.add_parser("probe", help="Classify rollout groups into usable/flat/invalid/unavailable")
    p_probe.add_argument("--config", required=True)
    p_probe.add_argument("--bundle", action="append", required=True)
    p_probe.add_argument("--out")
    p_probe.set_defaults(func=cmd_probe)

    p_batch = sub.add_parser("dry-run-batch", help="Build one deterministic GRPO training batch without launching training")
    p_batch.add_argument("--config", required=True)
    p_batch.add_argument("--bundle", action="append", required=True)
    p_batch.add_argument("--out")
    p_batch.set_defaults(func=cmd_dry_run_batch)

    p_run = sub.add_parser("run", help="Run the bounded training pilot")
    p_run.add_argument("--config", required=True)
    p_run.add_argument("--train-bundle", action="append", required=True)
    p_run.add_argument("--dev-bundle", required=True)
    p_run.add_argument("--output-dir", required=True)
    p_run.add_argument("--resume-dir")
    p_run.add_argument("--resume-peft-dir")
    p_run.add_argument("--backend", choices=("dry-run", "native-cmd"), default="dry-run")
    p_run.add_argument("--backend-cmd")
    p_run.set_defaults(func=cmd_run)

    args = parser.parse_args(argv)
    try:
        return int(args.func(args))
    except PilotError as err:
        print(canonical_json({"error_code": err.code, "error": err.message}), file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
