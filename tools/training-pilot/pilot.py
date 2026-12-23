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
import re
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

MAX_SAFETENSORS_HEADER_BYTES = 16 * 1024 * 1024
SAFETENSORS_DTYPE_SIZES: dict[str, int] = {
    "F64": 8,
    "F32": 4,
    "F16": 2,
    "BF16": 2,
    "I64": 8,
    "I32": 4,
    "I16": 2,
    "I8": 1,
    "U8": 1,
    "BOOL": 1,
}
FORBIDDEN_PEFT_METADATA_SUBSTRINGS = (
    "optimizer",
    "resume",
    "adam",
    "rng",
    "policy_state",
    "checkpoint",
)
REQUIRED_RESUME_DATA_FILES = frozenset(
    {"resume_state.json", "optimizer_state.safetensors", "policy_state.json"}
)
REQUIRED_RESUME_ALL_FILES = sorted(REQUIRED_RESUME_DATA_FILES | {"complete.json"})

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

GLIMMER_OFFICIAL = (
    "meta-models/Muse-Glimmer-1.5-30B",
    "4bc2b4050e6e7ea0d989131dbe55d7eb5b1a72aa",
    "31b40c168a3f00c9ad4c4c480733b3329a11223fdd50b95d286350b3098cb30e",
)
GLIMMER_TARGET_MODULES = {
    "self_attn.q_proj", "self_attn.k_proj", "self_attn.v_proj", "self_attn.o_proj",
    "self_attn.gate_proj", "mlp.gate_proj", "mlp.up_proj", "mlp.down_proj",
}


def validate_glimmer_identity(base: tuple[str, str, str], template: dict[str, Any]) -> None:
    if set(template) != {"tokenizer_sha256", "chat_template_sha256", "renderer_id", "renderer_revision"}:
        raise PilotError("invalid_base_spec", "unexpected Glimmer renderer fields")
    if base != GLIMMER_OFFICIAL or (
        template.get("tokenizer_sha256") != "c9dbee66967b58f31a7c27f723c3760da3526ccd0427578e8905b0abb0031c4d"
        or template.get("chat_template_sha256") != "ea996e9c9830d740c1527fbd51a3dd88ef2633bbfce9a6e969b2d617af5f5be3"
        or template.get("renderer_id") != "core_llm::glimmer::Chat.v1"
        or not re.fullmatch(
            "sha256:77599afc48a3b531f8d45080fee86b1d7c180b99e56b0b71165c1e6db494dd8a@[0-9]{4}-[0-9]{2}-[0-9]{2}",
            template.get("renderer_revision", ""),
        )
    ):
        raise PilotError("invalid_base_spec", "unrecognized Glimmer base or renderer")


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

# Shared redaction boundary matching `devworks_core::authority::redact::Redactor`,
# `devworks_core::settings::validate::{is_secret_ref, looks_like_credential}`, and
# `devworks_core::services::evals::training_pilot::assert_redaction_clean`.
REDACTED = "[REDACTED]"
SECRET_REF_PREFIX = "dwsecret-"
CREDENTIAL_PREFIXES = (
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "sk-",
    "sk_live_",
    "rk_live_",
    "xoxb-",
    "xoxp-",
    "xapp-",
    "AKIA",
    "ASIA",
    "glpat-",
)
SENSITIVE_PARTS = (
    "password",
    "passwd",
    "passphrase",
    "secret",
    "apikey",
    "accesskey",
    "privatekey",
    "credential",
)
SENSITIVE_SUFFIXES = ("token", "authorization", "cookie")
METADATA_SUFFIXES = (
    "revision",
    "ref",
    "refs",
    "generation",
    "id",
    "ids",
    "count",
    "digest",
    "hash",
    "kind",
    "version",
    "estimate",
)
CREDENTIAL_HEADERS = (
    "authorization:",
    "proxy-authorization:",
    "cookie:",
    "x-api-key:",
)

_STAGING_NONCE = 0


def _is_ascii_alnum(ch: str) -> bool:
    return ch.isascii() and ch.isalnum()


def _split_credential_tokens(s: str) -> list[str]:
    delims = "\"'`,;=()[]{}<>"
    tokens: list[str] = []
    cur: list[str] = []
    for ch in s:
        if ch.isspace() or ch in delims:
            if cur:
                tokens.append("".join(cur))
                cur = []
        else:
            cur.append(ch)
    if cur:
        tokens.append("".join(cur))
    return tokens


def looks_like_credential(s: str) -> bool:
    if "-----BEGIN" in s and "PRIVATE KEY" in s:
        return True
    for token in _split_credential_tokens(s):
        if token.startswith("dw-mcp1."):
            rest = token[len("dw-mcp1.") :].rstrip(".")
            if "." in rest:
                client, nonce = rest.split(".", 1)
                if (
                    1 <= len(client) <= 128
                    and len(nonce) == 43
                    and all(_is_ascii_alnum(c) or c in "_-" for c in client)
                    and all(_is_ascii_alnum(c) or c in "_-" for c in nonce)
                ):
                    return True
        if (
            len(token) >= 20
            and any(token.startswith(p) for p in CREDENTIAL_PREFIXES)
            and all(_is_ascii_alnum(c) or c in "_-" for c in token[2:])
        ):
            return True
    return False


def is_secret_ref(s: str) -> bool:
    if not s.startswith(SECRET_REF_PREFIX):
        return False
    opaque = s[len(SECRET_REF_PREFIX) :]
    return (
        16 <= len(opaque) <= 96
        and all(_is_ascii_alnum(c) for c in opaque)
        and not looks_like_credential(s)
        and not looks_like_credential(opaque)
    )


def _sensitive_name(field: str) -> bool:
    norm = "".join(c for c in field if c not in "_-").lower()
    return (
        bool(norm)
        and not any(norm.endswith(s) for s in METADATA_SUFFIXES)
        and (
            any(s in norm for s in SENSITIVE_PARTS)
            or any(norm.endswith(s) for s in SENSITIVE_SUFFIXES)
        )
    )


def _mentions_sensitive_name(text: str) -> bool:
    norm = "".join(c for c in text if c not in "_-").lower()
    return any(s in norm for s in (*SENSITIVE_PARTS, *SENSITIVE_SUFFIXES))


def _credential_shaped(word: str) -> bool:
    token = word.strip("()[]{}<>;`")
    segments = token.rstrip(".").split(".")
    if (
        2 <= len(segments) <= 3
        and segments[0].startswith("eyJ")
        and segments[1].startswith("eyJ")
        and len(token) >= 20
        and all(bool(seg) and all(_is_ascii_alnum(c) or c in "_-" for c in seg) for seg in segments)
    ):
        return True
    if token.startswith("ya29."):
        rest = token[len("ya29.") :]
        if len(rest) >= 20 and all(_is_ascii_alnum(c) or c in "_-." for c in rest):
            return True
    return (
        len(token) == 40
        and all(_is_ascii_alnum(c) or c in "/+" for c in token)
        and any(c.isascii() and c.isupper() for c in token)
        and any(c.isascii() and c.islower() for c in token)
        and any(c.isascii() and c.isdigit() for c in token)
        and not token.startswith("/")
        and token.count("/") <= 3
    )


def _redact_pem(text: str) -> str:
    out: list[str] = []
    rest = text
    while True:
        begin = rest.find("-----BEGIN ")
        if begin < 0:
            break
        nl = rest.find("\n", begin)
        header_end = len(rest) if nl < 0 else nl
        header = rest[begin:header_end]
        if "PRIVATE KEY" not in header and "ENCRYPTED" not in header:
            out.append(rest[:header_end])
            rest = rest[header_end:]
            continue
        out.append(rest[:begin])
        out.append(REDACTED)
        end_idx = rest.find("-----END ", begin)
        if end_idx >= 0:
            after = end_idx + len("-----END ")
            close_idx = rest.find("-----", after)
            rest = rest[close_idx + 5 :] if close_idx >= 0 else ""
        else:
            rest = ""
    out.append(rest)
    return "".join(out)


def _redact_subtree(value: Any) -> Any:
    if value is None or isinstance(value, bool):
        return value
    if isinstance(value, str):
        if value == "" or is_secret_ref(value):
            return value
        return REDACTED
    if isinstance(value, (int, float)):
        return REDACTED
    if isinstance(value, list):
        return [_redact_subtree(item) for item in value]
    if isinstance(value, dict):
        return {k: _redact_subtree(v) for k, v in value.items()}
    return value


def _follows_sensitive_name(before: str) -> bool:
    line = before.rsplit("\n", 1)[-1]
    spaced = line.rstrip()
    if spaced.endswith((":", "=")):
        name_part = spaced[:-1]
        flag_only = False
    elif len(spaced) < len(line):
        name_part = spaced
        flag_only = True
    else:
        return False
    trimmed = name_part.rstrip().rstrip("\"'\\")
    # Find rightmost word separated by whitespace or "\"'\\,&{[("
    name = ""
    for idx in range(len(trimmed) - 1, -1, -1):
        if trimmed[idx].isspace() or trimmed[idx] in "\"'\\,&{[(":
            name = trimmed[idx + 1 :]
            break
    else:
        name = trimmed
    if flag_only:
        return name.startswith("-") and "=" not in name and _sensitive_name(name.lstrip("-"))
    return _sensitive_name(name.lstrip("-?"))


def _redact_embedded_json(text: str) -> tuple[str, list[tuple[int, int]]]:
    parsed: list[tuple[int, int]] = []
    if "\\u" not in text and not _mentions_sensitive_name(text):
        return text, parsed
    decoder = json.JSONDecoder()
    out_parts: list[str] = []
    out_len = 0
    tail_line = ""
    rest = text

    def append_chunk(chunk: str) -> None:
        nonlocal out_len, tail_line
        if not chunk:
            return
        out_parts.append(chunk)
        out_len += len(chunk)
        nl = chunk.rfind("\n")
        if nl >= 0:
            tail_line = chunk[nl + 1 :]
        else:
            tail_line += chunk

    while True:
        brace = rest.find("{")
        bracket = rest.find("[")
        if brace < 0 and bracket < 0:
            break
        if brace < 0:
            i = bracket
        elif bracket < 0:
            i = brace
        else:
            i = min(brace, bracket)
        try:
            val, end = decoder.raw_decode(rest, i)
        except json.JSONDecodeError:
            append_chunk(rest[: i + 1])
            rest = rest[i + 1 :]
            continue
        if isinstance(val, (dict, list)):
            append_chunk(rest[:i])
            if _follows_sensitive_name(tail_line):
                append_chunk(REDACTED)
                rest = rest[end:]
                continue
            start = out_len
            redacted = redact_json(val)
            if redacted != val:
                append_chunk(json.dumps(redacted, separators=(",", ":"), ensure_ascii=False))
            else:
                append_chunk(rest[i:end])
            parsed.append((start, out_len))
            rest = rest[end:]
        else:
            append_chunk(rest[: i + 1])
            rest = rest[i + 1 :]
    append_chunk(rest)
    return "".join(out_parts), parsed


def _redact_word_tail(tail: str) -> str:
    if looks_like_credential(tail) or _credential_shaped(tail):
        return REDACTED
    return tail


def _redact_word(word: str) -> str:
    scheme_end = word.find("://")
    if scheme_end >= 0:
        authority_start = scheme_end + 3
        authority_end = len(word)
        for ch in ("/", "?", "#"):
            pos = word.find(ch, authority_start)
            if pos >= 0 and pos < authority_end:
                authority_end = pos
        at = word.rfind("@", authority_start, authority_end)
        if at >= 0:
            userinfo = word[authority_start:at]
            if ":" in userinfo:
                user = userinfo.split(":", 1)[0]
                kept = f"{user}:{REDACTED}"
            else:
                kept = REDACTED
            return word[:authority_start] + kept + _redact_word_tail(word[at:])

    if word.startswith("-p"):
        value = word[2:]
        if (
            len(value) >= 6
            and any(c.isascii() and c.isdigit() for c in value)
            and any(c.isascii() and c.isalpha() for c in value)
            and "=" not in value
        ):
            return f"-p{REDACTED}"

    eq_pos = word.find("=")
    colon_pos = word.find(":")
    sep_pos = -1
    if eq_pos >= 0 and colon_pos >= 0:
        sep_pos = min(eq_pos, colon_pos)
    elif eq_pos >= 0:
        sep_pos = eq_pos
    elif colon_pos >= 0:
        sep_pos = colon_pos
    if sep_pos >= 0:
        k = word[:sep_pos]
        sep = word[sep_pos]
        v = word[sep_pos + 1 :]
        if v and _sensitive_name(k.lstrip("-?")):
            return f"{k}{sep}{REDACTED}"

    if is_secret_ref(word):
        return word
    if looks_like_credential(word) or _credential_shaped(word):
        return REDACTED
    return word


def _redact_line(line: str, offset: int, parsed: list[tuple[int, int]]) -> str:
    def structured(at: int) -> bool:
        pos = offset + at
        return any(s < pos < e for s, e in parsed)

    lower = line.lower()
    for header in CREDENTIAL_HEADERS:
        i = lower.find(header)
        if i >= 0:
            trimmed = line.rstrip("\r\n")
            line_ending = line[len(trimmed) :]
            start = i + len(header)
            return f"{line[:start]} {REDACTED}{line_ending}"

    out: list[str] = []
    word_chars: list[str] = []
    pending = False
    after_name = False
    start = 0

    def flush() -> None:
        nonlocal pending, after_name
        if not word_chars:
            return
        word = "".join(word_chars)
        word_chars.clear()
        bare = word.strip("\\")
        if pending:
            if is_secret_ref(bare) or structured(start):
                out.append(word)
            else:
                out.append(REDACTED)
            pending = False
            after_name = False
        elif after_name and bare in (":", "="):
            out.append(word)
            pending = True
            after_name = False
        else:
            out.append(_redact_word(word))
            pending = (
                word.endswith((":", "=")) and _sensitive_name(word[:-1].lstrip("-?"))
            ) or (
                word.startswith("-") and "=" not in word and _sensitive_name(word.lstrip("-"))
            )
            after_name = not pending and (":" not in bare and "=" not in bare) and _sensitive_name(bare)

    for at, ch in enumerate(line):
        if ch.isspace() or ch in "\"',&":
            flush()
            out.append(ch)
        else:
            if not word_chars:
                start = at
            word_chars.append(ch)
    flush()
    return "".join(out)


def redact_text(text: str) -> str:
    out = _redact_pem(text)
    out, parsed = _redact_embedded_json(out)
    result: list[str] = []
    offset = 0
    for line in out.splitlines(keepends=True):
        result.append(_redact_line(line, offset, parsed))
        offset += len(line)
    return "".join(result)


def redact_json(value: Any) -> Any:
    if isinstance(value, str):
        return redact_text(value)
    if isinstance(value, list):
        return [redact_json(item) for item in value]
    if isinstance(value, dict):
        return {
            k: (_redact_subtree(v) if _sensitive_name(k) else redact_json(v))
            for k, v in value.items()
        }
    return value


def _json_keys_have_secret(value: Any) -> bool:
    if isinstance(value, dict):
        return any(
            (isinstance(k, str) and redact_text(k) != k) or _json_keys_have_secret(v)
            for k, v in value.items()
        )
    if isinstance(value, list):
        return any(_json_keys_have_secret(v) for v in value)
    return False


def assert_redaction_clean(value: Any, surface: str = "payload") -> None:
    """Fail closed if `value` contains credential-shaped or sensitive text/keys.

    Matches `devworks_core::services::evals::training_pilot::assert_redaction_clean`.
    Never echoes credential-bearing text in the raised error message.
    """
    if isinstance(value, str):
        if redact_text(value) != value:
            raise PilotError(
                "redaction_violation",
                f"secret or credential-shaped content detected in {surface}",
            )
        try:
            parsed = json.loads(value)
        except json.JSONDecodeError:
            return
        if redact_json(parsed) != parsed or _json_keys_have_secret(parsed):
            raise PilotError(
                "redaction_violation",
                f"secret or credential-shaped content detected in {surface}",
            )
        return
    if redact_json(value) != value or _json_keys_have_secret(value):
        raise PilotError(
            "redaction_violation",
            f"secret or credential-shaped content detected in {surface}",
        )
    canonical = canonical_json(value)
    if redact_text(canonical) != canonical:
        raise PilotError(
            "redaction_violation",
            f"secret or credential-shaped content detected in {surface}",
        )


class PilotError(Exception):
    def __init__(self, code: str, message: str) -> None:
        safe_message = redact_text(message)
        super().__init__(safe_message)
        self.code = code
        self.message = safe_message


def _next_nonce() -> int:
    global _STAGING_NONCE
    _STAGING_NONCE += 1
    return _STAGING_NONCE


def _is_int(val: Any) -> bool:
    return isinstance(val, int) and not isinstance(val, bool)


def _is_num(val: Any) -> bool:
    return isinstance(val, (int, float)) and not isinstance(val, bool)


def _is_finite_num(val: Any) -> bool:
    return _is_num(val) and math.isfinite(float(val))


def _ecmascript_number(val: float) -> str:
    if not math.isfinite(val):
        raise PilotError("invalid_field", f"non-finite number in canonical JSON: {val}")
    if val == 0.0:
        return "0"
    neg = val < 0.0
    s = repr(abs(val))
    if "e" in s or "E" in s:
        mant, exp_s = s.lower().split("e", 1)
        exp = int(exp_s)
    else:
        mant = s
        exp = 0
    if "." in mant:
        int_part, frac_part = mant.split(".", 1)
        digits = int_part + frac_part
        exp -= len(frac_part)
    else:
        digits = mant
    digits = digits.lstrip("0")
    if not digits:
        return "0"
    # Strip trailing zeros and adjust exponent.
    stripped = digits.rstrip("0")
    exp += len(digits) - len(stripped)
    digits = stripped
    k = len(digits)
    n = k + exp
    if k <= n <= 21:
        body = digits + ("0" * (n - k))
    elif 0 < n <= 21:
        body = digits[:n] + "." + digits[n:]
    elif -6 < n <= 0:
        body = "0." + ("0" * (-n)) + digits
    elif k == 1:
        body = f"{digits}e{n - 1:+d}"
    else:
        body = f"{digits[0]}.{digits[1:]}e{n - 1:+d}"
    return ("-" + body) if neg else body


def jcs_canonicalize(obj: Any) -> str:
    """RFC 8785 (JCS) canonical JSON matching `devworks_core::jcs::canonicalize`."""
    if obj is None:
        return "null"
    if isinstance(obj, bool):
        return "true" if obj else "false"
    if isinstance(obj, int):
        return str(obj)
    if isinstance(obj, float):
        return _ecmascript_number(obj)
    if isinstance(obj, str):
        return json.dumps(obj, ensure_ascii=False)
    if isinstance(obj, list):
        return "[" + ",".join(jcs_canonicalize(item) for item in obj) + "]"
    if isinstance(obj, dict):
        items = sorted(obj.items(), key=lambda kv: kv[0].encode("utf-16-be"))
        parts = [f"{json.dumps(k, ensure_ascii=False)}:{jcs_canonicalize(v)}" for k, v in items]
        return "{" + ",".join(parts) + "}"
    raise PilotError("invalid_field", f"unsupported JSON type: {type(obj).__name__}")


def canonical_json(obj: Any) -> str:
    return jcs_canonicalize(obj)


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


def canonical_f64_bits(v: float) -> int:
    fv = float(v)
    if fv == 0.0:
        return 0
    return struct.unpack("<Q", struct.pack("<d", fv))[0]


def reject_parent_dir_components(path: Path, field: str) -> None:
    raw = str(path)
    if not raw.strip():
        raise PilotError("invalid_field", f"`{field}` must not be empty")
    if ".." in path.parts:
        raise PilotError(
            "invalid_field",
            f"`{field}` path `{path}` must not contain parent-directory traversal (`..`)",
        )


def _resolve_for_disjointness(path: Path) -> tuple[Path, Path]:
    abs_path = path if path.is_absolute() else (Path.cwd() / path)
    if abs_path.exists():
        try:
            return abs_path, abs_path.resolve()
        except OSError:
            return abs_path, abs_path
    suffix: list[str] = []
    cursor = abs_path
    while True:
        parent = cursor.parent
        if parent == cursor:
            return abs_path, abs_path
        suffix.append(cursor.name)
        if parent.exists():
            try:
                resolved = parent.resolve()
            except OSError:
                return abs_path, abs_path
            for part in reversed(suffix):
                resolved = resolved / part
            return abs_path, resolved
        cursor = parent


def ensure_disjoint_artifact_dirs(peft_dir: Path, resume_dir: Path) -> None:
    reject_parent_dir_components(peft_dir, "peft_dir")
    reject_parent_dir_components(resume_dir, "resume_dir")
    a_abs, a_res = _resolve_for_disjointness(peft_dir)
    b_abs, b_res = _resolve_for_disjointness(resume_dir)
    if (
        a_abs == b_abs
        or a_abs.is_relative_to(b_abs)
        or b_abs.is_relative_to(a_abs)
        or a_res == b_res
        or a_res.is_relative_to(b_res)
        or b_res.is_relative_to(a_res)
    ):
        raise PilotError(
            "overlapping_artifact_directories",
            f"resume_dir `{resume_dir}` overlaps or nests with peft_dir `{peft_dir}`",
        )


def _sync_dir(path: Path) -> None:
    try:
        fd = os.open(str(path), os.O_RDONLY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)
    except OSError:
        pass


def atomic_write_bytes(path: Path, data: bytes) -> None:
    reject_parent_dir_components(path, "output_path")
    if path.is_symlink():
        raise PilotError("symlink_not_allowed", f"symlink refused at `{path}`")
    if path.exists() and not path.is_file():
        raise PilotError("invalid_field", f"output path `{path}` exists and is not a regular file")
    parent = path.parent if str(path.parent) else Path(".")
    parent.mkdir(parents=True, exist_ok=True)
    tmp = parent / f".{path.name}.staging-{os.getpid()}-{_next_nonce()}.tmp"
    try:
        with tmp.open("wb") as f:
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp, path)
        _sync_dir(parent)
    except Exception:
        try:
            tmp.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def atomic_write_text(path: Path, text: str) -> None:
    atomic_write_bytes(path, text.encode("utf-8"))


def atomic_write_peft_dir(peft_dir: Path, config_bytes: bytes, weights_bytes: bytes) -> None:
    reject_parent_dir_components(peft_dir, "peft_dir")
    if peft_dir.is_symlink():
        raise PilotError("symlink_not_allowed", f"symlink refused at `{peft_dir}`")
    if peft_dir.exists() and not peft_dir.is_dir():
        raise PilotError("peft_verification_failed", f"PEFT path `{peft_dir}` exists and is not a directory")
    parent = peft_dir.parent if str(peft_dir.parent) else Path(".")
    parent.mkdir(parents=True, exist_ok=True)
    staging = parent / f".selected-peft-staging-{os.getpid()}-{_next_nonce()}"
    staging.mkdir(parents=False, exist_ok=False)
    try:
        for fname, payload in (
            ("adapter_config.json", config_bytes),
            ("adapter_model.safetensors", weights_bytes),
        ):
            fpath = staging / fname
            with fpath.open("wb") as f:
                f.write(payload)
                f.flush()
                os.fsync(f.fileno())
        _sync_dir(staging)
        if peft_dir.exists():
            backup = parent / f".selected-peft-backup-{os.getpid()}-{_next_nonce()}"
            os.rename(peft_dir, backup)
            try:
                os.rename(staging, peft_dir)
            except Exception:
                try:
                    os.rename(backup, peft_dir)
                except OSError:
                    pass
                raise
            shutil.rmtree(backup, ignore_errors=True)
        else:
            os.rename(staging, peft_dir)
        _sync_dir(parent)
    except Exception:
        shutil.rmtree(staging, ignore_errors=True)
        raise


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


def parse_optional_layer_target(name: str) -> tuple[str, str] | None:
    for prefix in ("model.language_model.layers.", "model.layers.", "layers."):
        if name.startswith(prefix):
            rest = name[len(prefix) :]
            if "." in rest:
                digits, suffix = rest.split(".", 1)
                if digits and digits.isascii() and digits.isdigit():
                    return (digits, suffix)
    return None


def strip_layer_prefix(name: str) -> str:
    parsed = parse_optional_layer_target(name)
    return parsed[1] if parsed is not None else name


def _target_admits_tensor(target: str, tensor_layer: str, tensor_suffix: str) -> bool:
    trimmed = target.strip()
    parsed = parse_optional_layer_target(trimmed)
    if parsed is not None:
        target_layer, target_suffix = parsed
        return target_layer == tensor_layer and target_suffix == tensor_suffix
    return trimmed == tensor_suffix


def _canonical_target_tensor_stem(target: str) -> str:
    trimmed = target.strip()
    parsed = parse_optional_layer_target(trimmed)
    if parsed is not None:
        layer, suffix = parsed
        return f"base_model.model.model.language_model.layers.{layer}.{suffix}"
    return f"base_model.model.model.language_model.layers.0.{trimmed}"


def validate_sampling_support(support: Any, field: str = "sampling_support") -> None:
    if not isinstance(support, dict):
        raise PilotError("invalid_field", f"`{field}` must be an object")
    kind = support.get("support_kind")
    if kind not in ("full_softmax", "top_k_top_p_filtered", "greedy", "constrained"):
        raise PilotError("invalid_field", f"`{field}.support_kind` invalid: `{kind}`")
    temp = support.get("temperature")
    if not _is_finite_num(temp) or float(temp) < 0.0:
        raise PilotError("invalid_field", f"`{field}.temperature` must be finite and >= 0.0")
    if kind == "greedy" and float(temp) != 0.0:
        raise PilotError("invalid_field", f"`{field}` greedy requires temperature == 0.0")
    if kind in ("full_softmax", "top_k_top_p_filtered") and float(temp) <= 0.0:
        raise PilotError("invalid_field", f"`{field}` stochastic requires temperature > 0.0")
    top_p = support.get("top_p")
    if not _is_finite_num(top_p) or float(top_p) <= 0.0 or float(top_p) > 1.0:
        raise PilotError("invalid_field", f"`{field}.top_p` must be finite and in (0.0, 1.0]")
    top_k = support.get("top_k")
    if not _is_int(top_k) or top_k < 0:
        raise PilotError("invalid_field", f"`{field}.top_k` must be an integer >= 0")
    pp = support.get("presence_penalty")
    if not _is_finite_num(pp):
        raise PilotError("invalid_field", f"`{field}.presence_penalty` must be finite")
    if not isinstance(support.get("presence_penalty_generated_only"), bool):
        raise PilotError("invalid_field", f"`{field}.presence_penalty_generated_only` must be a boolean")
    rp = support.get("repetition_penalty")
    if not _is_finite_num(rp) or float(rp) <= 0.0:
        raise PilotError("invalid_field", f"`{field}.repetition_penalty` must be finite and > 0.0")
    rc = support.get("repetition_context")
    if not _is_int(rc) or rc < 0:
        raise PilotError("invalid_field", f"`{field}.repetition_context` must be an integer >= 0")
    cd = support.get("constraint_digest")
    if kind == "constrained" and cd is None:
        raise PilotError("invalid_field", f"`{field}` constrained requires constraint_digest")
    if cd is not None and not (is_digest_ref(cd) or is_sha256_hex(cd)):
        raise PilotError("invalid_field", f"`{field}.constraint_digest` must be a sha256 digest")


def validate_template_identity(template: Any, field: str = "template") -> None:
    if not isinstance(template, dict):
        raise PilotError("invalid_field", f"`{field}` must be an object")
    if not is_sha256_hex(template.get("tokenizer_sha256")):
        raise PilotError("invalid_digest", f"`{field}.tokenizer_sha256` must be 64 lowercase hex chars")
    if not is_sha256_hex(template.get("chat_template_sha256")):
        raise PilotError("invalid_digest", f"`{field}.chat_template_sha256` must be 64 lowercase hex chars")
    for k in ("renderer_id", "renderer_revision"):
        if not isinstance(template.get(k), str) or not template[k].strip():
            raise PilotError("missing_required_field", f"missing required field `{field}.{k}`")


def validate_permissions(perms: Any) -> None:
    if not isinstance(perms, dict):
        raise PilotError("unauthorized_permissions", "missing bundle permissions object")
    if perms.get("denied_or_quarantined") is not False:
        raise PilotError("unauthorized_permissions", "data is marked denied_or_quarantined")
    if perms.get("training_authorized") is not True:
        raise PilotError("unauthorized_permissions", "training_authorized must be true")
    if perms.get("derived_data_authorized") is not True:
        raise PilotError("unauthorized_permissions", "derived_data_authorized must be true")
    dest = perms.get("destination")
    if dest not in ("local_native_training", "external_training", "public_distribution"):
        raise PilotError("unauthorized_permissions", f"invalid destination `{dest}`")
    ext_approved = perms.get("external_use_approved")
    if not isinstance(ext_approved, bool):
        raise PilotError("unauthorized_permissions", "external_use_approved must be boolean")
    if dest in ("external_training", "public_distribution") and not ext_approved:
        raise PilotError("unauthorized_permissions", "external/public destination requires external_use_approved=true")
    if not is_digest_ref(perms.get("permission_digest")):
        raise PilotError("invalid_digest", "permissions.permission_digest must be sha256:<64-hex>")


def validate_config(cfg: dict[str, Any]) -> None:
    if not isinstance(cfg, dict):
        raise PilotError("invalid_field", "config must be a JSON object")
    assert_redaction_clean(cfg, "pilot_config")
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
    # Shared manifest digests are allowed when train and dev partitions come from a single
    # frozen dataset manifest (`freeze_training_dataset`); split identity and case/lineage/fixture
    # disjointness are enforced on the loaded bundles.

    base = cfg.get("base")
    if not isinstance(base, dict):
        raise PilotError("invalid_base_spec", "missing `base` object")
    family = base.get("family")
    if family not in ("qwen4_moe", "qwen38_dense", "glimmer"):
        raise PilotError("invalid_base_spec", f"unsupported base family `{family}`")
    if not isinstance(base.get("build_dtype"), str) or base["build_dtype"].strip() != "bf16":
        raise PilotError("invalid_base_spec", f"build_dtype must be `bf16`, got `{base.get('build_dtype')}`")
    if not isinstance(base.get("repo_id"), str) or not base["repo_id"].strip():
        raise PilotError("missing_required_field", "missing required field `base.repo_id`")
    if not isinstance(base.get("revision"), str) or not base["revision"].strip():
        raise PilotError("missing_required_field", "missing required field `base.revision`")
    if not is_sha256_hex(base.get("config_sha256")):
        raise PilotError("invalid_digest", "base.config_sha256 must be 64 lowercase hex chars")
    proof_base = base.get("proof_base", False)
    if not isinstance(proof_base, bool):
        raise PilotError("invalid_base_spec", "base.proof_base must be boolean")
    validate_template_identity(cfg.get("template"), "template")
    if family == "glimmer":
        if proof_base or base["build_dtype"] != "bf16":
            raise PilotError("invalid_base_spec", "Glimmer requires the official BF16 base")
        validate_glimmer_identity((base["repo_id"], base["revision"], base["config_sha256"]), cfg["template"])
    elif not proof_base:
        expected_repo, expected_rev, expected_cfg = (
            QWEN4_OFFICIAL if family == "qwen4_moe" else QWEN38_OFFICIAL
        )
        if base["repo_id"].strip().lower() != expected_repo.lower():
            raise PilotError("invalid_base_spec", f"base.repo_id must match pinned `{expected_repo}`")
        if base["revision"].strip() != expected_rev:
            raise PilotError("invalid_base_spec", f"base.revision must match pinned `{expected_rev}`")
        if base["config_sha256"].strip() != expected_cfg:
            raise PilotError("invalid_base_spec", f"base.config_sha256 must match pinned `{expected_cfg}`")

    lora = cfg.get("lora")
    if not isinstance(lora, dict):
        raise PilotError("invalid_lora_spec", "missing `lora` object")
    if not _is_int(lora.get("rank")) or lora["rank"] < 1:
        raise PilotError("invalid_lora_spec", "lora.rank must be an integer >= 1")
    alpha = lora.get("alpha")
    if not _is_finite_num(alpha) or float(alpha) <= 0.0:
        raise PilotError("invalid_lora_spec", "lora.alpha must be finite and > 0")
    if not isinstance(lora.get("use_rslora"), bool):
        raise PilotError("invalid_lora_spec", "lora.use_rslora must be boolean")
    if not _is_int(lora.get("init_seed")) or lora["init_seed"] < 0:
        raise PilotError("invalid_lora_spec", "lora.init_seed must be an integer >= 0")
    target_params = lora.get("target_parameters", [])
    if not isinstance(target_params, list):
        raise PilotError("invalid_lora_spec", "lora.target_parameters must be a list")
    if target_params:
        raise PilotError(
            "unsupported_or_frozen_target",
            "routed experts (`target_parameters`) must remain frozen in the bounded pilot",
        )
    target_modules = lora.get("target_modules")
    if not isinstance(target_modules, list) or not target_modules:
        raise PilotError("invalid_lora_spec", "lora.target_modules must be a non-empty list")
    admitted = {"qwen4_moe": QWEN4_TARGET_MODULES, "qwen38_dense": QWEN38_TARGET_MODULES, "glimmer": GLIMMER_TARGET_MODULES}[family]
    seen: set[str] = set()
    for raw in target_modules:
        if not isinstance(raw, str):
            raise PilotError("invalid_lora_spec", "lora.target_modules entries must be strings")
        name = raw.strip()
        if not name or name in seen:
            raise PilotError("invalid_lora_spec", f"empty or duplicate target_modules entry `{raw}`")
        seen.add(name)
        reason = forbidden_target_reason(name)
        if reason is not None:
            raise PilotError("unsupported_or_frozen_target", f"`{name}`: {reason}")
        if family == "glimmer" and (target := parse_optional_layer_target(name)):
            if not name.startswith("model.language_model.layers.") or not re.fullmatch("[0-9]|[1-4][0-9]|5[01]", target[0]):
                raise PilotError("unsupported_or_frozen_target", f"invalid Glimmer layer in `{name}`")
        if strip_layer_prefix(name) not in admitted:
            raise PilotError("unsupported_or_frozen_target", f"`{name}` not admitted for `{family}`")

    rank_pattern = lora.get("rank_pattern", {})
    if not isinstance(rank_pattern, dict):
        raise PilotError("invalid_lora_spec", "lora.rank_pattern must be an object")
    seen_rp: set[str] = set()
    for k, v in rank_pattern.items():
        if not isinstance(k, str) or not k.strip() or k.strip() in seen_rp or not _is_int(v) or v < 1:
            raise PilotError("invalid_lora_spec", f"invalid lora.rank_pattern entry `{k}`")
        seen_rp.add(k.strip())

    alpha_pattern = lora.get("alpha_pattern", {})
    if not isinstance(alpha_pattern, dict):
        raise PilotError("invalid_lora_spec", "lora.alpha_pattern must be an object")
    seen_ap: set[str] = set()
    for k, v in alpha_pattern.items():
        if not isinstance(k, str) or not k.strip() or k.strip() in seen_ap or not _is_finite_num(v) or float(v) <= 0.0:
            raise PilotError("invalid_lora_spec", f"invalid lora.alpha_pattern entry `{k}`")
        seen_ap.add(k.strip())

    if family == "glimmer":
        if lora["rank"] > 2**32 - 1 or any(v > 2**32 - 1 for v in rank_pattern.values()):
            raise PilotError("invalid_lora_spec", "Glimmer rank exceeds u32")
        # PEFT 0.22 matches each override against unwrapped selected modules.
        modules = {
            name if parse_optional_layer_target(name) else f"model.language_model.layers.{layer}.{name}"
            for name in seen for layer in range(52)
        }
        for key in seen_rp | seen_ap:
            try:
                rule = re.compile(rf"\A(?:.*\.)?(?:{key})\Z")
            except (re.error, OverflowError) as exc:
                raise PilotError("invalid_lora_spec", f"invalid Glimmer override {key}") from exc
            if not any(rule.fullmatch(module) for module in modules):
                raise PilotError("invalid_lora_spec", f"override {key} matches no selected Glimmer projection")

    frozen_list = cfg.get("frozen_module_families")
    if not isinstance(frozen_list, list) or any(not isinstance(x, str) for x in frozen_list):
        raise PilotError("invalid_lora_spec", "frozen_module_families must be a list of strings")
    frozen_declared = set(frozen_list)
    required_frozen = QWEN4_REQUIRED_FROZEN if family == "qwen4_moe" else QWEN38_REQUIRED_FROZEN
    missing_frozen = sorted(required_frozen - frozen_declared)
    if missing_frozen:
        raise PilotError("invalid_lora_spec", f"missing required frozen_module_families: {missing_frozen}")

    toolchain = cfg.get("toolchain")
    if not isinstance(toolchain, dict):
        raise PilotError("invalid_field", "missing `toolchain` object")
    for k in ("backend_id", "backend_revision", "peft_format_version"):
        if not isinstance(toolchain.get(k), str) or not toolchain[k].strip():
            raise PilotError("missing_required_field", f"missing required field `toolchain.{k}`")
    if family == "glimmer" and toolchain["peft_format_version"] != "peft-0.22":
        raise PilotError("invalid_lora_spec", "Glimmer requires PEFT 0.22")
    if toolchain.get("interchange_schema_version") != ROLLOUT_SCHEMA:
        raise PilotError(
            "unsupported_schema_version",
            f"toolchain.interchange_schema_version must be `{ROLLOUT_SCHEMA}`",
        )
    if toolchain.get("job_schema_version") != NATIVE_JOB_SCHEMA:
        raise PilotError(
            "unsupported_schema_version",
            f"toolchain.job_schema_version must be `{NATIVE_JOB_SCHEMA}`",
        )
    if toolchain.get("resume_schema_version") != NATIVE_RESUME_SCHEMA:
        raise PilotError(
            "unsupported_schema_version",
            f"toolchain.resume_schema_version must be `{NATIVE_RESUME_SCHEMA}`",
        )

    opt = cfg.get("optimizer")
    if not isinstance(opt, dict):
        raise PilotError("invalid_field", "missing `optimizer` object")
    for k in ("optimizer_name", "optimizer_version"):
        if not isinstance(opt.get(k), str) or not opt[k].strip():
            raise PilotError("missing_required_field", f"missing required field `optimizer.{k}`")
    if not _is_finite_num(opt.get("lr")) or float(opt["lr"]) <= 0.0:
        raise PilotError("invalid_field", "optimizer.lr must be finite and > 0")
    if not _is_finite_num(opt.get("beta1")) or not (0.0 <= float(opt["beta1"]) < 1.0):
        raise PilotError("invalid_field", "optimizer.beta1 must be finite and in [0, 1)")
    if not _is_finite_num(opt.get("beta2")) or not (0.0 <= float(opt["beta2"]) < 1.0):
        raise PilotError("invalid_field", "optimizer.beta2 must be finite and in [0, 1)")
    if not _is_finite_num(opt.get("eps")) or float(opt["eps"]) <= 0.0:
        raise PilotError("invalid_field", "optimizer.eps must be finite and > 0")
    if not _is_finite_num(opt.get("weight_decay")) or float(opt["weight_decay"]) < 0.0:
        raise PilotError("invalid_field", "optimizer.weight_decay must be finite and >= 0")
    if not _is_finite_num(opt.get("max_grad_norm")) or float(opt["max_grad_norm"]) <= 0.0:
        raise PilotError("invalid_field", "optimizer.max_grad_norm must be finite and > 0")
    if not _is_int(opt.get("grad_accum_steps")) or opt["grad_accum_steps"] < 1:
        raise PilotError("invalid_field", "optimizer.grad_accum_steps must be an integer >= 1")

    sampler = cfg.get("sampler")
    if not isinstance(sampler, dict):
        raise PilotError("invalid_field", "missing `sampler` object")
    if not isinstance(sampler.get("sampler_version"), str) or not sampler["sampler_version"].strip():
        raise PilotError("missing_required_field", "missing required field `sampler.sampler_version`")
    validate_sampling_support(sampler.get("support"), "sampler.support")

    grouping = cfg.get("grouping")
    if not isinstance(grouping, dict):
        raise PilotError("invalid_field", "missing `grouping` object")
    apc = grouping.get("attempts_per_case")
    mgs = grouping.get("min_group_size")
    if not _is_int(apc) or apc < 2:
        raise PilotError("invalid_field", "grouping.attempts_per_case must be an integer >= 2")
    if not _is_int(mgs) or mgs < 2 or mgs > apc:
        raise PilotError("invalid_field", "grouping.min_group_size must be in [2, attempts_per_case]")
    if not isinstance(grouping.get("allow_budget_exhausted", False), bool):
        raise PilotError("invalid_field", "grouping.allow_budget_exhausted must be boolean")
    if not _is_finite_num(grouping.get("reward_std_eps")) or float(grouping["reward_std_eps"]) <= 0.0:
        raise PilotError("invalid_field", "grouping.reward_std_eps must be finite and > 0")
    if not isinstance(grouping.get("grouping_key"), str) or not grouping["grouping_key"].strip():
        raise PilotError("missing_required_field", "missing required field `grouping.grouping_key`")

    grpo = cfg.get("grpo")
    if not isinstance(grpo, dict):
        raise PilotError("invalid_field", "missing `grpo` object")
    if not _is_int(grpo.get("group_size")) or grpo["group_size"] < 2:
        raise PilotError("invalid_field", "grpo.group_size must be an integer >= 2")
    if not _is_finite_num(grpo.get("clip_eps_low")) or not (0.0 < float(grpo["clip_eps_low"]) < 1.0):
        raise PilotError("invalid_field", "grpo.clip_eps_low must be finite and in (0, 1)")
    if not _is_finite_num(grpo.get("clip_eps_high")) or float(grpo["clip_eps_high"]) <= 0.0:
        raise PilotError("invalid_field", "grpo.clip_eps_high must be finite and > 0")
    if not _is_finite_num(grpo.get("kl_beta")) or float(grpo["kl_beta"]) < 0.0:
        raise PilotError("invalid_field", "grpo.kl_beta must be finite and >= 0")
    if not _is_finite_num(grpo.get("reward_std_eps")) or float(grpo["reward_std_eps"]) <= 0.0:
        raise PilotError("invalid_field", "grpo.reward_std_eps must be finite and > 0")
    if not isinstance(grpo.get("allow_budget_exhausted", False), bool):
        raise PilotError("invalid_field", "grpo.allow_budget_exhausted must be boolean")
    if grpo["group_size"] != mgs:
        raise PilotError("invalid_field", "grpo.group_size must match grouping.min_group_size")
    if bool(grpo.get("allow_budget_exhausted", False)) != bool(grouping.get("allow_budget_exhausted", False)):
        raise PilotError("invalid_field", "grpo.allow_budget_exhausted must match grouping.allow_budget_exhausted")
    if canonical_f64_bits(float(grpo["reward_std_eps"])) != canonical_f64_bits(float(grouping["reward_std_eps"])):
        raise PilotError("invalid_field", "grpo.reward_std_eps must match grouping.reward_std_eps")

    caps = cfg.get("caps")
    if not isinstance(caps, dict):
        raise PilotError("invalid_resource_caps", "missing `caps` object")
    max_gpu = caps.get("max_gpu_seconds")
    max_steps = caps.get("max_steps")
    max_spend = caps.get("max_spend_usd")
    est_gpu = caps.get("estimated_gpu_seconds_per_step")
    rate = caps.get("estimated_usd_per_gpu_hour")
    mem_bytes = caps.get("memory_budget_bytes")
    if not _is_int(max_gpu) or max_gpu <= 0:
        raise PilotError("invalid_resource_caps", "caps.max_gpu_seconds must be an integer > 0")
    if not _is_int(max_steps) or max_steps < 1:
        raise PilotError("invalid_resource_caps", "caps.max_steps must be an integer >= 1")
    if not _is_finite_num(max_spend) or float(max_spend) <= 0.0:
        raise PilotError("invalid_resource_caps", "caps.max_spend_usd must be finite and > 0")
    if not _is_int(est_gpu) or est_gpu <= 0:
        raise PilotError("invalid_resource_caps", "caps.estimated_gpu_seconds_per_step must be an integer > 0")
    if not _is_finite_num(rate) or float(rate) < 0.0:
        raise PilotError("invalid_resource_caps", "caps.estimated_usd_per_gpu_hour must be finite and >= 0")
    if not _is_int(mem_bytes) or mem_bytes <= 0:
        raise PilotError("invalid_resource_caps", "caps.memory_budget_bytes must be an integer > 0")
    if est_gpu > max_gpu:
        raise PilotError(
            "pre_dispatch_cap_exceeded",
            f"single-step GPU estimate ({est_gpu}s) exceeds max_gpu_seconds ({max_gpu}s)",
        )
    if (est_gpu / 3600.0) * float(rate) > float(max_spend):
        raise PilotError(
            "pre_dispatch_cap_exceeded",
            f"single-step spend estimate exceeds max_spend_usd (${float(max_spend):.4f})",
        )

    if not _is_int(cfg.get("seed")) or cfg["seed"] < 0:
        raise PilotError("invalid_field", "seed must be an integer >= 0")
    if not _is_int(cfg.get("max_seq_len")) or cfg["max_seq_len"] < 2:
        raise PilotError("invalid_field", "max_seq_len must be an integer >= 2")
    if family == "glimmer" and cfg["max_seq_len"] > 1_048_576:
        raise PilotError("invalid_field", "Glimmer supports at most 1048576 tokens")


def _canonical_base(base: dict[str, Any]) -> dict[str, Any]:
    return {
        "family": base["family"],
        "repo_id": base["repo_id"].strip(),
        "revision": base["revision"].strip(),
        "config_sha256": base["config_sha256"].strip(),
        "build_dtype": base["build_dtype"].strip(),
        "proof_base": bool(base.get("proof_base", False)),
    }


def to_native_job_spec(cfg: dict[str, Any]) -> dict[str, Any]:
    opt = cfg["optimizer"]
    lora = cfg["lora"]
    lora_out: dict[str, Any] = {
        "rank": lora["rank"],
        "alpha": float(lora["alpha"]),
        "use_rslora": bool(lora["use_rslora"]),
        "target_modules": [s.strip() for s in lora["target_modules"]],
        "target_parameters": [s.strip() for s in lora.get("target_parameters", [])],
    }
    if lora.get("rank_pattern"):
        lora_out["rank_pattern"] = {k.strip(): v for k, v in sorted(lora["rank_pattern"].items())}
    if lora.get("alpha_pattern"):
        lora_out["alpha_pattern"] = {k.strip(): float(v) for k, v in sorted(lora["alpha_pattern"].items())}
    lora_out["init_seed"] = lora["init_seed"]
    return {
        "schema_version": NATIVE_JOB_SCHEMA,
        "job_id": cfg["job_id"].strip(),
        "objective": "grpo",
        "base": _canonical_base(cfg["base"]),
        "lora": lora_out,
        "template": {
            "tokenizer_sha256": cfg["template"]["tokenizer_sha256"],
            "chat_template_sha256": cfg["template"]["chat_template_sha256"],
            "renderer_id": cfg["template"]["renderer_id"],
            "renderer_revision": cfg["template"]["renderer_revision"],
        },
        "dataset_digest": cfg["train_dataset_manifest_digest"].strip(),
        "interchange_schema_version": ROLLOUT_SCHEMA,
        "producer_revision": cfg["producer_revision"].strip(),
        "optimizer": {
            "lr": float(opt["lr"]),
            "beta1": float(opt["beta1"]),
            "beta2": float(opt["beta2"]),
            "eps": float(opt["eps"]),
            "weight_decay": float(opt["weight_decay"]),
            "max_grad_norm": float(opt["max_grad_norm"]),
            "grad_accum_steps": opt["grad_accum_steps"],
        },
        "grpo": {
            "group_size": cfg["grpo"]["group_size"],
            "clip_eps_low": float(cfg["grpo"]["clip_eps_low"]),
            "clip_eps_high": float(cfg["grpo"]["clip_eps_high"]),
            "kl_beta": float(cfg["grpo"]["kl_beta"]),
            "reward_std_eps": float(cfg["grpo"]["reward_std_eps"]),
            "allow_budget_exhausted": bool(cfg["grpo"].get("allow_budget_exhausted", False)),
        },
        "seed": cfg["seed"],
        "max_steps": cfg["caps"]["max_steps"],
        "max_seq_len": cfg["max_seq_len"],
        "memory_budget_bytes": cfg["caps"]["memory_budget_bytes"],
    }


def compute_job_identity_digest(cfg: dict[str, Any]) -> str:
    """Bit-for-bit parity with Rust `NativeTrainingJobSpec::identity_digest` (`SW-F383`)."""
    job = to_native_job_spec(cfg)
    lora = job["lora"]
    opt = job["optimizer"]
    grpo = job["grpo"]
    tpl = job["template"]
    # Exact Rust struct declaration field order (matching `serde_json::to_vec(&canonical)`).
    canonical_job = {
        "schema_version": job["schema_version"],
        "job_id": job["job_id"],
        "objective": job["objective"],
        "base": {
            "family": job["base"]["family"],
            "repo_id": job["base"]["repo_id"],
            "revision": job["base"]["revision"],
            "config_sha256": job["base"]["config_sha256"],
            "build_dtype": job["base"]["build_dtype"],
            "proof_base": job["base"]["proof_base"],
        },
        "lora": {
            "rank": lora["rank"],
            "alpha_bits": canonical_f64_bits(lora["alpha"]),
            "use_rslora": lora["use_rslora"],
            "target_modules": list(lora["target_modules"]),
            "target_parameters": list(lora["target_parameters"]),
            "rank_pattern": {k: lora["rank_pattern"][k] for k in sorted(lora.get("rank_pattern", {}))},
            "alpha_pattern_bits": {
                k: canonical_f64_bits(lora["alpha_pattern"][k])
                for k in sorted(lora.get("alpha_pattern", {}))
            },
            "init_seed": lora["init_seed"],
        },
        "template": {
            "tokenizer_sha256": tpl["tokenizer_sha256"],
            "chat_template_sha256": tpl["chat_template_sha256"],
            "renderer_id": tpl["renderer_id"],
            "renderer_revision": tpl["renderer_revision"],
        },
        "dataset_digest": job["dataset_digest"],
        "interchange_schema_version": job["interchange_schema_version"],
        "producer_revision": job["producer_revision"],
        "optimizer": {
            "lr_bits": canonical_f64_bits(opt["lr"]),
            "beta1_bits": canonical_f64_bits(opt["beta1"]),
            "beta2_bits": canonical_f64_bits(opt["beta2"]),
            "eps_bits": canonical_f64_bits(opt["eps"]),
            "weight_decay_bits": canonical_f64_bits(opt["weight_decay"]),
            "max_grad_norm_bits": canonical_f64_bits(opt["max_grad_norm"]),
            "grad_accum_steps": opt["grad_accum_steps"],
        },
        "grpo": {
            "group_size": grpo["group_size"],
            "clip_eps_low_bits": canonical_f64_bits(grpo["clip_eps_low"]),
            "clip_eps_high_bits": canonical_f64_bits(grpo["clip_eps_high"]),
            "kl_beta_bits": canonical_f64_bits(grpo["kl_beta"]),
            "reward_std_eps_bits": canonical_f64_bits(grpo["reward_std_eps"]),
            "allow_budget_exhausted": grpo["allow_budget_exhausted"],
        },
        "seed": job["seed"],
        "max_steps": job["max_steps"],
        "max_seq_len": job["max_seq_len"],
        "memory_budget_bytes": job["memory_budget_bytes"],
    }
    if job["base"]["family"] == "glimmer":
        canonical_job["base"]["repo_id"] = job["base"]["repo_id"].lower()
    raw_bytes = json.dumps(canonical_job, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    h = hashlib.sha256()
    h.update(b"sceneworks.llm_lora_job.v1.identity\n")
    h.update(raw_bytes)
    return "sha256:" + h.hexdigest()


def compute_bundle_fixture_digest(bundle: dict[str, Any]) -> str:
    payload = {
        "schema_version": bundle.get("schema_version"),
        "producer_repo": bundle.get("producer_repo"),
        "producer_revision": bundle.get("producer_revision"),
        "dataset_manifest_digest": bundle.get("dataset_manifest_digest"),
        "split": bundle.get("split"),
        "permissions": bundle.get("permissions"),
        "episodes": bundle.get("episodes"),
    }
    return "sha256:" + sha256_hex(jcs_canonicalize(payload).encode("utf-8"))


def verify_bundle_fixture_digest(bundle: dict[str, Any]) -> bool:
    fd = bundle.get("fixture_digest")
    if not is_digest_ref(fd):
        return False
    try:
        return fd == compute_bundle_fixture_digest(bundle)
    except PilotError:
        return False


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


def _validate_episode_task_and_grader(ep: dict[str, Any]) -> str | None:
    task = ep.get("task")
    reward = ep.get("reward")
    if not isinstance(task, dict) or not isinstance(reward, dict):
        return "missing task or reward object"
    for field in ("task_id", "case_identity", "lineage_id", "suite_id", "suite_revision", "harness_revision"):
        if not isinstance(task.get(field), str) or not task[field].strip():
            return f"episode `{ep.get('episode_id')}` missing required task field `{field}`"
    for d in (
        task.get("grader_digest"),
        task.get("fixture_digest"),
        task.get("repo_state_digest"),
        task.get("role_digest"),
        task.get("tool_schema_digest"),
        reward.get("grader_digest"),
        reward.get("evidence_digest"),
    ):
        if not is_digest_ref(d):
            return f"episode `{ep.get('episode_id')}` contains invalid digest `{d}`"
    if reward["grader_digest"] != task["grader_digest"]:
        return f"episode `{ep.get('episode_id')}` reward grader_digest != task grader_digest"
    return None


def _policy_matches_config(
    policy: Any, cfg: dict[str, Any], expected_pv: str, expected_adapter_digest: str | None
) -> bool:
    if not isinstance(policy, dict):
        return False
    base = _canonical_base(cfg["base"])
    if base["family"] == "glimmer":
        expected = {
            "policy_version": expected_pv, "base_family": "glimmer",
            "base_model_repo": base["repo_id"], "base_model_revision": base["revision"],
            "base_config_sha256": base["config_sha256"], "template": cfg["template"],
        }
        if expected_adapter_digest is not None:
            if not is_digest_ref(expected_adapter_digest):
                return False
            expected["adapter_digest"] = expected_adapter_digest
        return policy == expected
    if policy.get("policy_version") != expected_pv:
        return False
    if policy.get("base_family") != base["family"]:
        return False
    repo = policy.get("base_model_repo")
    if not isinstance(repo, str) or repo.strip().lower() != base["repo_id"].lower():
        return False
    if policy.get("base_model_revision") != base["revision"]:
        return False
    if policy.get("base_config_sha256") != base["config_sha256"]:
        return False
    if policy.get("template") != cfg["template"]:
        return False
    return True


def _validate_turn_for_pilot(turn: Any, expected_pv: str, max_seq_len: int) -> tuple[int | None, str | None]:
    if not isinstance(turn, dict):
        return None, "turn is not an object"
    attempt_id = turn.get("attempt_id")
    if not isinstance(attempt_id, str) or not attempt_id.strip():
        return None, "empty turn attempt_id"
    if turn.get("policy_version") != expected_pv:
        return None, f"turn policy_version `{turn.get('policy_version')}` != `{expected_pv}`"
    p_ids = turn.get("prompt_token_ids")
    s_ids = turn.get("sampled_token_ids")
    lps = turn.get("processed_logprobs")
    mask = turn.get("action_mask")
    if (
        not isinstance(p_ids, list)
        or not isinstance(s_ids, list)
        or not p_ids
        or not s_ids
        or any(not _is_int(x) or x < 0 for x in p_ids)
        or any(not _is_int(x) or x < 0 for x in s_ids)
    ):
        return None, "prompt_token_ids and sampled_token_ids must be non-empty lists of uints"
    total_len = len(p_ids) + len(s_ids)
    if total_len > max_seq_len:
        return None, f"turn sequence length {total_len} exceeds max_seq_len {max_seq_len}"
    if not isinstance(lps, list) or len(lps) != len(s_ids):
        return None, "processed_logprobs length mismatch"
    for lp in lps:
        if not _is_finite_num(lp) or float(lp) > 0.0:
            return None, f"invalid processed logprob {lp}"
    if not isinstance(mask, list) or len(mask) != total_len:
        return None, "action_mask length mismatch"
    for m in mask:
        if not _is_int(m) or m not in (0, 1):
            return None, f"invalid action_mask value {m!r} (must be 0 or 1)"
    if any(m != 0 for m in mask[: len(p_ids)]):
        return None, "prompt/tool-output token marked trainable in action_mask"
    trainable = sum(1 for m in mask[len(p_ids) :] if m == 1)
    if trainable == 0:
        return None, "turn has zero trainable tokens"
    try:
        validate_sampling_support(turn.get("sampling_support"), "turn.sampling_support")
    except PilotError as err:
        return None, f"invalid sampling_support: {err.message}"
    if turn.get("finish_reason") != "stop":
        return None, f"non-trainable turn finish_reason `{turn.get('finish_reason')}`"
    return trainable, None


def probe_and_build_batch(
    cfg: dict[str, Any],
    bundles: list[dict[str, Any]],
    expected_pv: str | None = None,
    expected_adapter_digest: str | None = None,
) -> tuple[dict[str, Any], dict[str, Any]]:
    validate_config(cfg)
    family = cfg["base"]["family"]
    active_pv = expected_pv if expected_pv is not None else cfg["initial_policy_version"]
    # The synthetic SW-7604 fixture uses a pinned non-base adapter. A real
    # resumed pilot receives its pin from verified checkpoint state, never a row.
    if family == "glimmer" and active_pv == "glimmer-fixture-v1" and expected_adapter_digest is None:
        expected_adapter_digest = "sha256:502883fbd922181f4c334a5e6fbb4c9993eea576f7ef16d3768ba0a36479ff57"
    min_group = cfg["grouping"]["min_group_size"]
    allow_budget = bool(cfg["grouping"].get("allow_budget_exhausted", False))
    std_eps = float(cfg["grouping"]["reward_std_eps"])
    max_seq_len = int(cfg["max_seq_len"])

    grouped: dict[str, list[tuple[dict[str, Any], bool]]] = {}
    fixture_digests: list[str] = []
    seen_bundle_episode_ids: set[str] = set()
    seen_bundle_attempt_ids: set[str] = set()
    for bundle in bundles:
        if not isinstance(bundle, dict):
            raise PilotError("invalid_field", "rollout bundle must be a JSON object")
        assert_redaction_clean(bundle, "train_bundle")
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
        validate_permissions(bundle.get("permissions"))
        fixture_ok = verify_bundle_fixture_digest(bundle)
        episodes = bundle.get("episodes")
        if not isinstance(episodes, list):
            raise PilotError("invalid_field", "rollout bundle `episodes` must be a list")
        if not episodes and not fixture_ok:
            raise PilotError("integrity_violation", "rollout bundle fixture_digest verification failed")
        fixture_digests.append(str(bundle.get("fixture_digest", "")))
        for ep in episodes:
            if not isinstance(ep, dict):
                raise PilotError("invalid_field", "rollout episode must be an object")
            eid_raw = ep.get("episode_id")
            if isinstance(eid_raw, str) and eid_raw.strip():
                eid_norm = eid_raw.strip()
                if eid_norm in seen_bundle_episode_ids:
                    raise PilotError(
                        "integrity_violation",
                        f"duplicate training episode_id `{eid_norm}` across supplied rollout bundles/groups",
                    )
                seen_bundle_episode_ids.add(eid_norm)
            aid_raw = ep.get("attempt_id")
            if isinstance(aid_raw, str) and aid_raw.strip():
                aid_norm = aid_raw.strip()
                if aid_norm in seen_bundle_attempt_ids:
                    raise PilotError(
                        "integrity_violation",
                        f"duplicate training attempt_id `{aid_norm}` across supplied rollout bundles/groups",
                    )
                seen_bundle_attempt_ids.add(aid_norm)
            turns_raw = ep.get("turns")
            if isinstance(turns_raw, list):
                for turn in turns_raw:
                    if isinstance(turn, dict):
                        t_aid_raw = turn.get("attempt_id")
                        if isinstance(t_aid_raw, str) and t_aid_raw.strip():
                            t_aid_norm = t_aid_raw.strip()
                            if t_aid_norm in seen_bundle_attempt_ids:
                                raise PilotError(
                                    "integrity_violation",
                                    f"duplicate training turn attempt_id `{t_aid_norm}` across supplied rollout bundles/groups",
                                )
                            seen_bundle_attempt_ids.add(t_aid_norm)
            gid_raw = ep.get("group_id")
            gid = gid_raw.strip() if isinstance(gid_raw, str) and gid_raw.strip() else "<missing_group_id>"
            grouped.setdefault(gid, []).append((ep, fixture_ok))

    counts = {"total": 0, "usable": 0, "flat": 0, "invalid": 0, "unavailable": 0}
    rejections: dict[str, int] = {}
    group_records: list[dict[str, Any]] = []
    batch_groups: list[dict[str, Any]] = []
    total_episodes = 0
    total_turns = 0
    total_trainable = 0

    for gid in sorted(grouped):
        entries = sorted(
            grouped[gid],
            key=lambda item: (
                item[0].get("retry_index", 0) if _is_int(item[0].get("retry_index")) else -1,
                str(item[0].get("episode_id", "")),
            ),
        )
        counts["total"] += 1
        rec, bg = _classify_group(gid, entries, cfg, active_pv, expected_adapter_digest, min_group, allow_budget, std_eps, max_seq_len)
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
            f"at least 1 usable training group with >= {min_group} completed reproducible attempts bound to one task and one immutable behavior policy with non-zero reward variance (std > {std_eps:e})"
        )
        if counts["total"] == 0:
            missing_evidence.append(
                "fresh scored training-split rollout interchange bundles containing candidate task groups"
            )
        if counts["flat"] > 0:
            missing_evidence.append(
                f"reward contrast across attempts: {counts['flat']} candidate group(s) were flat (zero reward variance)"
            )
        if counts["invalid"] > 0:
            inv_reasons = [
                f"{k}={v}"
                for k, v in sorted(rejections.items())
                if k
                not in (
                    "flat_reward_variance",
                    "infrastructure_failure",
                    "cancelled_episode",
                    "cancelled_turn",
                    "budget_exhausted",
                    "insufficient_group_size",
                    "empty_group",
                )
            ]
            missing_evidence.append(
                f"remediation of {counts['invalid']} invalid group(s) ({', '.join(inv_reasons)})"
            )
        if counts["unavailable"] > 0:
            missing_evidence.append(
                f"complete operational rollout coverage: {counts['unavailable']} group(s) were unavailable"
            )

    job_digest = compute_job_identity_digest(cfg)

    probe: dict[str, Any] = {
        "schema_version": PROBE_SCHEMA,
        "pilot_id": cfg["pilot_id"],
        "job_identity_digest": job_digest,
        "base_family": family,
        "base_model_repo": cfg["base"]["repo_id"],
        "base_model_revision": cfg["base"]["revision"],
        "expected_policy_version": active_pv,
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
        "base": _canonical_base(cfg["base"]),
        "template": cfg["template"],
        "split": cfg["train_split"],
        "target_modules": [s.strip() for s in cfg["lora"]["target_modules"]],
        "frozen_module_families": cfg["frozen_module_families"],
        "groups": batch_groups,
        "total_groups": len(batch_groups),
        "total_episodes": total_episodes,
        "total_turns": total_turns,
        "total_trainable_tokens": total_trainable,
    }
    batch["batch_digest"] = "sha256:" + sha256_hex(canonical_json(batch).encode("utf-8"))
    assert_redaction_clean(probe, "baseline_probe")
    assert_redaction_clean(batch, "grpo_batch")
    return probe, batch


def _classify_group(
    gid: str,
    entries: list[tuple[dict[str, Any], bool]],
    cfg: dict[str, Any],
    expected_pv: str,
    expected_adapter_digest: str | None,
    min_group: int,
    allow_budget: bool,
    std_eps: float,
    max_seq_len: int,
) -> tuple[dict[str, Any], dict[str, Any] | None]:
    eps = [ep for ep, _ in entries]
    first = eps[0] if eps else {}
    ep_ids = [str(e.get("episode_id", "")) for e in eps]

    def reject(
        cls: str,
        code: str,
        detail: str,
        mean_reward: float | None = None,
        trainable_tokens: int = 0,
        sampling_evidence_digest: str | None = None,
        reward_evidence_digests: list[str] | None = None,
    ) -> tuple[dict[str, Any], None]:
        return (
            {
                "group_id": gid,
                "classification": cls,
                "reason_code": code,
                "reason_detail": detail,
                "episode_count": len(eps),
                "episode_ids": ep_ids,
                "task_id": first.get("task", {}).get("task_id") if isinstance(first.get("task"), dict) else None,
                "case_identity": (
                    first.get("task", {}).get("case_identity") if isinstance(first.get("task"), dict) else None
                ),
                "policy_version": (
                    first.get("policy", {}).get("policy_version") if isinstance(first.get("policy"), dict) else None
                ),
                "mean_reward": mean_reward,
                "std_reward": 0.0 if mean_reward is not None else None,
                "advantages": [],
                "trainable_tokens": trainable_tokens,
                "sampling_evidence_digest": sampling_evidence_digest,
                "reward_evidence_digests": reward_evidence_digests if reward_evidence_digests is not None else [],
            },
            None,
        )

    if gid == "<missing_group_id>":
        return reject("invalid", "missing_group_id", "episode group_id is empty")

    if any(not fixture_ok for _, fixture_ok in entries):
        return reject("invalid", "bundle_fixture_digest_mismatch", "rollout bundle fixture_digest failed verification")

    if not eps:
        return reject("unavailable", "empty_group", "no episodes in group")

    # Pass 1: Hard integrity / identity / contamination checks -> `invalid`.
    seen_ep: set[str] = set()
    seen_attempt: set[str] = set()
    seen_retry: set[int] = set()
    for ep in eps:
        eid = ep.get("episode_id")
        aid = ep.get("attempt_id")
        retry = ep.get("retry_index")
        if not isinstance(eid, str) or not eid.strip() or not isinstance(aid, str) or not aid.strip():
            return reject("invalid", "missing_episode_identity", "episode_id or attempt_id is empty")
        if not _is_int(retry) or retry < 0:
            return reject("invalid", "duplicate_identity", "invalid retry_index")
        if eid in seen_ep or aid in seen_attempt or retry in seen_retry:
            return reject("invalid", "duplicate_identity", "duplicate episode_id, attempt_id, or retry_index")
        seen_ep.add(eid)
        seen_attempt.add(aid)
        seen_retry.add(retry)

        reward = ep.get("reward")
        if not isinstance(reward, dict):
            return reject("invalid", "invalid_task_or_grader_identity", f"episode `{eid}` missing reward object")
        if reward.get("outcome_kind") == "contaminated":
            return reject("invalid", "contaminated_episode", f"episode `{eid}` contaminated")
        task_err = _validate_episode_task_and_grader(ep)
        if task_err is not None:
            return reject("invalid", "invalid_task_or_grader_identity", task_err)
        if ep.get("task") != first.get("task"):
            return reject("invalid", "mixed_task_identity", "mixed tasks in group")
        if ep.get("policy") != first.get("policy") or not _policy_matches_config(ep.get("policy"), cfg, expected_pv, expected_adapter_digest):
            return reject(
                "invalid",
                "policy_identity_mismatch",
                f"episode `{eid}` policy does not match expected immutable policy/base/template",
            )
        if not _is_finite_num(reward.get("score")):
            return reject("invalid", "non_finite_reward", f"episode `{eid}` has non-finite reward")
        if reward.get("outcome_kind") == "completed" and reward.get("reproducible") is not True:
            return reject("invalid", "unreproducible_reward", f"episode `{eid}` reproducible=false")

    # Pass 2: Operational availability checks -> `unavailable`.
    for ep in eps:
        outcome = ep["reward"].get("outcome_kind")
        if outcome == "completed":
            pass
        elif outcome == "budget_exhausted":
            if allow_budget:
                if ep["reward"].get("reproducible") is not True:
                    return reject("invalid", "unreproducible_reward", f"budget_exhausted episode `{ep['episode_id']}` reproducible=false")
            else:
                return reject("unavailable", "budget_exhausted", "budget exhausted")
        elif outcome == "cancelled":
            return reject("unavailable", "cancelled_episode", "episode cancelled")
        elif outcome == "infrastructure_failure":
            return reject("unavailable", "infrastructure_failure", "infrastructure failure")
        elif outcome == "contaminated":
            return reject("invalid", "contaminated_episode", "episode contaminated")
        else:
            return reject("invalid", "invalid_trajectory_or_sampling", f"unknown outcome_kind `{outcome}`")

        turns = ep.get("turns")
        if isinstance(turns, list):
            for turn in turns:
                if isinstance(turn, dict) and turn.get("finish_reason") == "cancelled":
                    return reject("unavailable", "cancelled_turn", "turn cancelled")

    # Pass 3: Detailed trajectory, token, logprob, mask, ordering, and sampling support integrity -> `invalid`.
    sampling_evidence: list[dict[str, Any]] = []
    reward_evidence_digests: list[str] = []
    group_trainable_tokens = 0
    rewards: list[float] = []
    for ep in eps:
        turns = ep.get("turns")
        if not isinstance(turns, list) or not turns:
            return reject("invalid", "empty_turns", f"episode `{ep['episode_id']}` has zero turns")
        prev_turn_index: int | None = None
        prev_epoch: int | None = None
        for t in turns:
            if not isinstance(t, dict):
                return reject("invalid", "invalid_trajectory_or_sampling", "turn is not an object")
            ti = t.get("turn_index")
            ce = t.get("context_epoch")
            if not _is_int(ti) or ti < 0:
                return reject("invalid", "non_monotonic_turn_index", "invalid turn_index")
            if not _is_int(ce) or ce < 0:
                return reject("invalid", "regressed_context_epoch", "invalid context_epoch")
            if prev_turn_index is not None and ti <= prev_turn_index:
                return reject("invalid", "non_monotonic_turn_index", f"episode `{ep['episode_id']}` non-monotonic turn_index")
            if prev_epoch is not None and ce < prev_epoch:
                return reject("invalid", "regressed_context_epoch", f"episode `{ep['episode_id']}` regressed context_epoch")
            prev_turn_index = ti
            prev_epoch = ce

            t_aid = t.get("attempt_id")
            if not isinstance(t_aid, str) or not t_aid.strip():
                return reject("invalid", "invalid_trajectory_or_sampling", "empty turn attempt_id")
            if t_aid in seen_attempt:
                return reject("invalid", "duplicate_attempt_id", f"duplicate turn attempt_id `{t_aid}`")
            seen_attempt.add(t_aid)

            trainable, turn_err = _validate_turn_for_pilot(t, expected_pv, max_seq_len)
            if turn_err is not None or trainable is None:
                return reject("invalid", "invalid_trajectory_or_sampling", f"episode `{ep['episode_id']}` turn {ti}: {turn_err}")
            if cfg["base"]["family"] == "glimmer" and any(
                token in (200091, 200092) or token >= 202048
                for field in ("prompt_token_ids", "sampled_token_ids") for token in t[field]
            ):
                return reject("invalid", "invalid_trajectory_or_sampling", "unbound media or invalid Glimmer token")
            group_trainable_tokens += trainable
            sampling_evidence.append(
                {
                    "attempt_id": t_aid,
                    "turn_index": ti,
                    "sampling_support": t["sampling_support"],
                    "sampled_len": len(t["sampled_token_ids"]),
                }
            )
        reward_evidence_digests.append(ep["reward"]["evidence_digest"])
        rewards.append(float(ep["reward"]["score"]))

    # Pass 4: Minimum group size check -> `unavailable`.
    if len(eps) < min_group:
        return reject("unavailable", "insufficient_group_size", f"{len(eps)} < min_group_size {min_group}")

    sampling_evidence_digest = "sha256:" + sha256_hex(jcs_canonicalize(sampling_evidence).encode("utf-8"))

    # Pass 5: Reward variance / GRPO advantage normalization -> `flat` vs `usable`.
    kind, mean, std, advs = compute_group_advantages(rewards, std_eps)
    if kind == "flat":
        return reject(
            "flat",
            "flat_reward_variance",
            f"flat rewards (mean={mean:.6f})",
            mean_reward=mean,
            trainable_tokens=group_trainable_tokens,
            sampling_evidence_digest=sampling_evidence_digest,
            reward_evidence_digests=reward_evidence_digests,
        )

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
                "reward_score": float(ep["reward"]["score"]),
                "reward_passed": bool(ep["reward"]["passed"]),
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
        "trainable_tokens": group_trainable_tokens,
        "sampling_evidence_digest": sampling_evidence_digest,
        "reward_evidence_digests": reward_evidence_digests,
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


def inspect_safetensors_header(path: Path, error_code: str = "peft_verification_failed") -> dict[str, Any]:
    reject_parent_dir_components(path, "safetensors_path")
    if path.is_symlink():
        raise PilotError("symlink_not_allowed", f"symlink refused at `{path}`")
    if not path.is_file():
        raise PilotError(error_code, f"safetensors file `{path}` does not exist or is not a regular file")
    file_len = path.stat().st_size
    if file_len < 8:
        raise PilotError(error_code, f"safetensors file `{path}` is shorter than 8 bytes")
    with path.open("rb") as f:
        header_len = struct.unpack("<Q", f.read(8))[0]
        if header_len == 0 or header_len > MAX_SAFETENSORS_HEADER_BYTES:
            raise PilotError(error_code, f"invalid safetensors header_len {header_len}")
        data_start = 8 + header_len
        if data_start > file_len:
            raise PilotError(error_code, "safetensors header extends past EOF")
        data_len = file_len - data_start
        header_bytes = f.read(header_len)
    try:
        header = json.loads(header_bytes.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as err:
        raise PilotError(error_code, f"invalid safetensors header JSON: {err}") from err
    if not isinstance(header, dict):
        raise PilotError(error_code, "safetensors header is not a JSON object")

    metadata: dict[str, str] = {}
    tensors: dict[str, dict[str, Any]] = {}
    for key, val in header.items():
        if key == "__metadata__":
            if not isinstance(val, dict):
                raise PilotError(error_code, "safetensors __metadata__ is not an object")
            for mk, mv in val.items():
                if not isinstance(mk, str) or not isinstance(mv, str):
                    raise PilotError(error_code, f"safetensors metadata `{mk}` is not a string")
                metadata[mk] = mv
            continue
        if not isinstance(val, dict):
            raise PilotError(error_code, f"safetensors tensor `{key}` entry is not an object")
        dtype = val.get("dtype")
        if dtype not in SAFETENSORS_DTYPE_SIZES:
            raise PilotError(error_code, f"tensor `{key}` has unsupported dtype `{dtype}`")
        shape = val.get("shape")
        if not isinstance(shape, list) or any(not _is_int(d) or d < 0 for d in shape):
            raise PilotError(error_code, f"tensor `{key}` has invalid shape")
        elem_count = 1
        for d in shape:
            elem_count *= d
        offsets = val.get("data_offsets")
        if (
            not isinstance(offsets, list)
            or len(offsets) != 2
            or not _is_int(offsets[0])
            or not _is_int(offsets[1])
        ):
            raise PilotError(error_code, f"tensor `{key}` has invalid data_offsets")
        start, end = offsets
        if start < 0 or end < start or end > data_len:
            raise PilotError(error_code, f"tensor `{key}` offsets [{start}, {end}] exceed data section ({data_len})")
        expected_bytes = elem_count * SAFETENSORS_DTYPE_SIZES[dtype]
        if end - start != expected_bytes:
            raise PilotError(error_code, f"tensor `{key}` span {end - start} != expected {expected_bytes}")
        tensors[key] = {"dtype": dtype, "shape": shape, "data_offsets": [start, end]}

    return {"header_len": header_len, "file_len": file_len, "metadata": metadata, "tensors": tensors}


def verify_peft_dir(peft_dir: Path, cfg: dict[str, Any]) -> dict[str, Any]:
    reject_parent_dir_components(peft_dir, "peft_dir")
    if peft_dir.is_symlink():
        raise PilotError("symlink_not_allowed", f"symlink refused at `{peft_dir}`")
    if not peft_dir.is_dir():
        raise PilotError("peft_verification_failed", f"invalid PEFT directory `{peft_dir}`")
    entries: list[str] = []
    for p in peft_dir.iterdir():
        if p.is_symlink():
            raise PilotError("symlink_not_allowed", f"symlink refused at `{p}`")
        if not p.is_file():
            raise PilotError("peft_verification_failed", f"PEFT entry `{p}` must be a regular file")
        entries.append(p.name)
    entries.sort()
    if entries != ["adapter_config.json", "adapter_model.safetensors"]:
        raise PilotError(
            "peft_verification_failed",
            f"PEFT directory must contain ONLY adapter_config.json and adapter_model.safetensors, found {entries}",
        )
    cfg_bytes = (peft_dir / "adapter_config.json").read_bytes()
    try:
        acfg = json.loads(cfg_bytes.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as err:
        raise PilotError("peft_verification_failed", f"invalid adapter_config.json: {err}") from err
    if not isinstance(acfg, dict):
        raise PilotError("peft_verification_failed", "adapter_config.json must be a JSON object")
    assert_redaction_clean(acfg, "adapter_config.json")
    if acfg.get("peft_type") != "LORA":
        raise PilotError("peft_verification_failed", "adapter_config.json peft_type must be LORA")
    base = _canonical_base(cfg["base"])
    cfg_repo = acfg.get("base_model_name_or_path")
    if not isinstance(cfg_repo, str) or cfg_repo.strip().lower() != base["repo_id"].lower():
        raise PilotError(
            "peft_verification_failed",
            f"adapter_config.json base_model_name_or_path `{cfg_repo}` != `{base['repo_id']}`",
        )
    if acfg.get("revision") != base["revision"]:
        raise PilotError(
            "peft_verification_failed",
            f"adapter_config.json revision `{acfg.get('revision')}` != `{base['revision']}`",
        )
    if not _is_int(acfg.get("r")) or acfg["r"] != cfg["lora"]["rank"]:
        raise PilotError("peft_verification_failed", "adapter_config.json r does not match configured rank")
    if not _is_finite_num(acfg.get("lora_alpha")) or canonical_f64_bits(
        float(acfg["lora_alpha"])
    ) != canonical_f64_bits(float(cfg["lora"]["alpha"])):
        raise PilotError("peft_verification_failed", "adapter_config.json lora_alpha does not match configured alpha")
    if acfg.get("use_rslora") is not bool(cfg["lora"]["use_rslora"]):
        raise PilotError("peft_verification_failed", "adapter_config.json use_rslora mismatch")
    tp = acfg.get("target_parameters")
    if tp is not None:
        if not isinstance(tp, list):
            raise PilotError("peft_verification_failed", "adapter_config.json target_parameters must be an empty list")
        if tp:
            raise PilotError(
                "unsupported_or_frozen_target",
                "adapter_config.json target_parameters must remain empty in the bounded pilot",
            )
    cfg_mods = acfg.get("target_modules")
    if not isinstance(cfg_mods, list) or any(not isinstance(m, str) or not m.strip() for m in cfg_mods):
        raise PilotError("peft_verification_failed", "adapter_config.json target_modules must be a list of strings")
    trimmed_mods = [m.strip() for m in cfg_mods]
    if len(set(trimmed_mods)) != len(trimmed_mods):
        raise PilotError("peft_verification_failed", "adapter_config.json target_modules contains duplicates")
    expected_mods = {m.strip() for m in cfg["lora"]["target_modules"]}
    if set(trimmed_mods) != expected_mods:
        raise PilotError("peft_verification_failed", "adapter_config.json target_modules mismatch")

    weights_path = peft_dir / "adapter_model.safetensors"
    st_header = inspect_safetensors_header(weights_path, "peft_verification_failed")
    assert_redaction_clean(st_header["metadata"], "adapter_model.safetensors.__metadata__")
    for mk in st_header["metadata"]:
        lower = mk.lower()
        if any(sub in lower for sub in FORBIDDEN_PEFT_METADATA_SUBSTRINGS):
            raise PilotError(
                "peft_verification_failed",
                f"adapter_model.safetensors __metadata__ contains forbidden optimizer/resume key `{mk}`",
            )
    allowed = [t.strip() for t in cfg["lora"]["target_modules"]]
    tensor_keys = list(st_header["tensors"].keys())
    if not tensor_keys:
        raise PilotError("peft_verification_failed", "adapter_model.safetensors has zero tensors")
    for k in tensor_keys:
        verify_single_adapter_tensor_key(k, allowed)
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


def verify_single_adapter_tensor_key(key: str, allowed_targets: set[str] | list[str]) -> None:
    if not isinstance(key, str) or not key.endswith((".lora_A.weight", ".lora_B.weight")):
        raise PilotError("unexpected_tensor_mutation", f"unexpected non-LoRA tensor `{key}`")
    stem = key.rsplit(".lora_", 1)[0]
    if not stem.startswith("base_model.model.model.language_model.layers."):
        raise PilotError("unexpected_tensor_mutation", f"unexpected tensor prefix `{key}`")
    rest = stem[len("base_model.model.model.language_model.layers.") :]
    if "." not in rest:
        raise PilotError("unexpected_tensor_mutation", f"malformed tensor key `{key}`")
    digits, suffix = rest.split(".", 1)
    if not digits or not digits.isascii() or not digits.isdigit():
        raise PilotError("unexpected_tensor_mutation", f"malformed layer index in `{key}`")
    if forbidden_target_reason(suffix) is not None:
        raise PilotError("unsupported_or_frozen_target", f"tensor `{key}` targets forbidden frozen projection")
    if not any(_target_admits_tensor(t, digits, suffix) for t in allowed_targets):
        raise PilotError(
            "unexpected_tensor_mutation",
            f"tensor `{key}` is outside declared target_modules",
        )


def verify_resume_dir(
    resume_dir: Path,
    peft_dir: Path,
    cfg: dict[str, Any],
    expected_checkpoint_digest: str | None = None,
    expected_policy_version: str | None = None,
) -> dict[str, Any]:
    ensure_disjoint_artifact_dirs(peft_dir, resume_dir)
    if resume_dir.is_symlink():
        raise PilotError("symlink_not_allowed", f"symlink refused at `{resume_dir}`")
    if not resume_dir.is_dir():
        raise PilotError("incomplete_resume_state", f"resume_dir `{resume_dir}` does not exist or is not a directory")

    present: list[str] = []
    for p in resume_dir.iterdir():
        if p.is_symlink():
            raise PilotError("symlink_not_allowed", f"symlink refused at `{p}`")
        if not p.is_file():
            raise PilotError("corrupt_resume_state", f"resume entry `{p}` must be a regular file")
        present.append(p.name)
    present.sort()
    if "complete.json" not in present:
        raise PilotError("incomplete_resume_state", "missing atomic commit marker `complete.json`")
    if any(req not in present for req in REQUIRED_RESUME_DATA_FILES):
        raise PilotError("incomplete_resume_state", f"missing required resume file(s): found {present}")
    if present != REQUIRED_RESUME_ALL_FILES:
        raise PilotError("corrupt_resume_state", f"unexpected resume_dir contents: {present}")

    try:
        manifest = json.loads((resume_dir / "complete.json").read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as err:
        raise PilotError("corrupt_resume_state", f"invalid complete.json: {err}") from err
    if not isinstance(manifest, dict):
        raise PilotError("corrupt_resume_state", "complete.json must be a JSON object")
    assert_redaction_clean(manifest, "complete.json")
    if manifest.get("schema_version") != NATIVE_RESUME_SCHEMA:
        raise PilotError("unsupported_schema_version", f"expected `{NATIVE_RESUME_SCHEMA}`")
    manifest_files = manifest.get("files")
    if not isinstance(manifest_files, dict) or set(manifest_files.keys()) != REQUIRED_RESUME_DATA_FILES:
        raise PilotError(
            "corrupt_resume_state",
            "complete.json files must contain exactly resume_state.json, optimizer_state.safetensors, and policy_state.json",
        )

    h = hashlib.sha256()
    h.update(f"schema_version={manifest['schema_version']}\n".encode("utf-8"))
    for fname in sorted(REQUIRED_RESUME_DATA_FILES):
        entry = manifest_files[fname]
        if (
            not isinstance(entry, dict)
            or not _is_int(entry.get("size_bytes"))
            or entry["size_bytes"] < 0
            or not is_sha256_hex(entry.get("sha256"))
        ):
            raise PilotError("corrupt_resume_state", f"invalid manifest entry for `{fname}`")
        fpath = resume_dir / fname
        if fpath.stat().st_size != entry["size_bytes"] or sha256_file_hex(fpath) != entry["sha256"]:
            raise PilotError("corrupt_resume_state", f"integrity mismatch for `{fname}`")
        h.update(f"{fname} {entry['size_bytes']} {entry['sha256']}\n".encode("utf-8"))
    recomputed = "sha256:" + h.hexdigest()
    if manifest.get("checkpoint_digest") != recomputed:
        raise PilotError("corrupt_resume_state", "checkpoint_digest mismatch")
    if expected_checkpoint_digest is not None and manifest["checkpoint_digest"] != expected_checkpoint_digest:
        raise PilotError("resume_identity_conflict", "expected_checkpoint_digest mismatch")

    try:
        state = json.loads((resume_dir / "resume_state.json").read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as err:
        raise PilotError("corrupt_resume_state", f"invalid resume_state.json: {err}") from err
    if not isinstance(state, dict):
        raise PilotError("corrupt_resume_state", "resume_state.json must be a JSON object")
    assert_redaction_clean(state, "resume_state.json")
    if state.get("schema_version") != NATIVE_RESUME_SCHEMA:
        raise PilotError("unsupported_schema_version", f"expected `{NATIVE_RESUME_SCHEMA}` in resume_state.json")
    if state.get("status") != "committed":
        raise PilotError("non_committed_resume_status", f"status `{state.get('status')}` != `committed`")

    expected_job_digest = compute_job_identity_digest(cfg)
    if state.get("job_identity_digest") != expected_job_digest:
        raise PilotError("resume_identity_conflict", "job_identity_digest mismatch")
    state_base = state.get("base")
    if not isinstance(state_base, dict) or _canonical_base_matches(state_base, cfg["base"]) is False:
        raise PilotError("resume_identity_conflict", "base model identity mismatch in resume_state.json")
    if state.get("template") != cfg["template"]:
        raise PilotError("resume_identity_conflict", "template identity mismatch in resume_state.json")
    if state.get("dataset_digest") != cfg["train_dataset_manifest_digest"].strip():
        raise PilotError("resume_identity_conflict", "dataset_digest mismatch")
    if not _is_int(state.get("step")) or state["step"] < 0 or not _is_int(state.get("optimizer_step")) or state["optimizer_step"] < 0:
        raise PilotError("corrupt_resume_state", "invalid step / optimizer_step in resume_state.json")
    if not _is_int(state.get("consumed_gpu_seconds")) or state["consumed_gpu_seconds"] < 0:
        raise PilotError(
            "corrupt_resume_state",
            "missing or invalid consumed_gpu_seconds in resume_state.json",
        )
    if not _is_finite_num(state.get("consumed_spend_usd")) or float(state["consumed_spend_usd"]) < 0.0:
        raise PilotError(
            "corrupt_resume_state",
            "missing or invalid consumed_spend_usd in resume_state.json",
        )
    if not isinstance(state.get("policy_version"), str) or not state["policy_version"].strip():
        raise PilotError("corrupt_resume_state", "missing policy_version in resume_state.json")

    try:
        policy_state = json.loads((resume_dir / "policy_state.json").read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as err:
        raise PilotError("corrupt_resume_state", f"invalid policy_state.json: {err}") from err
    if not isinstance(policy_state, dict):
        raise PilotError("corrupt_resume_state", "policy_state.json must be a JSON object")
    assert_redaction_clean(policy_state, "policy_state.json")
    if policy_state.get("policy_version") != state["policy_version"]:
        raise PilotError("resume_identity_conflict", "policy_state.json policy_version != resume_state.json policy_version")
    if expected_policy_version is not None and state["policy_version"] != expected_policy_version:
        raise PilotError("resume_identity_conflict", "resume policy_version != expected_policy_version")

    inspect_safetensors_header(resume_dir / "optimizer_state.safetensors", "corrupt_resume_state")

    peft_receipt = verify_peft_dir(peft_dir, cfg)
    if state.get("adapter_digest") != peft_receipt["adapter_digest"]:
        raise PilotError("resume_identity_conflict", "PEFT adapter_digest mismatch")
    if state.get("peft_config_sha256") != peft_receipt["config_sha256"]:
        raise PilotError("resume_identity_conflict", "PEFT config_sha256 mismatch")
    if state.get("peft_weights_sha256") != peft_receipt["weights_sha256"]:
        raise PilotError("resume_identity_conflict", "PEFT weights_sha256 mismatch")

    rng_state = state.get("rng_state")
    rng_draw_counter = 0
    if isinstance(rng_state, dict) and "draw_counter" in rng_state:
        if not _is_int(rng_state["draw_counter"]) or rng_state["draw_counter"] < 0:
            raise PilotError("corrupt_resume_state", "invalid rng_state.draw_counter in resume_state.json")
        rng_draw_counter = rng_state["draw_counter"]
    accepted_groups = 0
    if "accepted_groups" in policy_state:
        if not _is_int(policy_state["accepted_groups"]) or policy_state["accepted_groups"] < 0:
            raise PilotError("corrupt_resume_state", "invalid accepted_groups in policy_state.json")
        accepted_groups = policy_state["accepted_groups"]

    return {
        "resume_dir": str(resume_dir),
        "checkpoint_digest": recomputed,
        "job_identity_digest": expected_job_digest,
        "adapter_digest": peft_receipt["adapter_digest"],
        "step": state["step"],
        "optimizer_step": state["optimizer_step"],
        "consumed_gpu_seconds": int(state["consumed_gpu_seconds"]),
        "consumed_spend_usd": float(state["consumed_spend_usd"]),
        "policy_version": state["policy_version"],
        "rng_draw_counter": rng_draw_counter,
        "accepted_groups": accepted_groups,
    }


def _committed_resume_receipt_from_verified(verified: dict[str, Any]) -> dict[str, Any]:
    return {
        "resume_dir": verified["resume_dir"],
        "checkpoint_digest": verified["checkpoint_digest"],
        "job_identity_digest": verified["job_identity_digest"],
        "adapter_digest": verified["adapter_digest"],
        "step": verified["step"],
        "optimizer_step": verified["optimizer_step"],
    }


def _canonical_base_matches(state_base: dict[str, Any], cfg_base: dict[str, Any]) -> bool:
    expected = _canonical_base(cfg_base)
    if state_base.get("family") != expected["family"]:
        return False
    if not isinstance(state_base.get("repo_id"), str) or state_base["repo_id"].strip() != expected["repo_id"]:
        return False
    if not isinstance(state_base.get("revision"), str) or state_base["revision"].strip() != expected["revision"]:
        return False
    if state_base.get("config_sha256") != expected["config_sha256"]:
        return False
    if state_base.get("build_dtype") != expected["build_dtype"]:
        return False
    if bool(state_base.get("proof_base", False)) != expected["proof_base"]:
        return False
    return True


def _validate_rollout_policy_identity(policy: Any, episode_id: str) -> None:
    if not isinstance(policy, dict):
        raise PilotError("invalid_field", f"dev_bundle episode `{episode_id}` missing policy object")
    for field in ("policy_version", "base_model_repo", "base_model_revision"):
        if not isinstance(policy.get(field), str) or not policy[field].strip():
            raise PilotError(
                "missing_required_field",
                f"dev_bundle episode `{episode_id}` missing required policy field `{field}`",
            )
    if policy.get("base_family") not in ("qwen4_moe", "qwen38_dense", "glimmer"):
        raise PilotError(
            "invalid_field",
            f"dev_bundle episode `{episode_id}` has invalid policy.base_family `{policy.get('base_family')}`",
        )
    if not is_sha256_hex(policy.get("base_config_sha256")):
        raise PilotError(
            "invalid_digest",
            f"dev_bundle episode `{episode_id}` policy.base_config_sha256 must be 64 lowercase hex chars",
        )
    adapter = policy.get("adapter_digest")
    if adapter is not None and not is_digest_ref(adapter):
        raise PilotError(
            "invalid_digest",
            f"dev_bundle episode `{episode_id}` policy.adapter_digest must be sha256:<64-hex>",
        )
    validate_template_identity(policy.get("template"), f"dev_bundle.episodes[{episode_id}].policy.template")
    if policy["base_family"] == "glimmer":
        validate_glimmer_identity(
            (policy["base_model_repo"], policy["base_model_revision"], policy["base_config_sha256"]),
            policy["template"],
        )


def _validate_rollout_turn_strict(turn: Any, episode_id: str, expected_pv: str) -> None:
    if not isinstance(turn, dict):
        raise PilotError("invalid_field", f"dev_bundle episode `{episode_id}` turn is not an object")
    attempt_id = turn.get("attempt_id")
    if not isinstance(attempt_id, str) or not attempt_id.strip():
        raise PilotError("missing_required_field", f"dev_bundle episode `{episode_id}` turn missing attempt_id")
    turn_pv = turn.get("policy_version")
    if not isinstance(turn_pv, str) or not turn_pv.strip():
        raise PilotError("missing_required_field", f"dev_bundle episode `{episode_id}` turn missing policy_version")
    if turn_pv != expected_pv:
        raise PilotError(
            "invalid_field",
            f"dev_bundle episode `{episode_id}` turn policy_version `{turn_pv}` != `{expected_pv}`",
        )
    if turn.get("finish_reason") != "stop":
        raise PilotError(
            "invalid_field",
            f"dev_bundle episode `{episode_id}` turn has non-trainable finish_reason `{turn.get('finish_reason')}`",
        )
    p_ids = turn.get("prompt_token_ids")
    s_ids = turn.get("sampled_token_ids")
    lps = turn.get("processed_logprobs")
    mask = turn.get("action_mask")
    if (
        not isinstance(p_ids, list)
        or not isinstance(s_ids, list)
        or not p_ids
        or not s_ids
        or any(not _is_int(x) or x < 0 for x in p_ids)
        or any(not _is_int(x) or x < 0 for x in s_ids)
    ):
        raise PilotError(
            "invalid_field",
            f"dev_bundle episode `{episode_id}` turn prompt_token_ids/sampled_token_ids must be non-empty uint lists",
        )
    if not isinstance(lps, list) or len(lps) != len(s_ids):
        raise PilotError("invalid_field", f"dev_bundle episode `{episode_id}` turn processed_logprobs length mismatch")
    for lp in lps:
        if not _is_finite_num(lp) or float(lp) > 0.0:
            raise PilotError("invalid_field", f"dev_bundle episode `{episode_id}` turn invalid logprob {lp}")
    validate_sampling_support(turn.get("sampling_support"), f"dev_bundle.episodes[{episode_id}].turn.sampling_support")
    total_len = len(p_ids) + len(s_ids)
    if not isinstance(mask, list) or len(mask) != total_len:
        raise PilotError("invalid_field", f"dev_bundle episode `{episode_id}` turn action_mask length mismatch")
    for m in mask:
        if not _is_int(m) or m not in (0, 1):
            raise PilotError("invalid_field", f"dev_bundle episode `{episode_id}` turn invalid action_mask value {m!r}")
    if any(m != 0 for m in mask[: len(p_ids)]):
        raise PilotError(
            "invalid_field",
            f"dev_bundle episode `{episode_id}` turn marks prompt/tool-output token as trainable",
        )
    if not any(m == 1 for m in mask[len(p_ids) :]):
        raise PilotError("invalid_field", f"dev_bundle episode `{episode_id}` turn has zero trainable tokens")
    tool_receipts = turn.get("tool_receipts", [])
    if not isinstance(tool_receipts, list):
        raise PilotError("invalid_field", f"dev_bundle episode `{episode_id}` turn tool_receipts must be a list")
    seen_call_ids: set[str] = set()
    for receipt in tool_receipts:
        if not isinstance(receipt, dict):
            raise PilotError("invalid_field", f"dev_bundle episode `{episode_id}` tool_receipt must be an object")
        for field in ("call_id", "tool_name", "outcome"):
            if not isinstance(receipt.get(field), str) or not receipt[field].strip():
                raise PilotError("missing_required_field", f"dev_bundle tool_receipt missing `{field}`")
        if not is_digest_ref(receipt.get("receipt_digest")):
            raise PilotError("invalid_digest", "dev_bundle tool_receipt.receipt_digest must be sha256:<64-hex>")
        cid = receipt["call_id"]
        if cid in seen_call_ids:
            raise PilotError("invalid_field", f"dev_bundle episode `{episode_id}` duplicate tool call_id `{cid}`")
        seen_call_ids.add(cid)


def validate_dev_bundle(cfg: dict[str, Any], dev_bundle: dict[str, Any]) -> None:
    if not isinstance(dev_bundle, dict):
        raise PilotError("invalid_field", "dev_bundle must be a JSON object")
    assert_redaction_clean(dev_bundle, "dev_bundle")
    if dev_bundle.get("schema_version") != ROLLOUT_SCHEMA:
        raise PilotError("unsupported_schema_version", f"expected `{ROLLOUT_SCHEMA}`")
    if dev_bundle.get("split") == "sealed_final":
        raise PilotError("sealed_final_split_forbidden", "refusing `sealed_final` dev bundle")
    if dev_bundle.get("split") != "development":
        raise PilotError("invalid_split_assignment", f"dev_bundle.split must be `development`, got `{dev_bundle.get('split')}`")
    for field in ("producer_repo", "producer_revision"):
        if not isinstance(dev_bundle.get(field), str) or not dev_bundle[field].strip():
            raise PilotError("missing_required_field", f"dev_bundle missing required field `{field}`")
    if not is_digest_ref(dev_bundle.get("dataset_manifest_digest")):
        raise PilotError("invalid_digest", "dev_bundle.dataset_manifest_digest must be sha256:<64-hex>")
    validate_permissions(dev_bundle.get("permissions"))

    episodes = dev_bundle.get("episodes")
    if not isinstance(episodes, list) or not episodes:
        raise PilotError("invalid_field", "development split bundle must contain at least one episode")

    seen_episode_ids: set[str] = set()
    seen_attempt_ids: set[str] = set()
    seen_group_retries: set[tuple[str, int]] = set()
    group_identities: dict[str, tuple[dict[str, Any], dict[str, Any]]] = {}

    for ep in episodes:
        if not isinstance(ep, dict):
            raise PilotError("invalid_field", "dev_bundle episode must be an object")
        eid = ep.get("episode_id")
        aid = ep.get("attempt_id")
        gid = ep.get("group_id")
        retry = ep.get("retry_index")
        if not isinstance(eid, str) or not eid.strip():
            raise PilotError("missing_required_field", "dev_bundle episode missing episode_id")
        if not isinstance(aid, str) or not aid.strip():
            raise PilotError("missing_required_field", f"dev_bundle episode `{eid}` missing attempt_id")
        if not isinstance(gid, str) or not gid.strip():
            raise PilotError("missing_required_field", f"dev_bundle episode `{eid}` missing group_id")
        if not _is_int(retry) or retry < 0:
            raise PilotError("invalid_field", f"dev_bundle episode `{eid}` has invalid retry_index `{retry}`")
        if eid in seen_episode_ids:
            raise PilotError("invalid_field", f"dev_bundle contains duplicate episode_id `{eid}`")
        seen_episode_ids.add(eid)
        if aid in seen_attempt_ids:
            raise PilotError("invalid_field", f"dev_bundle contains duplicate attempt_id `{aid}`")
        seen_attempt_ids.add(aid)
        if (gid, retry) in seen_group_retries:
            raise PilotError("invalid_field", f"dev_bundle contains duplicate group/retry ({gid}, {retry})")
        seen_group_retries.add((gid, retry))

        task_err = _validate_episode_task_and_grader(ep)
        if task_err is not None:
            raise PilotError("invalid_field", f"dev_bundle {task_err}")
        _validate_rollout_policy_identity(ep.get("policy"), eid)

        reward = ep.get("reward")
        if not isinstance(reward, dict):
            raise PilotError("invalid_field", f"dev_bundle episode `{eid}` missing reward object")
        if not _is_finite_num(reward.get("score")):
            raise PilotError("invalid_field", f"dev_bundle episode `{eid}` has non-finite reward")
        if not isinstance(reward.get("passed"), bool):
            raise PilotError("invalid_field", f"dev_bundle episode `{eid}` reward.passed must be boolean")
        if reward.get("reproducible") is not True:
            raise PilotError("invalid_field", f"dev_bundle episode `{eid}` reward.reproducible must be true")
        if reward.get("outcome_kind") != "completed":
            raise PilotError(
                "invalid_field",
                f"dev_bundle episode `{eid}` reward.outcome_kind `{reward.get('outcome_kind')}` must be `completed`",
            )

        if gid in group_identities:
            exp_task, exp_policy = group_identities[gid]
            if ep["task"] != exp_task:
                raise PilotError("invalid_field", f"dev_bundle group `{gid}` mixes task identities")
            if ep["policy"] != exp_policy:
                raise PilotError("invalid_field", f"dev_bundle group `{gid}` mixes policy identities")
        else:
            group_identities[gid] = (ep["task"], ep["policy"])

        turns = ep.get("turns")
        if not isinstance(turns, list) or not turns:
            raise PilotError("invalid_field", f"dev_bundle episode `{eid}` must contain at least one turn")
        prev_turn_index: int | None = None
        prev_epoch: int | None = None
        for turn in turns:
            if not isinstance(turn, dict):
                raise PilotError("invalid_field", f"dev_bundle episode `{eid}` turn must be an object")
            ti = turn.get("turn_index")
            ce = turn.get("context_epoch")
            if not _is_int(ti) or ti < 0:
                raise PilotError("invalid_field", f"dev_bundle episode `{eid}` has invalid turn_index `{ti}`")
            if not _is_int(ce) or ce < 0:
                raise PilotError("invalid_field", f"dev_bundle episode `{eid}` has invalid context_epoch `{ce}`")
            if prev_turn_index is not None and ti <= prev_turn_index:
                raise PilotError("invalid_field", f"dev_bundle episode `{eid}` has non-monotonic turn_index")
            if prev_epoch is not None and ce < prev_epoch:
                raise PilotError("invalid_field", f"dev_bundle episode `{eid}` has regressed context_epoch")
            prev_turn_index = ti
            prev_epoch = ce
            _validate_rollout_turn_strict(turn, eid, ep["policy"]["policy_version"])
            t_aid = turn["attempt_id"]
            if t_aid in seen_attempt_ids:
                raise PilotError("invalid_field", f"dev_bundle contains duplicate turn attempt_id `{t_aid}`")
            seen_attempt_ids.add(t_aid)

    if dev_bundle.get("dataset_manifest_digest") != cfg["dev_dataset_manifest_digest"]:
        raise PilotError(
            "integrity_violation",
            "dev_bundle dataset_manifest_digest does not match config dev_dataset_manifest_digest",
        )
    if not verify_bundle_fixture_digest(dev_bundle):
        raise PilotError("integrity_violation", "dev_bundle fixture_digest verification failed")


def check_train_dev_disjoint(train_bundles: list[dict[str, Any]], dev_bundle: dict[str, Any]) -> None:
    dev_fixture = dev_bundle.get("fixture_digest")
    train_cases: set[str] = set()
    train_lineages: set[str] = set()
    for b in train_bundles:
        if isinstance(dev_fixture, str) and b.get("fixture_digest") == dev_fixture:
            raise PilotError(
                "split_contamination",
                f"training and development bundles share fixture_digest `{dev_fixture}`",
            )
        for ep in b.get("episodes", []):
            task = ep.get("task", {})
            if isinstance(task, dict):
                if isinstance(task.get("case_identity"), str):
                    train_cases.add(task["case_identity"])
                if isinstance(task.get("lineage_id"), str):
                    train_lineages.add(task["lineage_id"])
    for ep in dev_bundle.get("episodes", []):
        task = ep.get("task", {})
        if not isinstance(task, dict):
            continue
        ci = task.get("case_identity")
        li = task.get("lineage_id")
        if ci in train_cases:
            raise PilotError("split_contamination", f"case_identity `{ci}` appears in both training and development splits")
        if li in train_lineages:
            raise PilotError("split_contamination", f"lineage_id `{li}` appears in both training and development splits")


def _remove_stale_file(path: Path) -> None:
    reject_parent_dir_components(path, "response_path")
    if path.is_symlink() or path.exists():
        if not path.is_symlink() and path.is_dir():
            raise PilotError("integrity_violation", f"response path `{path}` is a directory")
        try:
            path.unlink()
        except OSError as err:
            raise PilotError("integrity_violation", f"failed to remove stale file `{path}`: {err}") from err


def _read_json_response_file(path: Path, label: str) -> dict[str, Any]:
    reject_parent_dir_components(path, label)
    if path.is_symlink():
        raise PilotError("symlink_not_allowed", f"symlink refused at `{path}`")
    if not path.is_file():
        raise PilotError("integrity_violation", f"missing {label} output file `{path}`")
    try:
        parsed = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as err:
        raise PilotError("integrity_violation", f"invalid {label} JSON `{path}`: {err}") from err
    if not isinstance(parsed, dict):
        raise PilotError("integrity_violation", f"{label} JSON must be an object")
    return parsed


def check_pre_dispatch_caps(
    caps: dict[str, Any],
    completed_steps: int,
    consumed_gpu_seconds: int,
    consumed_spend_usd: float,
) -> tuple[str, str] | None:
    if not _is_finite_num(consumed_spend_usd) or float(consumed_spend_usd) < 0.0:
        raise PilotError(
            "invalid_resource_caps",
            f"consumed_spend_usd must be finite and >= 0, got {consumed_spend_usd}",
        )
    max_steps = int(caps["max_steps"])
    if completed_steps >= max_steps:
        return ("max_steps", f"completed steps ({completed_steps}) reached max_steps ({max_steps})")
    est_gpu = int(caps["estimated_gpu_seconds_per_step"])
    max_gpu = int(caps["max_gpu_seconds"])
    if consumed_gpu_seconds + est_gpu > max_gpu:
        return (
            "max_gpu_seconds",
            f"projected GPU seconds ({consumed_gpu_seconds + est_gpu}s) would exceed max_gpu_seconds ({max_gpu}s)",
        )
    step_spend = (est_gpu / 3600.0) * float(caps["estimated_usd_per_gpu_hour"])
    max_spend = float(caps["max_spend_usd"])
    if float(consumed_spend_usd) + step_spend > max_spend:
        return (
            "max_spend_usd",
            f"projected spend (${float(consumed_spend_usd) + step_spend:.4f}) would exceed max_spend_usd (${max_spend:.4f})",
        )
    return None


def validate_native_step_response(
    resp: dict[str, Any],
    cfg: dict[str, Any],
    *,
    expected_step: int,
    expected_opt_step: int,
    expected_post_step_pv: str,
    peft_dir: Path,
    resume_dir: Path,
    rng_draw_counter: int,
    consumed_gpu_seconds_so_far: int,
    consumed_spend_usd_so_far: float,
    expected_frozen_before: str | None,
) -> dict[str, Any]:
    assert_redaction_clean(resp, "native_step_response")
    policy_loss = resp.get("policy_loss")
    kl_penalty = resp.get("kl_penalty")
    total_loss = resp.get("total_loss")
    grad_norm = resp.get("grad_norm")
    trainable_tokens = resp.get("trainable_tokens")
    step_gpu_seconds = resp.get("step_gpu_seconds")
    step_spend_usd = resp.get("step_spend_usd")
    rng_after = resp.get("rng_draw_counter_after")

    if (
        not _is_finite_num(policy_loss)
        or not _is_finite_num(kl_penalty)
        or float(kl_penalty) < 0.0
        or not _is_finite_num(total_loss)
        or not _is_finite_num(grad_norm)
        or float(grad_norm) < 0.0
        or not _is_int(trainable_tokens)
        or trainable_tokens <= 0
        or not _is_int(step_gpu_seconds)
        or step_gpu_seconds < 0
        or not _is_finite_num(step_spend_usd)
        or float(step_spend_usd) < 0.0
        or not _is_int(rng_after)
        or rng_after < rng_draw_counter
    ):
        raise PilotError(
            "integrity_violation",
            f"step {expected_step} returned invalid native backend telemetry metrics",
        )

    frozen_before_rep = resp.get("frozen_base_digest_before")
    frozen_after_rep = resp.get("frozen_base_digest_after")
    if not is_digest_ref(frozen_before_rep) or not is_digest_ref(frozen_after_rep):
        raise PilotError(
            "integrity_violation",
            f"step {expected_step} frozen_base_digest_before/after must be valid sha256 digest refs",
        )
    pinned_frozen = expected_frozen_before if expected_frozen_before is not None else frozen_before_rep
    if frozen_before_rep != pinned_frozen or frozen_after_rep != pinned_frozen:
        raise PilotError(
            "frozen_base_mutated",
            f"frozen base weights mutated: before={pinned_frozen}, after={frozen_after_rep}",
        )

    mutated_keys = resp.get("mutated_tensor_keys")
    if not isinstance(mutated_keys, list) or not mutated_keys or any(not isinstance(k, str) for k in mutated_keys):
        raise PilotError(
            "integrity_violation",
            f"usable GRPO step {expected_step} must report non-empty mutated_tensor_keys",
        )
    allowed_targets = [t.strip() for t in cfg["lora"]["target_modules"]]
    for key in mutated_keys:
        verify_single_adapter_tensor_key(key, allowed_targets)

    verified_peft = verify_peft_dir(peft_dir, cfg)
    reported_peft = resp.get("peft_receipt")
    if not isinstance(reported_peft, dict):
        raise PilotError("peft_verification_failed", f"step {expected_step} response missing peft_receipt")
    for field in ("adapter_digest", "config_sha256", "weights_sha256", "tensor_count"):
        if reported_peft.get(field) != verified_peft[field]:
            raise PilotError(
                "peft_verification_failed",
                f"step {expected_step} reported peft_receipt.{field} does not match verified on-disk PEFT",
            )

    reported_resume = resp.get("resume_receipt")
    if not isinstance(reported_resume, dict) or not is_digest_ref(reported_resume.get("checkpoint_digest")):
        raise PilotError(
            "corrupt_resume_state",
            f"step {expected_step} response missing valid resume_receipt.checkpoint_digest",
        )
    verified_resume = verify_resume_dir(
        resume_dir,
        peft_dir,
        cfg,
        expected_checkpoint_digest=reported_resume["checkpoint_digest"],
        expected_policy_version=expected_post_step_pv,
    )
    if verified_resume["step"] != expected_step:
        raise PilotError(
            "resume_identity_conflict",
            f"committed resume step ({verified_resume['step']}) != expected step ({expected_step})",
        )
    if verified_resume["optimizer_step"] != expected_opt_step:
        raise PilotError(
            "resume_identity_conflict",
            f"committed resume optimizer_step ({verified_resume['optimizer_step']}) != expected ({expected_opt_step})",
        )
    expected_cum_gpu = consumed_gpu_seconds_so_far + int(step_gpu_seconds)
    if verified_resume["consumed_gpu_seconds"] != expected_cum_gpu:
        raise PilotError(
            "resume_identity_conflict",
            f"committed resume consumed_gpu_seconds ({verified_resume['consumed_gpu_seconds']}) != expected ({expected_cum_gpu})",
        )
    expected_cum_spend = float(consumed_spend_usd_so_far) + float(step_spend_usd)
    spend_tol = 1e-6 * (1.0 + abs(expected_cum_spend))
    if abs(verified_resume["consumed_spend_usd"] - expected_cum_spend) > spend_tol:
        raise PilotError(
            "resume_identity_conflict",
            f"committed resume consumed_spend_usd ({verified_resume['consumed_spend_usd']:.6f}) != expected ({expected_cum_spend:.6f})",
        )

    return {
        "policy_loss": float(policy_loss),
        "kl_penalty": float(kl_penalty),
        "total_loss": float(total_loss),
        "grad_norm": float(grad_norm),
        "trainable_tokens": int(trainable_tokens),
        "mutated_tensor_keys": list(mutated_keys),
        "frozen_base_digest_before": frozen_before_rep,
        "frozen_base_digest_after": frozen_after_rep,
        "step_gpu_seconds": int(step_gpu_seconds),
        "step_spend_usd": float(step_spend_usd),
        "rng_draw_counter_after": int(rng_after),
        "peft_receipt": verified_peft,
        "resume_receipt": _committed_resume_receipt_from_verified(verified_resume),
    }


def validate_dev_candidate_evaluation(
    eval_obj: dict[str, Any],
    cfg: dict[str, Any],
    *,
    expected_step: int,
    expected_adapter_digest: str,
    dev_bundle: dict[str, Any],
) -> dict[str, Any]:
    if not isinstance(eval_obj, dict):
        raise PilotError("integrity_violation", "dev_evaluation must be a JSON object")
    assert_redaction_clean(eval_obj, "dev_evaluation")
    split = eval_obj.get("split")
    if split == "sealed_final":
        raise PilotError("sealed_final_split_forbidden", "dev_evaluation.split must never be `sealed_final`")
    if split != "development":
        raise PilotError(
            "invalid_split_assignment",
            f"dev_evaluation.split must be `development`, got `{split}`",
        )
    step = eval_obj.get("step")
    if not _is_int(step) or step != expected_step:
        raise PilotError(
            "integrity_violation",
            f"dev_evaluation.step ({step}) != expected step ({expected_step})",
        )
    adapter_digest = eval_obj.get("adapter_digest")
    if adapter_digest != expected_adapter_digest:
        raise PilotError(
            "integrity_violation",
            f"dev_evaluation.adapter_digest `{adapter_digest}` != verified PEFT `{expected_adapter_digest}`",
        )
    dev_manifest = eval_obj.get("dev_dataset_manifest_digest")
    if dev_manifest != cfg["dev_dataset_manifest_digest"]:
        raise PilotError(
            "integrity_violation",
            f"dev_evaluation.dev_dataset_manifest_digest `{dev_manifest}` != config `{cfg['dev_dataset_manifest_digest']}`",
        )
    dev_fixture = eval_obj.get("dev_bundle_fixture_digest")
    if dev_fixture != dev_bundle["fixture_digest"]:
        raise PilotError(
            "integrity_violation",
            f"dev_evaluation.dev_bundle_fixture_digest `{dev_fixture}` != dev_bundle `{dev_bundle['fixture_digest']}`",
        )
    evaluated_episodes = eval_obj.get("evaluated_episodes")
    if not _is_int(evaluated_episodes) or evaluated_episodes <= 0:
        raise PilotError("integrity_violation", "dev_evaluation.evaluated_episodes must be an integer > 0")
    mean_dev_score = eval_obj.get("mean_dev_score")
    if not _is_finite_num(mean_dev_score):
        raise PilotError("integrity_violation", f"dev_evaluation.mean_dev_score ({mean_dev_score}) must be finite")
    pass_rate = eval_obj.get("pass_rate")
    if not _is_finite_num(pass_rate) or not (0.0 <= float(pass_rate) <= 1.0):
        raise PilotError(
            "integrity_violation",
            f"dev_evaluation.pass_rate ({pass_rate}) must be finite and in [0.0, 1.0]",
        )
    eval_digest = eval_obj.get("evaluation_digest")
    if not is_digest_ref(eval_digest):
        raise PilotError(
            "integrity_violation",
            f"dev_evaluation.evaluation_digest `{eval_digest}` is not a valid sha256 digest ref",
        )
    expected_payload = {
        "step": int(step),
        "split": "development",
        "dev_dataset_manifest_digest": dev_manifest,
        "dev_bundle_fixture_digest": dev_fixture,
        "adapter_digest": adapter_digest,
        "mean_dev_score": float(mean_dev_score),
        "pass_rate": float(pass_rate),
        "evaluated_episodes": int(evaluated_episodes),
    }
    expected_digest = "sha256:" + sha256_hex(jcs_canonicalize(expected_payload).encode("utf-8"))
    if eval_digest != expected_digest:
        raise PilotError(
            "integrity_violation",
            f"dev_evaluation.evaluation_digest `{eval_digest}` != computed `{expected_digest}`",
        )
    return {
        **expected_payload,
        "evaluation_digest": eval_digest,
    }


def select_best_dev_candidate(evals: list[dict[str, Any]]) -> dict[str, Any] | None:
    if not evals:
        return None
    return max(
        evals,
        key=lambda e: (float(e["mean_dev_score"]), float(e["pass_rate"]), -int(e["step"])),
    )


def copy_verified_peft_dir(src_dir: Path, dst_dir: Path) -> None:
    reject_parent_dir_components(src_dir, "src_peft_dir")
    reject_parent_dir_components(dst_dir, "dst_peft_dir")
    if src_dir.is_symlink():
        raise PilotError("symlink_not_allowed", f"symlink refused at `{src_dir}`")
    if not src_dir.is_dir():
        raise PilotError("peft_verification_failed", f"source PEFT path `{src_dir}` is not a directory")
    cfg_file = src_dir / "adapter_config.json"
    weights_file = src_dir / "adapter_model.safetensors"
    for fpath in (cfg_file, weights_file):
        if fpath.is_symlink():
            raise PilotError("symlink_not_allowed", f"symlink refused at `{fpath}`")
        if not fpath.is_file():
            raise PilotError("peft_verification_failed", f"source PEFT entry `{fpath}` is not a regular file")
    atomic_write_peft_dir(dst_dir, cfg_file.read_bytes(), weights_file.read_bytes())


def _collect_provenance_sections(
    cfg: dict[str, Any],
    train_bundles: list[dict[str, Any]],
    dev_bundle: dict[str, Any],
    batch: dict[str, Any],
) -> tuple[dict[str, Any], dict[str, Any], dict[str, Any]]:
    task_ids: set[str] = set()
    case_identities: set[str] = set()
    lineage_ids: set[str] = set()
    suite_ids: set[str] = set()
    suite_revisions: set[str] = set()
    grader_digests: set[str] = set()
    fixture_digests: set[str] = set()
    harness_revisions: set[str] = set()
    tool_schema_digests: set[str] = set()

    tasks = [g["task"] for g in batch["groups"]] + [ep["task"] for ep in dev_bundle.get("episodes", []) if isinstance(ep.get("task"), dict)]
    for t in tasks:
        if "task_id" in t:
            task_ids.add(t["task_id"])
        if "case_identity" in t:
            case_identities.add(t["case_identity"])
        if "lineage_id" in t:
            lineage_ids.add(t["lineage_id"])
        if "suite_id" in t:
            suite_ids.add(t["suite_id"])
        if "suite_revision" in t:
            suite_revisions.add(t["suite_revision"])
        if "grader_digest" in t:
            grader_digests.add(t["grader_digest"])
        if "fixture_digest" in t:
            fixture_digests.add(t["fixture_digest"])
        if "harness_revision" in t:
            harness_revisions.add(t["harness_revision"])
        if "tool_schema_digest" in t:
            tool_schema_digests.add(t["tool_schema_digest"])

    perm_digests: set[str] = set()
    destinations: set[str] = set()
    external_approved = True
    for b in [*train_bundles, dev_bundle]:
        p = b["permissions"]
        perm_digests.add(p["permission_digest"])
        destinations.add(p["destination"])
        external_approved = external_approved and bool(p["external_use_approved"])

    task_prov = {
        "task_ids": sorted(task_ids),
        "case_identities": sorted(case_identities),
        "lineage_ids": sorted(lineage_ids),
        "suite_ids": sorted(suite_ids),
        "suite_revisions": sorted(suite_revisions),
        "grader_digests": sorted(grader_digests),
        "fixture_digests": sorted(fixture_digests),
        "harness_revisions": sorted(harness_revisions),
        "tool_schema_digests": sorted(tool_schema_digests),
    }
    data_prov = {
        "train_dataset_manifest_digest": cfg["train_dataset_manifest_digest"],
        "dev_dataset_manifest_digest": cfg["dev_dataset_manifest_digest"],
        "train_rollout_fixture_digests": sorted({str(b.get("fixture_digest", "")) for b in train_bundles}),
        "dev_rollout_fixture_digests": [str(dev_bundle.get("fixture_digest", ""))],
        "splits_used": ["training", "development"],
        "sealed_final_excluded": True,
    }
    rights_prov = {
        "permission_digests": sorted(perm_digests),
        "training_authorized": True,
        "derived_data_authorized": True,
        "destinations": sorted(destinations),
        "external_use_approved": external_approved,
        "denied_or_quarantined": False,
        "redaction_verified": False,
    }
    return task_prov, data_prov, rights_prov


def _finalize_provenance(provenance: dict[str, Any]) -> dict[str, Any]:
    """Verify full provenance payload is secret-free before attesting `redaction_verified=True`."""
    assert_redaction_clean(provenance, "provenance_manifest")
    provenance["rights"]["redaction_verified"] = True
    provenance["provenance_digest"] = "sha256:" + sha256_hex(canonical_json(provenance).encode("utf-8"))
    assert_redaction_clean(provenance, "provenance_manifest")
    return provenance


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
    assert_redaction_clean(native_job, "native_job_spec")
    job_digest = compute_job_identity_digest(cfg)
    if args.emit_native_job:
        atomic_write_text(Path(args.emit_native_job), canonical_json(native_job) + "\n")
    out_payload = {
        "valid": True,
        "pilot_id": cfg["pilot_id"],
        "job_identity_digest": job_digest,
        "base": _canonical_base(cfg["base"]),
        "native_job": native_job,
    }
    assert_redaction_clean(out_payload, "validate_config_output")
    print(canonical_json(out_payload))
    return 0


def cmd_probe(args: argparse.Namespace) -> int:
    cfg = json.loads(Path(args.config).read_text(encoding="utf-8"))
    bundles = [json.loads(Path(p).read_text(encoding="utf-8")) for p in args.bundle]
    probe, _ = probe_and_build_batch(cfg, bundles)
    if args.out:
        atomic_write_text(Path(args.out), canonical_json(probe) + "\n")
    print(canonical_json(probe))
    return 0


def cmd_dry_run_batch(args: argparse.Namespace) -> int:
    cfg = json.loads(Path(args.config).read_text(encoding="utf-8"))
    bundles = [json.loads(Path(p).read_text(encoding="utf-8")) for p in args.bundle]
    probe, batch = probe_and_build_batch(cfg, bundles)
    output = {"probe": probe, "batch": batch}
    if args.out:
        atomic_write_text(Path(args.out), canonical_json(output) + "\n")
    print(canonical_json(output))
    return 0


def cmd_run(args: argparse.Namespace) -> int:
    cfg = json.loads(Path(args.config).read_text(encoding="utf-8"))
    validate_config(cfg)
    if cfg["base"]["family"] == "glimmer" and args.backend == "native-cmd":
        raise PilotError("invalid_field", "Glimmer native runs require fresh authorized glimmer_bridge draw groups")
    train_bundles = [json.loads(Path(p).read_text(encoding="utf-8")) for p in args.train_bundle]
    for b in train_bundles:
        if not isinstance(b, dict):
            raise PilotError("invalid_field", "rollout bundle must be a JSON object")
        assert_redaction_clean(b, "train_bundle")
    dev_bundle = json.loads(Path(args.dev_bundle).read_text(encoding="utf-8"))
    validate_dev_bundle(cfg, dev_bundle)
    check_train_dev_disjoint(train_bundles, dev_bundle)

    resumed_info: dict[str, Any] | None = None
    if args.resume_dir or args.resume_peft_dir:
        if not args.resume_dir or not args.resume_peft_dir:
            raise PilotError("incomplete_resume_state", "--resume-dir and --resume-peft-dir must both be supplied")
        resumed_info = verify_resume_dir(Path(args.resume_dir), Path(args.resume_peft_dir), cfg)

    expected_pv = resumed_info["policy_version"] if resumed_info is not None else cfg["initial_policy_version"]
    starting_step = resumed_info["step"] if resumed_info is not None else 0
    starting_opt_step = resumed_info["optimizer_step"] if resumed_info is not None else 0
    starting_consumed_gpu_seconds = resumed_info["consumed_gpu_seconds"] if resumed_info is not None else 0
    starting_consumed_spend_usd = resumed_info["consumed_spend_usd"] if resumed_info is not None else 0.0
    rng_draw_counter = resumed_info["rng_draw_counter"] if resumed_info is not None else 0
    accepted_groups_so_far = resumed_info["accepted_groups"] if resumed_info is not None else 0
    resumed_cd = resumed_info["checkpoint_digest"] if resumed_info is not None else None

    pre_cap = check_pre_dispatch_caps(
        cfg["caps"],
        starting_step,
        starting_consumed_gpu_seconds,
        starting_consumed_spend_usd,
    )
    if pre_cap is not None:
        raise PilotError("pre_dispatch_cap_exceeded", pre_cap[1])

    probe, batch = probe_and_build_batch(
        cfg, train_bundles, expected_pv=expected_pv,
        expected_adapter_digest=resumed_info["adapter_digest"] if resumed_info else None,
    )
    out_dir = Path(args.output_dir)
    reject_parent_dir_components(out_dir, "output_dir")
    out_dir.mkdir(parents=True, exist_ok=True)
    atomic_write_text(out_dir / "baseline_probe.json", canonical_json(probe) + "\n")

    frozen_digest = "sha256:" + sha256_hex(f"frozen:{cfg['base']['repo_id']}@{cfg['base']['revision']}".encode("utf-8"))
    task_prov, data_prov, rights_prov = _collect_provenance_sections(cfg, train_bundles, dev_bundle, batch)

    if probe["counts"]["usable"] == 0:
        provenance: dict[str, Any] = {
            "schema_version": PROVENANCE_SCHEMA,
            "pilot_id": cfg["pilot_id"],
            "status": {"kind": "stopped_no_eligible_groups"},
            "model": {
                "base": _canonical_base(cfg["base"]),
                "frozen_base_digest_before": frozen_digest,
                "frozen_base_digest_after": frozen_digest,
                "frozen_base_unchanged": True,
                "adapter_mutated": False,
                "adapter_target_modules": [s.strip() for s in cfg["lora"]["target_modules"]],
                "frozen_module_families": cfg["frozen_module_families"],
                "selected_peft_receipt": None,
            },
            "tokenizer": cfg["template"],
            "task": task_prov,
            "data": data_prov,
            "training": {
                "job_identity_digest": probe["job_identity_digest"],
                "toolchain": cfg["toolchain"],
                "optimizer": cfg["optimizer"],
                "sampler": cfg["sampler"],
                "grouping": cfg["grouping"],
                "grpo": cfg["grpo"],
                "seed": cfg["seed"],
                "caps": cfg["caps"],
                "consumed_gpu_seconds": starting_consumed_gpu_seconds,
                "consumed_spend_usd": starting_consumed_spend_usd,
                "steps_completed": starting_step,
                "step_ledger": [],
                "dev_evaluations": [],
                "selected_candidate_step": None,
                "resumed_from_checkpoint_digest": resumed_cd,
                "final_resume_receipt": None,
            },
            "rights": rights_prov,
            "rejection_breakdown": probe["rejection_breakdown"],
            "missing_acceptance_evidence": probe["missing_acceptance_evidence"],
        }
        provenance = _finalize_provenance(provenance)
        atomic_write_text(out_dir / "provenance_manifest.json", canonical_json(provenance) + "\n")
        print(canonical_json(provenance))
        return 0

    final_resume_receipt: dict[str, Any] | None = None
    step_ledger: list[dict[str, Any]] = []
    dev_evaluations: list[dict[str, Any]] = []
    consumed_gpu_seconds = starting_consumed_gpu_seconds
    consumed_spend_usd = starting_consumed_spend_usd
    frozen_before = frozen_digest
    frozen_after = frozen_digest
    selected_peft_receipt: dict[str, Any] | None = None
    selected_candidate_step: int | None = None
    status_obj: dict[str, Any] = {"kind": "completed_with_checkpoint"}

    if args.backend == "native-cmd":
        if not args.backend_cmd:
            raise PilotError("missing_required_field", "--backend-cmd is required for --backend native-cmd")
        job_path = out_dir / "native_job_spec.json"
        dev_bundle_path = out_dir / "dev_bundle.json"
        atomic_write_text(job_path, canonical_json(to_native_job_spec(cfg)) + "\n")
        atomic_write_text(dev_bundle_path, canonical_json(dev_bundle) + "\n")

        current_step = starting_step
        current_opt_step = starting_opt_step
        current_resume: tuple[Path, Path] | None = (
            (Path(args.resume_peft_dir), Path(args.resume_dir))
            if (args.resume_dir and args.resume_peft_dir)
            else None
        )
        rejected_groups_so_far = int(probe["counts"]["invalid"]) + int(probe["counts"]["unavailable"])
        flat_reward_groups_so_far = int(probe["counts"]["flat"])
        measured_frozen_before: str | None = None
        cap_stop: tuple[str, str] | None = None

        for group in batch["groups"]:
            step_pre_cap = check_pre_dispatch_caps(
                cfg["caps"], current_step, consumed_gpu_seconds, consumed_spend_usd
            )
            if step_pre_cap is not None:
                cap_stop = step_pre_cap
                break

            next_step = current_step + 1
            next_opt_step = current_opt_step + 1
            post_step_policy_version = f"{cfg['initial_policy_version'].strip()}-step-{next_opt_step}"
            peft_dir = out_dir / "candidates" / f"step-{next_step:04d}" / "peft"
            resume_dir = out_dir / "resume" / f"step-{next_step:04d}"
            ensure_disjoint_artifact_dirs(peft_dir, resume_dir)

            resume_parent = resume_dir.parent
            resume_parent.mkdir(parents=True, exist_ok=True)
            group_path = resume_parent / f"step-{next_step}-group.json"
            step_resp_path = resume_parent / f"step-{next_step}-response.json"
            _remove_stale_file(step_resp_path)
            atomic_write_text(group_path, canonical_json(group) + "\n")

            remaining_gpu_seconds = max(0, int(cfg["caps"]["max_gpu_seconds"]) - consumed_gpu_seconds)
            remaining_spend_usd = max(0.0, float(cfg["caps"]["max_spend_usd"]) - consumed_spend_usd)

            step_cmd = [
                args.backend_cmd,
                "--job-spec",
                str(job_path),
                "--group-input",
                str(group_path),
                "--peft-output-dir",
                str(peft_dir),
                "--resume-output-dir",
                str(resume_dir),
                "--response-out",
                str(step_resp_path),
                "--step",
                str(next_step),
                "--optimizer-step",
                str(next_opt_step),
                "--behavior-policy-version",
                str(group["policy"]["policy_version"]),
                "--post-step-policy-version",
                post_step_policy_version,
                "--rng-draw-counter",
                str(rng_draw_counter),
                "--accepted-groups-so-far",
                str(accepted_groups_so_far),
                "--rejected-groups-so-far",
                str(rejected_groups_so_far),
                "--flat-reward-groups-so-far",
                str(flat_reward_groups_so_far),
                "--consumed-gpu-seconds-so-far",
                str(consumed_gpu_seconds),
                "--consumed-spend-usd-so-far",
                f"{consumed_spend_usd:.6f}",
                "--max-gpu-seconds",
                str(remaining_gpu_seconds),
                "--max-spend-usd",
                f"{remaining_spend_usd:.6f}",
            ]
            if current_resume is not None:
                step_cmd.extend(
                    [
                        "--resume-peft-dir",
                        str(current_resume[0]),
                        "--resume-state-dir",
                        str(current_resume[1]),
                    ]
                )
            step_proc = subprocess.run(step_cmd, capture_output=True, text=True, check=False)
            if step_proc.returncode != 0:
                raise PilotError(
                    "integrity_violation",
                    f"native backend step {next_step} exited with {step_proc.returncode}: {step_proc.stderr.strip()}",
                )
            raw_step_resp = _read_json_response_file(step_resp_path, "native step response")
            step_out = validate_native_step_response(
                raw_step_resp,
                cfg,
                expected_step=next_step,
                expected_opt_step=next_opt_step,
                expected_post_step_pv=post_step_policy_version,
                peft_dir=peft_dir,
                resume_dir=resume_dir,
                rng_draw_counter=rng_draw_counter,
                consumed_gpu_seconds_so_far=consumed_gpu_seconds,
                consumed_spend_usd_so_far=consumed_spend_usd,
                expected_frozen_before=measured_frozen_before,
            )
            if measured_frozen_before is None:
                measured_frozen_before = step_out["frozen_base_digest_before"]
            frozen_before = measured_frozen_before
            frozen_after = step_out["frozen_base_digest_after"]

            # Evaluate the newly produced checkpoint strictly on the development split via `dev-eval`.
            dev_eval_out_path = peft_dir.parent / f"step-{next_step}-dev-eval-response.json"
            _remove_stale_file(dev_eval_out_path)
            dev_cmd = [
                args.backend_cmd,
                "dev-eval",
                "--job-spec",
                str(job_path),
                "--peft-dir",
                str(peft_dir),
                "--dev-bundle",
                str(dev_bundle_path),
                "--step",
                str(next_step),
                "--output-json",
                str(dev_eval_out_path),
            ]
            dev_proc = subprocess.run(dev_cmd, capture_output=True, text=True, check=False)
            if dev_proc.returncode != 0:
                raise PilotError(
                    "integrity_violation",
                    f"native backend dev-eval step {next_step} exited with {dev_proc.returncode}: {dev_proc.stderr.strip()}",
                )
            raw_dev_eval = _read_json_response_file(dev_eval_out_path, "native dev-eval response")
            dev_eval = validate_dev_candidate_evaluation(
                raw_dev_eval,
                cfg,
                expected_step=next_step,
                expected_adapter_digest=step_out["peft_receipt"]["adapter_digest"],
                dev_bundle=dev_bundle,
            )

            consumed_gpu_seconds += step_out["step_gpu_seconds"]
            consumed_spend_usd += step_out["step_spend_usd"]
            current_step = next_step
            current_opt_step = next_opt_step
            accepted_groups_so_far += 1
            rng_draw_counter = step_out["rng_draw_counter_after"]
            final_resume_receipt = step_out["resume_receipt"]
            current_resume = (peft_dir, resume_dir)

            step_ledger.append(
                {
                    "step": next_step,
                    "optimizer_step": next_opt_step,
                    "group_id": group["group_id"],
                    "episode_ids": [e["episode_id"] for e in group["episodes"]],
                    "behavior_policy_version": group["policy"]["policy_version"],
                    "post_step_policy_version": post_step_policy_version,
                    "mean_reward": group["mean_reward"],
                    "std_reward": group["std_reward"],
                    "policy_loss": step_out["policy_loss"],
                    "kl_penalty": step_out["kl_penalty"],
                    "total_loss": step_out["total_loss"],
                    "grad_norm": step_out["grad_norm"],
                    "trainable_tokens": step_out["trainable_tokens"],
                    "mutated_tensor_keys": step_out["mutated_tensor_keys"],
                    "frozen_base_digest_before": step_out["frozen_base_digest_before"],
                    "frozen_base_digest_after": step_out["frozen_base_digest_after"],
                    "step_gpu_seconds": step_out["step_gpu_seconds"],
                    "step_spend_usd": step_out["step_spend_usd"],
                    "peft_receipt": step_out["peft_receipt"],
                    "resume_receipt": step_out["resume_receipt"],
                }
            )
            dev_evaluations.append(dev_eval)

            if consumed_gpu_seconds > int(cfg["caps"]["max_gpu_seconds"]):
                cap_stop = (
                    "max_gpu_seconds",
                    f"consumed_gpu_seconds ({consumed_gpu_seconds}s) exceeded max_gpu_seconds ({cfg['caps']['max_gpu_seconds']}s)",
                )
                break
            if consumed_spend_usd > float(cfg["caps"]["max_spend_usd"]):
                cap_stop = (
                    "max_spend_usd",
                    f"consumed_spend_usd (${consumed_spend_usd:.4f}) exceeded max_spend_usd (${float(cfg['caps']['max_spend_usd']):.4f})",
                )
                break

        steps_completed = current_step
        best_eval = select_best_dev_candidate(dev_evaluations)
        if best_eval is not None:
            best_rec = next((s for s in step_ledger if s["step"] == best_eval["step"]), None)
            if best_rec is None:
                raise PilotError(
                    "integrity_violation",
                    f"selected dev candidate step {best_eval['step']} not found in step_ledger",
                )
            src_peft_dir = Path(best_rec["peft_receipt"]["peft_dir"])
            dst_peft_dir = out_dir / "selected_peft"
            copy_verified_peft_dir(src_peft_dir, dst_peft_dir)
            selected_peft_receipt = verify_peft_dir(dst_peft_dir, cfg)
            if selected_peft_receipt["adapter_digest"] != best_eval["adapter_digest"]:
                raise PilotError(
                    "peft_verification_failed",
                    "copied selected_peft adapter_digest does not match selected dev evaluation",
                )
            selected_candidate_step = best_eval["step"]
        if cap_stop is not None:
            status_obj = {"kind": "stopped_cap_exhausted", "cap": cap_stop[0], "reason": cap_stop[1]}
    else:
        # Deterministic zero-compute dry-run contract execution: atomically writes clean PEFT 0.22 checkpoint.
        peft_dir = out_dir / "selected_peft"
        acfg = {
            "peft_type": "LORA",
            "task_type": "CAUSAL_LM",
            "base_model_name_or_path": cfg["base"]["repo_id"].strip(),
            "revision": cfg["base"]["revision"].strip(),
            "r": cfg["lora"]["rank"],
            "lora_alpha": float(cfg["lora"]["alpha"]),
            "use_rslora": bool(cfg["lora"]["use_rslora"]),
            "bias": "none",
            "target_modules": [s.strip() for s in cfg["lora"]["target_modules"]],
            "target_parameters": [],
        }
        tensors: dict[str, list[float]] = {}
        mutated_keys: list[str] = []
        for idx, mod in enumerate(cfg["lora"]["target_modules"]):
            prefix = _canonical_target_tensor_stem(mod)
            ka = f"{prefix}.lora_A.weight"
            kb = f"{prefix}.lora_B.weight"
            tensors[ka] = [0.01 * (idx + 1)] * 8
            tensors[kb] = [0.002 * (idx + 1)] * 8
            mutated_keys.extend([ka, kb])
        atomic_write_peft_dir(peft_dir, canonical_json(acfg).encode("utf-8"), encode_f32_safetensors(tensors))
        selected_peft_receipt = verify_peft_dir(peft_dir, cfg)
        steps_completed = starting_step + 1
        selected_candidate_step = steps_completed
        first_group = batch["groups"][0]
        step_ledger.append(
            {
                "step": steps_completed,
                "optimizer_step": starting_opt_step + 1,
                "group_id": first_group["group_id"],
                "episode_ids": [e["episode_id"] for e in first_group["episodes"]],
                "behavior_policy_version": first_group["policy"]["policy_version"],
                "post_step_policy_version": f"{cfg['initial_policy_version'].strip()}-step-{starting_opt_step + 1}",
                "mean_reward": first_group["mean_reward"],
                "std_reward": first_group["std_reward"],
                "step_gpu_seconds": 0,
                "step_spend_usd": 0.0,
                "mutated_tensor_keys": sorted(mutated_keys),
                "peft_receipt": selected_peft_receipt,
            }
        )
        dev_eps = dev_bundle["episodes"]
        dev_scores = [float(ep["reward"]["score"]) for ep in dev_eps]
        mean_dev_score = sum(dev_scores) / len(dev_scores)
        pass_rate = sum(1 for ep in dev_eps if ep["reward"].get("passed") is True) / len(dev_eps)
        eval_payload = {
            "step": steps_completed,
            "split": "development",
            "dev_dataset_manifest_digest": cfg["dev_dataset_manifest_digest"],
            "dev_bundle_fixture_digest": dev_bundle["fixture_digest"],
            "adapter_digest": selected_peft_receipt["adapter_digest"],
            "mean_dev_score": mean_dev_score,
            "pass_rate": pass_rate,
            "evaluated_episodes": len(dev_eps),
        }
        dev_evaluations = [
            {
                **eval_payload,
                "evaluation_digest": "sha256:" + sha256_hex(canonical_json(eval_payload).encode("utf-8")),
            }
        ]

    provenance = {
        "schema_version": PROVENANCE_SCHEMA,
        "pilot_id": cfg["pilot_id"],
        "status": status_obj,
        "model": {
            "base": _canonical_base(cfg["base"]),
            "frozen_base_digest_before": frozen_before,
            "frozen_base_digest_after": frozen_after,
            "frozen_base_unchanged": True,
            "adapter_mutated": len(step_ledger) > 0,
            "adapter_target_modules": [s.strip() for s in cfg["lora"]["target_modules"]],
            "frozen_module_families": cfg["frozen_module_families"],
            "selected_peft_receipt": selected_peft_receipt,
        },
        "tokenizer": cfg["template"],
        "task": task_prov,
        "data": data_prov,
        "training": {
            "job_identity_digest": probe["job_identity_digest"],
            "toolchain": cfg["toolchain"],
            "optimizer": cfg["optimizer"],
            "sampler": cfg["sampler"],
            "grouping": cfg["grouping"],
            "grpo": cfg["grpo"],
            "seed": cfg["seed"],
            "caps": cfg["caps"],
            "consumed_gpu_seconds": consumed_gpu_seconds,
            "consumed_spend_usd": consumed_spend_usd,
            "steps_completed": steps_completed,
            "step_ledger": step_ledger,
            "dev_evaluations": dev_evaluations,
            "selected_candidate_step": selected_candidate_step,
            "resumed_from_checkpoint_digest": resumed_cd,
            "final_resume_receipt": final_resume_receipt,
        },
        "rights": rights_prov,
    }
    provenance = _finalize_provenance(provenance)
    atomic_write_text(out_dir / "provenance_manifest.json", canonical_json(provenance) + "\n")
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
