//! Qualified opt-in local Qwen adapter routing behind `InferenceRouter` (DW-478 / DW-F23 E6).
//!
//! Guarantees:
//! - **Opt-in named routes only**: qualified adapters are registered as explicit named routes
//!   (`RouteIntent::Model { model_id }`), never auto-selected, never added to default tiers, and
//!   never silently replacing a user's base route selection or existing session pin.
//! - **Exact four-gate qualification**:
//!   1. Published serving qualification matrix (`SW-7394` for Qwen 4 `q4`/`q8`/`bf16`; `SW-7293`
//!      for Qwen 3.8 **`bf16` ONLY** — `q4`/`q8` Qwen 3.8 routes are always refused).
//!   2. Accepted DW-477 (D5) paired sealed-comparison report with `QualificationDecision::Qualified`
//!      matching the exact `base_model`, `adapter_digest`, and `offered_build` (plus passing
//!      in-band build parity evidence whenever `evaluated_build != offered_build` or externally
//!      merged).
//!   3. Accepted DW-472 exact installed-build qualification receipt binding the local
//!      `(installed_build_digest, platform, runtime_tag, backend)`.
//!   4. Complete DevWorks capability witnesses for that exact installed configuration:
//!      **tools**, **reasoning**, **structured output**, **images**, and **clean cancellation**.
//! - **Fail-closed unavailability & tamper detection**: any missing, mismatched, unqualified,
//!   revoked, non-`LocalFree`, or tampered artifact/configuration keeps the route unavailable with
//!   a concrete structured reason and stable router block code.

use crate::authority::redact::Redactor;
use crate::context::{InvocationContext, PrincipalKind};
use crate::fingerprint::{canonical_digest, sha256_hex};
use crate::jcs;
use crate::ports::IdKind;
use crate::ports::storage::{
    EventFilter, HistoryRead, MAX_PAGE, NewEvent, ReadSnapshot, RouterRead, StorageError,
    StoredConnection, StoredRouteModel, WriteTransaction,
};
use crate::protocol::provider::Digest;
use crate::protocol::{ActorId, EventId, Id};
use crate::services::evals::sealed_comparison::{
    BaseModelBinding, BaseModelFamily, BuildQuantizationTier, QualificationDecision,
    RuntimeBuildBinding, SEALED_COMPARISON_REPORT_SCHEMA_VERSION, SealedComparisonReport,
    is_valid_digest_ref, is_valid_sha256_hex,
};
use crate::services::evals::training_pilot::assert_redaction_clean;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fmt;

/// Schema version for durable qualified adapter route records.
pub const QUALIFIED_ADAPTER_ROUTE_SCHEMA_VERSION: &str = "devworks.qualified_adapter_route.v1";
/// Schema version for published serving qualification matrices (`SW-7394` / `SW-7293`).
pub const SERVING_QUALIFICATION_MATRIX_SCHEMA_VERSION: &str =
    "devworks.serving_qualification_matrix.v1";
/// Schema version for accepted installed-build qualification receipts (`DW-472`).
pub const INSTALLED_BUILD_QUALIFICATION_SCHEMA_VERSION: &str =
    "devworks.installed_build_qualification.v1";
/// Schema version for exact installed-configuration capability witness sets.
pub const ADAPTER_CAPABILITY_WITNESSES_SCHEMA_VERSION: &str =
    "devworks.adapter_capability_witnesses.v1";
/// Schema version for sanitized qualified adapter refusal audit events.
pub const ADAPTER_ROUTE_REFUSAL_SCHEMA_VERSION: &str = "devworks.qualified_adapter_refusal.v1";

/// Canonical upstream model ID prefix identifying a qualified adapter route in `router_models`.
pub const QUALIFIED_ADAPTER_UPSTREAM_PREFIX: &str = "devworks-adapter://";

/// History aggregate kind storing durable admission/revocation events per adapter route model ID.
pub const QUALIFIED_ADAPTER_AGGREGATE: &str = "qualified_adapter_route";
/// History aggregate kind storing sanitized admission refusal audits.
pub const QUALIFIED_ADAPTER_REFUSAL_AGGREGATE: &str = "qualified_adapter_refusal";
/// History event kind recorded when a qualified adapter route is admitted.
pub const QUALIFIED_ADAPTER_ADMITTED_EVENT: &str = "QualifiedAdapterAdmitted";
/// History event kind recorded when a qualified adapter route is revoked/disabled.
pub const QUALIFIED_ADAPTER_REVOKED_EVENT: &str = "QualifiedAdapterRevoked";
/// History event kind recorded when an unqualified adapter candidate is refused.
pub const QUALIFIED_ADAPTER_REFUSED_EVENT: &str = "QualifiedAdapterRefused";

/// Router endpoint profile used for HTTP-served local qualified adapters (`LocalFree`).
pub const QUALIFIED_ADAPTER_ENDPOINT_PROFILE: &str = "CompatibleChat";
/// Router endpoint profile used for embedded in-process local qualified adapters (`LocalFree`).
pub const QUALIFIED_ADAPTER_EMBEDDED_PROFILE: &str = "EmbeddedLocal";

/// Returns `true` when `connection` is an enabled, credential-free local connection permitted
/// to serve a qualified adapter route (`EmbeddedLocal` or `LocalFree` `CompatibleChat`).
pub fn is_supported_local_adapter_connection(connection: &StoredConnection) -> bool {
    if !connection.enabled || !connection.local_free {
        return false;
    }
    match connection.profile.as_str() {
        QUALIFIED_ADAPTER_ENDPOINT_PROFILE => true,
        QUALIFIED_ADAPTER_EMBEDDED_PROFILE => {
            connection.endpoint == "embedded-local" && connection.credential_ref.is_none()
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Stable router block codes (surfaced in availability, catalog & desktop UI)
// ---------------------------------------------------------------------------

pub const ADAPTER_QWEN38_REQUIRES_BF16: &str = "AdapterQwen38RequiresBf16";
pub const ADAPTER_MISSING_SERVING_MATRIX: &str = "AdapterMissingServingMatrix";
pub const ADAPTER_SERVING_MATRIX_UNQUALIFIED: &str = "AdapterServingMatrixUnqualified";
pub const ADAPTER_SERVING_MATRIX_MISMATCH: &str = "AdapterServingMatrixMismatch";
pub const ADAPTER_MISSING_SEALED_COMPARISON: &str = "AdapterMissingSealedComparison";
pub const ADAPTER_SEALED_COMPARISON_CORRUPT: &str = "AdapterSealedComparisonCorrupt";
pub const ADAPTER_NOT_QUALIFIED: &str = "AdapterNotQualified";
pub const ADAPTER_SEALED_COMPARISON_MISMATCH: &str = "AdapterSealedComparisonMismatch";
pub const ADAPTER_BUILD_PARITY_FAILED: &str = "AdapterBuildParityFailed";
pub const ADAPTER_MISSING_INSTALLED_BUILD_QUALIFICATION: &str =
    "AdapterMissingInstalledBuildQualification";
pub const ADAPTER_INSTALLED_BUILD_UNQUALIFIED: &str = "AdapterInstalledBuildUnqualified";
pub const ADAPTER_INSTALLED_BUILD_MISMATCH: &str = "AdapterInstalledBuildMismatch";
pub const ADAPTER_MISSING_CAPABILITY_WITNESSES: &str = "AdapterMissingCapabilityWitnesses";
pub const ADAPTER_CAPABILITY_WITNESS_MISMATCH: &str = "AdapterCapabilityWitnessMismatch";
pub const ADAPTER_CAPABILITY_TOOLS_FAILED: &str = "AdapterCapabilityToolsFailed";
pub const ADAPTER_CAPABILITY_REASONING_FAILED: &str = "AdapterCapabilityReasoningFailed";
pub const ADAPTER_CAPABILITY_STRUCTURED_OUTPUT_FAILED: &str =
    "AdapterCapabilityStructuredOutputFailed";
pub const ADAPTER_CAPABILITY_IMAGES_FAILED: &str = "AdapterCapabilityImagesFailed";
pub const ADAPTER_CAPABILITY_CANCELLATION_FAILED: &str = "AdapterCapabilityCancellationFailed";
pub const ADAPTER_REQUIRES_LOCAL_FREE_CONNECTION: &str = "AdapterRequiresLocalFreeConnection";
pub const ADAPTER_BASE_ROUTE_MISSING: &str = "AdapterBaseRouteMissing";
pub const ADAPTER_ARTIFACT_TAMPERED: &str = "AdapterArtifactTampered";
pub const ADAPTER_BASE_CONFIG_TAMPERED: &str = "AdapterBaseConfigTampered";
pub const ADAPTER_ROUTE_DISABLED: &str = "AdapterRouteDisabled";
pub const ADAPTER_ROUTE_UNVERIFIED: &str = "AdapterRouteUnverified";
pub const ADAPTER_OPT_IN_ONLY: &str = "AdapterOptInOnly";

const MAX_SHORT_LABEL_BYTES: usize = 256;
const MAX_DISPLAY_NAME_BYTES: usize = 256;
const MAX_DETAIL_BYTES: usize = 512;
const MAX_MATRIX_ENTRIES: usize = 512;

/// Returns `true` when `upstream_model_id` identifies a qualified local adapter route.
pub fn is_qualified_adapter_upstream(upstream_model_id: &str) -> bool {
    upstream_model_id.starts_with(QUALIFIED_ADAPTER_UPSTREAM_PREFIX)
}

/// Canonical deterministic upstream identifier binding the exact base family, repo, revision,
/// build tier, and adapter digest. Distinct from every base model upstream identifier.
pub fn qualified_adapter_upstream_id(
    base_model: &BaseModelBinding,
    build_tier: BuildQuantizationTier,
    adapter_digest: &str,
) -> String {
    let family = base_model.family.as_str();
    let digest_hex = adapter_digest
        .strip_prefix("sha256:")
        .unwrap_or(adapter_digest);
    format!(
        "{QUALIFIED_ADAPTER_UPSTREAM_PREFIX}{family}/{}@{}/{}/{}",
        base_model.repo_id,
        base_model.revision,
        build_tier.as_str(),
        digest_hex
    )
}

/// Deterministic 64-character lowercase hex route model ID for an `EmbeddedLocal` qualified
/// adapter route, binding the exact base snapshot identity and adapter digest while satisfying
/// the `router_models` content-addressed `EmbeddedLocal` identity constraint.
pub fn qualified_adapter_embedded_route_id(base_route_model_id: &Id, adapter_digest: &str) -> Id {
    let digest_hex = adapter_digest
        .strip_prefix("sha256:")
        .unwrap_or(adapter_digest);
    let payload = format!(
        "DevWorks qualified adapter route v1\0{}\0{digest_hex}",
        base_route_model_id.as_str()
    );
    Id::new(sha256_hex(payload.as_bytes())).expect("64-hex SHA-256 is a valid Id")
}

/// Extract the build tier label (`q4`, `q8`, `bf16`) from a canonical adapter upstream ID.
pub fn parse_upstream_build_tier(upstream_model_id: &str) -> Option<&str> {
    let rest = upstream_model_id.strip_prefix(QUALIFIED_ADAPTER_UPSTREAM_PREFIX)?;
    let mut parts = rest.rsplit('/');
    let _digest = parts.next()?;
    let tier = parts.next()?;
    matches!(tier, "q4" | "q8" | "bf16").then_some(tier)
}

/// Extract a shortened adapter digest prefix (12 hex chars) from a canonical adapter upstream ID.
pub fn parse_upstream_adapter_digest_short(upstream_model_id: &str) -> Option<&str> {
    let rest = upstream_model_id.strip_prefix(QUALIFIED_ADAPTER_UPSTREAM_PREFIX)?;
    let digest = rest.rsplit('/').next()?;
    if is_valid_sha256_hex(digest) {
        Some(&digest[..12])
    } else {
        None
    }
}

/// Extract the pinned base model repository ID (e.g., `Qwen/Qwen4-35B-A3B`) from a canonical
/// qualified adapter upstream ID.
pub fn parse_upstream_base_repo(upstream_model_id: &str) -> Option<&str> {
    let rest = upstream_model_id.strip_prefix(QUALIFIED_ADAPTER_UPSTREAM_PREFIX)?;
    let (_, after_family) = rest.split_once('/')?;
    let (repo, _) = after_family.split_once('@')?;
    (!repo.is_empty()).then_some(repo)
}

// ---------------------------------------------------------------------------
// Serving qualification matrix (`SW-7394` Qwen 4 & `SW-7293` Qwen 3.8 bf16-only)
// ---------------------------------------------------------------------------

/// Published serving qualification matrix authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServingMatrixSource {
    /// Qwen 4 (`SW-7394`): permits `q4`, `q8`, and `bf16` builds.
    Qwen4Sw7394,
    /// Qwen 3.8 (`SW-7293`): permits **`bf16` ONLY** (`q4` and `q8` are unconditionally refused).
    Qwen38Sw7293,
    /// Training candidates have no published serving matrix. Never accept or emit this as evidence.
    #[serde(skip)]
    GlimmerUnqualified,
}

impl ServingMatrixSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Qwen4Sw7394 => "qwen4_sw_7394",
            Self::Qwen38Sw7293 => "qwen38_sw_7293",
            Self::GlimmerUnqualified => "glimmer_unqualified",
        }
    }

    pub const fn expected_family(self) -> BaseModelFamily {
        match self {
            Self::Qwen4Sw7394 => BaseModelFamily::Qwen4Moe,
            Self::Qwen38Sw7293 => BaseModelFamily::Qwen38Dense,
            Self::GlimmerUnqualified => BaseModelFamily::Glimmer,
        }
    }

    pub const fn for_family(family: BaseModelFamily) -> Self {
        match family {
            BaseModelFamily::Qwen4Moe => Self::Qwen4Sw7394,
            BaseModelFamily::Qwen38Dense => Self::Qwen38Sw7293,
            BaseModelFamily::Glimmer => Self::GlimmerUnqualified,
        }
    }

    pub const fn supports_tier(self, tier: BuildQuantizationTier) -> bool {
        match self {
            Self::Qwen4Sw7394 => matches!(
                tier,
                BuildQuantizationTier::Q4 | BuildQuantizationTier::Q8 | BuildQuantizationTier::Bf16
            ),
            Self::Qwen38Sw7293 => matches!(tier, BuildQuantizationTier::Bf16),
            Self::GlimmerUnqualified => false,
        }
    }
}

/// One exact `(runtime_tag, backend, platform, build_tier, base_model)` entry in a published
/// serving qualification matrix.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServingMatrixEntry {
    pub entry_id: String,
    pub source: ServingMatrixSource,
    pub runtime_tag: String,
    pub backend: String,
    pub platform: String,
    pub build_tier: BuildQuantizationTier,
    pub base_model: BaseModelBinding,
    /// Must be `true` to qualify for router admission.
    pub qualified: bool,
    /// Exact `sha256:<64-hex>` digest of the published matrix entry record.
    pub published_digest: String,
}

impl ServingMatrixEntry {
    pub fn validate(&self) -> Result<(), QualifiedAdapterError> {
        validate_bounded_str("entry_id", &self.entry_id, MAX_SHORT_LABEL_BYTES)?;
        validate_bounded_str("runtime_tag", &self.runtime_tag, MAX_SHORT_LABEL_BYTES)?;
        validate_bounded_str("backend", &self.backend, MAX_SHORT_LABEL_BYTES)?;
        validate_bounded_str("platform", &self.platform, MAX_SHORT_LABEL_BYTES)?;
        self.base_model
            .validate()
            .map_err(|e| QualifiedAdapterError::InvalidInput(e.to_string()))?;
        if !is_valid_digest_ref(&self.published_digest) {
            return Err(QualifiedAdapterError::InvalidDigest {
                field: "serving_matrix_entry.published_digest".into(),
                value: self.published_digest.clone(),
            });
        }
        if self.source == ServingMatrixSource::GlimmerUnqualified
            || self.source.expected_family() != self.base_model.family
        {
            return Err(QualifiedAdapterError::InvalidInput(format!(
                "serving matrix entry `{}` source `{}` does not match base family `{}`",
                self.entry_id,
                self.source.as_str(),
                self.base_model.family.as_str()
            )));
        }
        Ok(())
    }

    pub fn matches_target(
        &self,
        runtime_tag: &str,
        backend: &str,
        platform: &str,
        build_tier: BuildQuantizationTier,
        base_model: &BaseModelBinding,
    ) -> bool {
        self.runtime_tag == runtime_tag
            && self.backend == backend
            && self.platform == platform
            && self.build_tier == build_tier
            && &self.base_model == base_model
    }
}

/// Content-addressed published serving qualification matrix containing `SW-7394` / `SW-7293` rows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServingQualificationMatrix {
    pub schema_version: String,
    pub matrix_digest: String,
    pub entries: Vec<ServingMatrixEntry>,
}

impl ServingQualificationMatrix {
    pub fn build(entries: Vec<ServingMatrixEntry>) -> Result<Self, QualifiedAdapterError> {
        if entries.len() > MAX_MATRIX_ENTRIES {
            return Err(QualifiedAdapterError::InvalidInput(format!(
                "serving qualification matrix exceeds max {MAX_MATRIX_ENTRIES} entries"
            )));
        }
        let mut seen = BTreeSet::new();
        for entry in &entries {
            entry.validate()?;
            if !seen.insert(entry.entry_id.as_str()) {
                return Err(QualifiedAdapterError::InvalidInput(format!(
                    "duplicate serving matrix entry_id `{}`",
                    entry.entry_id
                )));
            }
        }
        let mut matrix = Self {
            schema_version: SERVING_QUALIFICATION_MATRIX_SCHEMA_VERSION.to_owned(),
            matrix_digest: String::new(),
            entries,
        };
        matrix.matrix_digest = matrix.compute_digest()?;
        Ok(matrix)
    }

    pub fn compute_digest(&self) -> Result<String, QualifiedAdapterError> {
        let mut val = serde_json::to_value(self)
            .map_err(|e| QualifiedAdapterError::CanonicalizationFailed(e.to_string()))?;
        if let Value::Object(map) = &mut val {
            map.remove("matrixDigest");
        }
        let hex = canonical_digest(&val)
            .map_err(|e| QualifiedAdapterError::CanonicalizationFailed(e.to_string()))?;
        Ok(format!("sha256:{hex}"))
    }

    pub fn verify_digest(&self) -> Result<(), QualifiedAdapterError> {
        if self.schema_version != SERVING_QUALIFICATION_MATRIX_SCHEMA_VERSION {
            return Err(QualifiedAdapterError::UnsupportedSchemaVersion {
                expected: SERVING_QUALIFICATION_MATRIX_SCHEMA_VERSION.to_owned(),
                found: self.schema_version.clone(),
            });
        }
        let expected = self.compute_digest()?;
        if self.matrix_digest != expected {
            return Err(QualifiedAdapterError::IntegrityViolation(format!(
                "serving qualification matrix digest mismatch: expected `{expected}`, found `{}`",
                self.matrix_digest
            )));
        }
        for entry in &self.entries {
            entry.validate()?;
        }
        Ok(())
    }

    pub fn find_exact(
        &self,
        runtime_tag: &str,
        backend: &str,
        platform: &str,
        build_tier: BuildQuantizationTier,
        base_model: &BaseModelBinding,
    ) -> Option<&ServingMatrixEntry> {
        self.entries
            .iter()
            .find(|e| e.matches_target(runtime_tag, backend, platform, build_tier, base_model))
    }
}

// ---------------------------------------------------------------------------
// Accepted DW-472 exact installed-build qualification receipt
// ---------------------------------------------------------------------------

/// Live identity of the currently running installed native host/runtime build (`DW-472`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InstalledBuildIdentity {
    /// Exact `sha256:<64-hex>` digest of the installed native DevWorks/runtime build.
    pub installed_build_digest: String,
    pub platform: String,
    pub runtime_tag: String,
    pub backend: String,
}

impl InstalledBuildIdentity {
    pub fn validate(&self) -> Result<(), QualifiedAdapterError> {
        if !is_valid_digest_ref(&self.installed_build_digest) {
            return Err(QualifiedAdapterError::InvalidDigest {
                field: "installed_build.installed_build_digest".into(),
                value: self.installed_build_digest.clone(),
            });
        }
        validate_bounded_str(
            "installed_build.platform",
            &self.platform,
            MAX_SHORT_LABEL_BYTES,
        )?;
        validate_bounded_str(
            "installed_build.runtime_tag",
            &self.runtime_tag,
            MAX_SHORT_LABEL_BYTES,
        )?;
        validate_bounded_str(
            "installed_build.backend",
            &self.backend,
            MAX_SHORT_LABEL_BYTES,
        )?;
        Ok(())
    }

    /// Compare this live installed build against a candidate or admitted route's fields,
    /// returning every mismatched field as `AdapterUnavailabilityReason::InstalledBuildMismatch`.
    pub fn mismatch_reasons(
        &self,
        installed_build_digest: &str,
        platform: &str,
        runtime_tag: &str,
        backend: &str,
    ) -> Vec<AdapterUnavailabilityReason> {
        let mut reasons = Vec::new();
        if !is_valid_digest_ref(&self.installed_build_digest)
            || self.installed_build_digest != installed_build_digest
        {
            reasons.push(AdapterUnavailabilityReason::InstalledBuildMismatch {
                field: "installed_build_digest".into(),
            });
        }
        if self.platform != platform {
            reasons.push(AdapterUnavailabilityReason::InstalledBuildMismatch {
                field: "platform".into(),
            });
        }
        if self.runtime_tag != runtime_tag {
            reasons.push(AdapterUnavailabilityReason::InstalledBuildMismatch {
                field: "runtime_tag".into(),
            });
        }
        if self.backend != backend {
            reasons.push(AdapterUnavailabilityReason::InstalledBuildMismatch {
                field: "backend".into(),
            });
        }
        reasons
    }

    /// Verify that a durable [`QualifiedAdapterRouteRecord`] matches this live running host build,
    /// failing closed with [`AdapterUnavailabilityReason::InstalledBuildMismatch`] /
    /// [`ADAPTER_INSTALLED_BUILD_MISMATCH`] whenever any field differs.
    pub fn verify_record(
        &self,
        record: &QualifiedAdapterRouteRecord,
    ) -> Result<(), QualifiedAdapterError> {
        let reasons = self.mismatch_reasons(
            &record.installed_build_digest,
            &record.platform,
            &record.runtime_tag,
            &record.backend,
        );
        if !reasons.is_empty() {
            let block_codes = dedup_block_codes(&reasons);
            return Err(QualifiedAdapterError::Unavailable {
                reasons,
                block_codes,
                audit_digest: None,
            });
        }
        Ok(())
    }
}

/// Accepted `DW-472` installed-build qualification receipt binding the exact local
/// `(installed_build_digest, platform, runtime_tag, backend)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InstalledBuildQualificationReceipt {
    pub schema_version: String,
    pub receipt_digest: String,
    /// Exact `sha256:<64-hex>` digest of the installed native DevWorks/runtime build.
    pub installed_build_digest: String,
    pub platform: String,
    pub runtime_tag: String,
    pub backend: String,
    /// Must be `true` (accepted); unaccepted or pending builds fail closed.
    pub accepted: bool,
    pub accepted_at_ms: i64,
}

impl InstalledBuildQualificationReceipt {
    pub fn build(
        installed_build_digest: impl Into<String>,
        platform: impl Into<String>,
        runtime_tag: impl Into<String>,
        backend: impl Into<String>,
        accepted: bool,
        accepted_at_ms: i64,
    ) -> Result<Self, QualifiedAdapterError> {
        let mut rec = Self {
            schema_version: INSTALLED_BUILD_QUALIFICATION_SCHEMA_VERSION.to_owned(),
            receipt_digest: String::new(),
            installed_build_digest: installed_build_digest.into(),
            platform: platform.into(),
            runtime_tag: runtime_tag.into(),
            backend: backend.into(),
            accepted,
            accepted_at_ms,
        };
        rec.validate_fields()?;
        rec.receipt_digest = rec.compute_digest()?;
        Ok(rec)
    }

    fn validate_fields(&self) -> Result<(), QualifiedAdapterError> {
        if self.schema_version != INSTALLED_BUILD_QUALIFICATION_SCHEMA_VERSION {
            return Err(QualifiedAdapterError::UnsupportedSchemaVersion {
                expected: INSTALLED_BUILD_QUALIFICATION_SCHEMA_VERSION.to_owned(),
                found: self.schema_version.clone(),
            });
        }
        if !is_valid_digest_ref(&self.installed_build_digest) {
            return Err(QualifiedAdapterError::InvalidDigest {
                field: "installed_build_receipt.installed_build_digest".into(),
                value: self.installed_build_digest.clone(),
            });
        }
        validate_bounded_str(
            "installed_build_receipt.platform",
            &self.platform,
            MAX_SHORT_LABEL_BYTES,
        )?;
        validate_bounded_str(
            "installed_build_receipt.runtime_tag",
            &self.runtime_tag,
            MAX_SHORT_LABEL_BYTES,
        )?;
        validate_bounded_str(
            "installed_build_receipt.backend",
            &self.backend,
            MAX_SHORT_LABEL_BYTES,
        )?;
        Ok(())
    }

    pub fn compute_digest(&self) -> Result<String, QualifiedAdapterError> {
        let mut val = serde_json::to_value(self)
            .map_err(|e| QualifiedAdapterError::CanonicalizationFailed(e.to_string()))?;
        if let Value::Object(map) = &mut val {
            map.remove("receiptDigest");
        }
        let hex = canonical_digest(&val)
            .map_err(|e| QualifiedAdapterError::CanonicalizationFailed(e.to_string()))?;
        Ok(format!("sha256:{hex}"))
    }

    pub fn verify_digest(&self) -> Result<(), QualifiedAdapterError> {
        self.validate_fields()?;
        let expected = self.compute_digest()?;
        if self.receipt_digest != expected {
            return Err(QualifiedAdapterError::IntegrityViolation(format!(
                "installed-build qualification receipt digest mismatch: expected `{expected}`, found `{}`",
                self.receipt_digest
            )));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Exact installed-configuration capability witnesses (AC2)
// ---------------------------------------------------------------------------

/// The five mandatory DevWorks capability witnesses required for every offered installed
/// adapter configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterCapabilityKind {
    Tools,
    Reasoning,
    StructuredOutput,
    Images,
    CleanCancellation,
}

impl AdapterCapabilityKind {
    pub const ALL: [Self; 5] = [
        Self::Tools,
        Self::Reasoning,
        Self::StructuredOutput,
        Self::Images,
        Self::CleanCancellation,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tools => "tools",
            Self::Reasoning => "reasoning",
            Self::StructuredOutput => "structured_output",
            Self::Images => "images",
            Self::CleanCancellation => "clean_cancellation",
        }
    }

    pub const fn failure_block_code(self) -> &'static str {
        match self {
            Self::Tools => ADAPTER_CAPABILITY_TOOLS_FAILED,
            Self::Reasoning => ADAPTER_CAPABILITY_REASONING_FAILED,
            Self::StructuredOutput => ADAPTER_CAPABILITY_STRUCTURED_OUTPUT_FAILED,
            Self::Images => ADAPTER_CAPABILITY_IMAGES_FAILED,
            Self::CleanCancellation => ADAPTER_CAPABILITY_CANCELLATION_FAILED,
        }
    }
}

/// Witness for a single DevWorks capability on an exact installed configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapabilityWitness {
    pub capability: AdapterCapabilityKind,
    pub passed: bool,
    /// Exact `sha256:<64-hex>` digest of the recorded capability verification witness.
    pub evidence_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl CapabilityWitness {
    pub fn passed(
        capability: AdapterCapabilityKind,
        evidence_digest: impl Into<String>,
    ) -> Result<Self, QualifiedAdapterError> {
        let witness = Self {
            capability,
            passed: true,
            evidence_digest: evidence_digest.into(),
            detail: None,
        };
        witness.validate(capability)?;
        Ok(witness)
    }

    pub fn failed(
        capability: AdapterCapabilityKind,
        evidence_digest: impl Into<String>,
        detail: impl Into<String>,
    ) -> Result<Self, QualifiedAdapterError> {
        let witness = Self {
            capability,
            passed: false,
            evidence_digest: evidence_digest.into(),
            detail: Some(detail.into()),
        };
        witness.validate(capability)?;
        Ok(witness)
    }

    pub fn validate(&self, expected: AdapterCapabilityKind) -> Result<(), QualifiedAdapterError> {
        if self.capability != expected {
            return Err(QualifiedAdapterError::InvalidInput(format!(
                "capability witness slot mismatch: expected `{}`, found `{}`",
                expected.as_str(),
                self.capability.as_str()
            )));
        }
        if !is_valid_digest_ref(&self.evidence_digest) {
            return Err(QualifiedAdapterError::InvalidDigest {
                field: format!("capability_witness.{}.evidence_digest", expected.as_str()),
                value: self.evidence_digest.clone(),
            });
        }
        if let Some(detail) = &self.detail {
            validate_bounded_str(
                &format!("capability_witness.{}.detail", expected.as_str()),
                detail,
                MAX_DETAIL_BYTES,
            )?;
        }
        Ok(())
    }
}

/// Complete set of five DevWorks capability witnesses bound to one exact installed configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AdapterCapabilityWitnessSet {
    pub schema_version: String,
    pub witness_set_digest: String,
    pub installed_build_digest: String,
    pub platform: String,
    pub runtime_tag: String,
    pub backend: String,
    pub build_tier: BuildQuantizationTier,
    pub base_model: BaseModelBinding,
    pub adapter_digest: String,
    pub tools: CapabilityWitness,
    pub reasoning: CapabilityWitness,
    pub structured_output: CapabilityWitness,
    pub images: CapabilityWitness,
    pub clean_cancellation: CapabilityWitness,
}

impl AdapterCapabilityWitnessSet {
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        installed_build_digest: impl Into<String>,
        platform: impl Into<String>,
        runtime_tag: impl Into<String>,
        backend: impl Into<String>,
        build_tier: BuildQuantizationTier,
        base_model: BaseModelBinding,
        adapter_digest: impl Into<String>,
        tools: CapabilityWitness,
        reasoning: CapabilityWitness,
        structured_output: CapabilityWitness,
        images: CapabilityWitness,
        clean_cancellation: CapabilityWitness,
    ) -> Result<Self, QualifiedAdapterError> {
        let mut set = Self {
            schema_version: ADAPTER_CAPABILITY_WITNESSES_SCHEMA_VERSION.to_owned(),
            witness_set_digest: String::new(),
            installed_build_digest: installed_build_digest.into(),
            platform: platform.into(),
            runtime_tag: runtime_tag.into(),
            backend: backend.into(),
            build_tier,
            base_model,
            adapter_digest: adapter_digest.into(),
            tools,
            reasoning,
            structured_output,
            images,
            clean_cancellation,
        };
        set.validate_fields()?;
        set.witness_set_digest = set.compute_digest()?;
        Ok(set)
    }

    fn validate_fields(&self) -> Result<(), QualifiedAdapterError> {
        if self.schema_version != ADAPTER_CAPABILITY_WITNESSES_SCHEMA_VERSION {
            return Err(QualifiedAdapterError::UnsupportedSchemaVersion {
                expected: ADAPTER_CAPABILITY_WITNESSES_SCHEMA_VERSION.to_owned(),
                found: self.schema_version.clone(),
            });
        }
        if !is_valid_digest_ref(&self.installed_build_digest) {
            return Err(QualifiedAdapterError::InvalidDigest {
                field: "capability_witnesses.installed_build_digest".into(),
                value: self.installed_build_digest.clone(),
            });
        }
        validate_bounded_str(
            "capability_witnesses.platform",
            &self.platform,
            MAX_SHORT_LABEL_BYTES,
        )?;
        validate_bounded_str(
            "capability_witnesses.runtime_tag",
            &self.runtime_tag,
            MAX_SHORT_LABEL_BYTES,
        )?;
        validate_bounded_str(
            "capability_witnesses.backend",
            &self.backend,
            MAX_SHORT_LABEL_BYTES,
        )?;
        self.base_model
            .validate()
            .map_err(|e| QualifiedAdapterError::InvalidInput(e.to_string()))?;
        if !is_valid_digest_ref(&self.adapter_digest) {
            return Err(QualifiedAdapterError::InvalidDigest {
                field: "capability_witnesses.adapter_digest".into(),
                value: self.adapter_digest.clone(),
            });
        }
        self.tools.validate(AdapterCapabilityKind::Tools)?;
        self.reasoning.validate(AdapterCapabilityKind::Reasoning)?;
        self.structured_output
            .validate(AdapterCapabilityKind::StructuredOutput)?;
        self.images.validate(AdapterCapabilityKind::Images)?;
        self.clean_cancellation
            .validate(AdapterCapabilityKind::CleanCancellation)?;
        Ok(())
    }

    pub fn compute_digest(&self) -> Result<String, QualifiedAdapterError> {
        let mut val = serde_json::to_value(self)
            .map_err(|e| QualifiedAdapterError::CanonicalizationFailed(e.to_string()))?;
        if let Value::Object(map) = &mut val {
            map.remove("witnessSetDigest");
        }
        let hex = canonical_digest(&val)
            .map_err(|e| QualifiedAdapterError::CanonicalizationFailed(e.to_string()))?;
        Ok(format!("sha256:{hex}"))
    }

    pub fn verify_digest(&self) -> Result<(), QualifiedAdapterError> {
        self.validate_fields()?;
        let expected = self.compute_digest()?;
        if self.witness_set_digest != expected {
            return Err(QualifiedAdapterError::IntegrityViolation(format!(
                "capability witness set digest mismatch: expected `{expected}`, found `{}`",
                self.witness_set_digest
            )));
        }
        Ok(())
    }

    /// Returns all capabilities whose witness did not pass.
    pub fn failed_capabilities(&self) -> Vec<AdapterCapabilityKind> {
        let mut failed = Vec::new();
        for witness in [
            &self.tools,
            &self.reasoning,
            &self.structured_output,
            &self.images,
            &self.clean_cancellation,
        ] {
            if !witness.passed {
                failed.push(witness.capability);
            }
        }
        failed
    }
}

// ---------------------------------------------------------------------------
// Structured unavailability taxonomy & errors
// ---------------------------------------------------------------------------

/// Concrete structured reason why an installed adapter configuration cannot be offered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum AdapterUnavailabilityReason {
    Qwen38NonBf16Unsupported {
        requested_tier: BuildQuantizationTier,
    },
    MissingServingMatrixEntry,
    ServingMatrixEntryUnqualified {
        entry_id: String,
    },
    ServingMatrixMismatch {
        detail: String,
    },
    MissingD5SealedComparison,
    D5ReportIntegrityFailed {
        detail: String,
    },
    D5NotQualified {
        decision: QualificationDecision,
    },
    D5BindingMismatch {
        field: String,
    },
    D5BuildParityMissingOrFailed,
    MissingInstalledBuildQualification,
    InstalledBuildQualificationNotAccepted,
    InstalledBuildMismatch {
        field: String,
    },
    MissingCapabilityWitnesses,
    CapabilityWitnessMismatch {
        field: String,
    },
    CapabilityWitnessFailed {
        capability: AdapterCapabilityKind,
    },
    LocalFreeConnectionRequired,
    BaseRouteNotConfigured,
    AdapterArtifactTampered {
        expected: String,
        actual: String,
    },
    BaseConfigTampered {
        expected: String,
        actual: String,
    },
    AdapterRouteDisabledOrRevoked,
}

impl AdapterUnavailabilityReason {
    /// Stable router block code corresponding to this unavailability reason.
    pub const fn block_code(&self) -> &'static str {
        match self {
            Self::Qwen38NonBf16Unsupported { .. } => ADAPTER_QWEN38_REQUIRES_BF16,
            Self::MissingServingMatrixEntry => ADAPTER_MISSING_SERVING_MATRIX,
            Self::ServingMatrixEntryUnqualified { .. } => ADAPTER_SERVING_MATRIX_UNQUALIFIED,
            Self::ServingMatrixMismatch { .. } => ADAPTER_SERVING_MATRIX_MISMATCH,
            Self::MissingD5SealedComparison => ADAPTER_MISSING_SEALED_COMPARISON,
            Self::D5ReportIntegrityFailed { .. } => ADAPTER_SEALED_COMPARISON_CORRUPT,
            Self::D5NotQualified { .. } => ADAPTER_NOT_QUALIFIED,
            Self::D5BindingMismatch { .. } => ADAPTER_SEALED_COMPARISON_MISMATCH,
            Self::D5BuildParityMissingOrFailed => ADAPTER_BUILD_PARITY_FAILED,
            Self::MissingInstalledBuildQualification => {
                ADAPTER_MISSING_INSTALLED_BUILD_QUALIFICATION
            }
            Self::InstalledBuildQualificationNotAccepted => ADAPTER_INSTALLED_BUILD_UNQUALIFIED,
            Self::InstalledBuildMismatch { .. } => ADAPTER_INSTALLED_BUILD_MISMATCH,
            Self::MissingCapabilityWitnesses => ADAPTER_MISSING_CAPABILITY_WITNESSES,
            Self::CapabilityWitnessMismatch { .. } => ADAPTER_CAPABILITY_WITNESS_MISMATCH,
            Self::CapabilityWitnessFailed { capability } => capability.failure_block_code(),
            Self::LocalFreeConnectionRequired => ADAPTER_REQUIRES_LOCAL_FREE_CONNECTION,
            Self::BaseRouteNotConfigured => ADAPTER_BASE_ROUTE_MISSING,
            Self::AdapterArtifactTampered { .. } => ADAPTER_ARTIFACT_TAMPERED,
            Self::BaseConfigTampered { .. } => ADAPTER_BASE_CONFIG_TAMPERED,
            Self::AdapterRouteDisabledOrRevoked => ADAPTER_ROUTE_DISABLED,
        }
    }
}

impl fmt::Display for AdapterUnavailabilityReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Qwen38NonBf16Unsupported { requested_tier } => write!(
                f,
                "Qwen 3.8 adapter routes require bf16; `{}` builds are unsupported",
                requested_tier.as_str()
            ),
            Self::MissingServingMatrixEntry => {
                write!(
                    f,
                    "no matching entry in the published serving qualification matrix"
                )
            }
            Self::ServingMatrixEntryUnqualified { entry_id } => write!(
                f,
                "serving qualification matrix entry `{entry_id}` is not marked qualified"
            ),
            Self::ServingMatrixMismatch { detail } => {
                write!(f, "serving qualification matrix mismatch: {detail}")
            }
            Self::MissingD5SealedComparison => {
                write!(
                    f,
                    "missing accepted paired sealed-comparison report for this build and adapter"
                )
            }
            Self::D5ReportIntegrityFailed { detail } => {
                write!(
                    f,
                    "sealed-comparison report failed integrity check: {detail}"
                )
            }
            Self::D5NotQualified { decision } => {
                write!(
                    f,
                    "sealed-comparison verdict is `{decision:?}` (must be Qualified)"
                )
            }
            Self::D5BindingMismatch { field } => {
                write!(
                    f,
                    "sealed-comparison binding `{field}` does not match the offered route"
                )
            }
            Self::D5BuildParityMissingOrFailed => {
                write!(
                    f,
                    "cross-build or externally-merged parity evidence is missing or failed"
                )
            }
            Self::MissingInstalledBuildQualification => {
                write!(f, "missing accepted installed-build qualification receipt")
            }
            Self::InstalledBuildQualificationNotAccepted => {
                write!(f, "installed-build qualification receipt was not accepted")
            }
            Self::InstalledBuildMismatch { field } => {
                write!(
                    f,
                    "installed-build qualification field `{field}` does not match local runtime"
                )
            }
            Self::MissingCapabilityWitnesses => {
                write!(f, "missing installed-configuration capability witnesses")
            }
            Self::CapabilityWitnessMismatch { field } => {
                write!(
                    f,
                    "capability witness binding `{field}` does not match offered route"
                )
            }
            Self::CapabilityWitnessFailed { capability } => {
                write!(
                    f,
                    "required capability witness `{}` failed",
                    capability.as_str()
                )
            }
            Self::LocalFreeConnectionRequired => {
                write!(
                    f,
                    "qualified adapter route requires an enabled LocalFree EmbeddedLocal or CompatibleChat connection"
                )
            }
            Self::BaseRouteNotConfigured => {
                write!(
                    f,
                    "base route model must exist and remain distinct from the opt-in adapter route"
                )
            }
            Self::AdapterArtifactTampered { expected, actual } => write!(
                f,
                "adapter artifact digest mismatch (expected `{expected}`, observed `{actual}`)"
            ),
            Self::BaseConfigTampered { expected, actual } => write!(
                f,
                "base config SHA-256 mismatch (expected `{expected}`, observed `{actual}`)"
            ),
            Self::AdapterRouteDisabledOrRevoked => {
                write!(f, "qualified adapter route is disabled or revoked")
            }
        }
    }
}

/// Fail-closed error taxonomy for qualified adapter route validation, admission, and reload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QualifiedAdapterError {
    UnsupportedSchemaVersion {
        expected: String,
        found: String,
    },
    InvalidInput(String),
    InvalidDigest {
        field: String,
        value: String,
    },
    PermissionDenied(String),
    SecretDetected,
    CanonicalizationFailed(String),
    IntegrityViolation(String),
    Unavailable {
        reasons: Vec<AdapterUnavailabilityReason>,
        block_codes: Vec<&'static str>,
        audit_digest: Option<Digest>,
    },
    Storage(String),
}

impl fmt::Display for QualifiedAdapterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSchemaVersion { expected, found } => {
                write!(
                    f,
                    "unsupported schema version `{found}` (expected `{expected}`)"
                )
            }
            Self::InvalidInput(msg) => write!(f, "invalid qualified adapter input: {msg}"),
            Self::InvalidDigest { field, value } => {
                write!(f, "invalid digest in `{field}`: `{value}`")
            }
            Self::PermissionDenied(msg) => write!(f, "permission denied: {msg}"),
            Self::SecretDetected => write!(f, "secret detected by redactor scan"),
            Self::CanonicalizationFailed(msg) => write!(f, "canonicalization failed: {msg}"),
            Self::IntegrityViolation(msg) => write!(f, "integrity violation: {msg}"),
            Self::Unavailable {
                reasons,
                block_codes,
                ..
            } => write!(
                f,
                "qualified adapter route unavailable [{}]: {}",
                block_codes.join(", "),
                reasons
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
            Self::Storage(msg) => write!(f, "storage error: {msg}"),
        }
    }
}

impl std::error::Error for QualifiedAdapterError {}

impl From<StorageError> for QualifiedAdapterError {
    fn from(value: StorageError) -> Self {
        Self::Storage(value.to_string())
    }
}

// ---------------------------------------------------------------------------
// Candidate specification, durable route identity, assessment & refusal audit
// ---------------------------------------------------------------------------

/// Specification of one installed adapter configuration being evaluated for opt-in router offering.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QualifiedAdapterRouteCandidate {
    /// Distinct named route ID in `router_models` (never replaces `base_route_model_id`).
    pub route_model_id: Id,
    pub display_name: String,
    /// Existing base route model ID so the owner can switch back to base cleanly at any time.
    pub base_route_model_id: Id,
    /// Local-free `CompatibleChat` connection ID serving the local runtime.
    pub connection_id: Id,
    pub base_model: BaseModelBinding,
    pub adapter_id: String,
    /// Exact `sha256:<64-hex>` digest of the frozen PEFT adapter artifact.
    pub adapter_digest: String,
    pub runtime_tag: String,
    pub backend: String,
    pub platform: String,
    pub build_tier: BuildQuantizationTier,
    /// Exact `sha256:<64-hex>` digest of the installed native DevWorks/runtime build.
    pub installed_build_digest: String,
    /// Declared context window in tokens (if known).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<i64>,
    /// Declared explicit efforts (`EffortName` wire names other than `Default`).
    #[serde(default)]
    pub efforts: Vec<String>,
}

impl QualifiedAdapterRouteCandidate {
    pub fn validate(&self) -> Result<(), QualifiedAdapterError> {
        if super::latest::alias_family(self.route_model_id.as_str()).is_some() {
            return Err(QualifiedAdapterError::InvalidInput(
                "route_model_id cannot reuse a reserved latest alias".into(),
            ));
        }
        if self.route_model_id == self.base_route_model_id {
            return Err(QualifiedAdapterError::InvalidInput(
                "route_model_id must be distinct from base_route_model_id".into(),
            ));
        }
        validate_bounded_str(
            "candidate.display_name",
            &self.display_name,
            MAX_DISPLAY_NAME_BYTES,
        )?;
        self.base_model
            .validate()
            .map_err(|e| QualifiedAdapterError::InvalidInput(e.to_string()))?;
        validate_bounded_str(
            "candidate.adapter_id",
            &self.adapter_id,
            MAX_SHORT_LABEL_BYTES,
        )?;
        if !is_valid_digest_ref(&self.adapter_digest) {
            return Err(QualifiedAdapterError::InvalidDigest {
                field: "candidate.adapter_digest".into(),
                value: self.adapter_digest.clone(),
            });
        }
        validate_bounded_str(
            "candidate.runtime_tag",
            &self.runtime_tag,
            MAX_SHORT_LABEL_BYTES,
        )?;
        validate_bounded_str("candidate.backend", &self.backend, MAX_SHORT_LABEL_BYTES)?;
        validate_bounded_str("candidate.platform", &self.platform, MAX_SHORT_LABEL_BYTES)?;
        if !is_valid_digest_ref(&self.installed_build_digest) {
            return Err(QualifiedAdapterError::InvalidDigest {
                field: "candidate.installed_build_digest".into(),
                value: self.installed_build_digest.clone(),
            });
        }
        if let Some(ctx) = self.context_tokens
            && ctx <= 0
        {
            return Err(QualifiedAdapterError::InvalidInput(
                "candidate.context_tokens must be positive".into(),
            ));
        }
        let mut seen = BTreeSet::new();
        for effort in &self.efforts {
            if effort == super::select::DEFAULT_EFFORT {
                return Err(QualifiedAdapterError::InvalidInput(
                    "candidate.efforts cannot declare Default".into(),
                ));
            }
            if !seen.insert(effort.as_str()) {
                return Err(QualifiedAdapterError::InvalidInput(format!(
                    "duplicate effort `{effort}`"
                )));
            }
        }
        Ok(())
    }

    pub fn upstream_model_id(&self) -> String {
        qualified_adapter_upstream_id(&self.base_model, self.build_tier, &self.adapter_digest)
    }
}

/// Durable, content-addressed identity of an admitted opt-in qualified adapter route (AC1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QualifiedAdapterRouteRecord {
    pub schema_version: String,
    /// RFC 8785 (JCS) SHA-256 digest of this route identity record.
    pub route_digest: String,
    pub route_model_id: Id,
    pub display_name: String,
    pub base_route_model_id: Id,
    pub connection_id: Id,
    pub upstream_model_id: String,
    pub base_model: BaseModelBinding,
    pub adapter_id: String,
    pub adapter_digest: String,
    pub runtime_tag: String,
    pub backend: String,
    pub platform: String,
    pub build_tier: BuildQuantizationTier,
    pub installed_build_digest: String,
    pub d5_report_digest: String,
    pub serving_matrix_entry_id: String,
    pub serving_matrix_source: ServingMatrixSource,
    pub installed_build_qualification_digest: String,
    pub capability_witness_set_digest: String,
    /// Invariant: ALWAYS `true`. Qualified adapter routes are strictly opt-in named routes.
    pub opt_in_only: bool,
    pub admitted_by: ActorId,
    pub admitted_at_ms: i64,
}

impl QualifiedAdapterRouteRecord {
    pub fn compute_digest(&self) -> Result<String, QualifiedAdapterError> {
        let mut val = serde_json::to_value(self)
            .map_err(|e| QualifiedAdapterError::CanonicalizationFailed(e.to_string()))?;
        if let Value::Object(map) = &mut val {
            map.remove("routeDigest");
        }
        let hex = canonical_digest(&val)
            .map_err(|e| QualifiedAdapterError::CanonicalizationFailed(e.to_string()))?;
        Ok(format!("sha256:{hex}"))
    }

    pub fn verify_digest(&self) -> Result<(), QualifiedAdapterError> {
        if self.schema_version != QUALIFIED_ADAPTER_ROUTE_SCHEMA_VERSION {
            return Err(QualifiedAdapterError::UnsupportedSchemaVersion {
                expected: QUALIFIED_ADAPTER_ROUTE_SCHEMA_VERSION.to_owned(),
                found: self.schema_version.clone(),
            });
        }
        if !self.opt_in_only {
            return Err(QualifiedAdapterError::IntegrityViolation(
                "qualified adapter route record must have opt_in_only == true".into(),
            ));
        }
        self.base_model
            .validate()
            .map_err(|e| QualifiedAdapterError::IntegrityViolation(e.to_string()))?;
        if !self.serving_matrix_source.supports_tier(self.build_tier)
            || self.serving_matrix_source.expected_family() != self.base_model.family
        {
            return Err(QualifiedAdapterError::IntegrityViolation(
                "qualified adapter route family/tier violates serving matrix rules".into(),
            ));
        }
        let expected_upstream =
            qualified_adapter_upstream_id(&self.base_model, self.build_tier, &self.adapter_digest);
        if self.upstream_model_id != expected_upstream {
            return Err(QualifiedAdapterError::IntegrityViolation(format!(
                "upstream_model_id `{}` does not match canonical `{expected_upstream}`",
                self.upstream_model_id
            )));
        }
        for (field, digest) in [
            ("adapter_digest", self.adapter_digest.as_str()),
            (
                "installed_build_digest",
                self.installed_build_digest.as_str(),
            ),
            ("d5_report_digest", self.d5_report_digest.as_str()),
            (
                "installed_build_qualification_digest",
                self.installed_build_qualification_digest.as_str(),
            ),
            (
                "capability_witness_set_digest",
                self.capability_witness_set_digest.as_str(),
            ),
        ] {
            if !is_valid_digest_ref(digest) {
                return Err(QualifiedAdapterError::InvalidDigest {
                    field: field.into(),
                    value: digest.to_owned(),
                });
            }
        }
        let expected = self.compute_digest()?;
        if self.route_digest != expected {
            return Err(QualifiedAdapterError::IntegrityViolation(format!(
                "qualified adapter route digest mismatch: expected `{expected}`, found `{}`",
                self.route_digest
            )));
        }
        Ok(())
    }
}

/// Complete evidence inputs supplied when assessing or admitting an installed adapter candidate.
pub struct QualifiedAdapterEvidence<'a> {
    pub serving_matrix: Option<&'a ServingQualificationMatrix>,
    pub d5_report: Option<&'a SealedComparisonReport>,
    pub installed_build: Option<&'a InstalledBuildIdentity>,
    pub installed_build_receipt: Option<&'a InstalledBuildQualificationReceipt>,
    pub capability_witnesses: Option<&'a AdapterCapabilityWitnessSet>,
}

/// Pure assessment result for one installed adapter candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QualifiedAdapterAssessment {
    pub available: bool,
    pub reasons: Vec<AdapterUnavailabilityReason>,
    pub block_codes: Vec<&'static str>,
    pub record: Option<QualifiedAdapterRouteRecord>,
}

/// Sanitized refusal audit persisted whenever an unqualified adapter candidate is refused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QualifiedAdapterRefusalAudit {
    pub schema_version: String,
    pub route_model_id: Id,
    pub base_route_model_id: Id,
    pub adapter_digest: String,
    pub build_tier: BuildQuantizationTier,
    pub reasons: Vec<AdapterUnavailabilityReason>,
    pub block_codes: Vec<String>,
    pub audit_digest: Digest,
}

impl QualifiedAdapterRefusalAudit {
    pub fn build(
        candidate: &QualifiedAdapterRouteCandidate,
        reasons: Vec<AdapterUnavailabilityReason>,
        block_codes: Vec<&'static str>,
        redactor: &Redactor,
    ) -> Result<Self, QualifiedAdapterError> {
        let block_code_strings: Vec<String> =
            block_codes.into_iter().map(ToOwned::to_owned).collect();
        let payload = json!({
            "schemaVersion": ADAPTER_ROUTE_REFUSAL_SCHEMA_VERSION,
            "routeModelId": candidate.route_model_id,
            "baseRouteModelId": candidate.base_route_model_id,
            "adapterDigest": candidate.adapter_digest,
            "buildTier": candidate.build_tier,
            "reasons": reasons,
            "blockCodes": block_code_strings,
        });
        let canonical = jcs::canonicalize(&payload)
            .map_err(|e| QualifiedAdapterError::CanonicalizationFailed(e.to_string()))?;
        assert_redaction_clean(&canonical, redactor)
            .map_err(|_| QualifiedAdapterError::SecretDetected)?;
        let hex = sha256_hex(canonical.as_bytes());
        let audit_digest = Digest::try_from(hex)
            .map_err(|e| QualifiedAdapterError::IntegrityViolation(e.to_owned()))?;
        Ok(Self {
            schema_version: ADAPTER_ROUTE_REFUSAL_SCHEMA_VERSION.to_owned(),
            route_model_id: candidate.route_model_id.clone(),
            base_route_model_id: candidate.base_route_model_id.clone(),
            adapter_digest: candidate.adapter_digest.clone(),
            build_tier: candidate.build_tier,
            reasons,
            block_codes: block_code_strings,
            audit_digest,
        })
    }
}

/// Pure, deterministic evaluation of all four qualification gates + LocalFree & base route
/// invariants for one installed adapter candidate (AC1, AC2).
#[allow(clippy::too_many_arguments)]
pub fn assess_qualified_adapter_candidate(
    candidate: &QualifiedAdapterRouteCandidate,
    connection: Option<&StoredConnection>,
    base_model_row: Option<&StoredRouteModel>,
    evidence: &QualifiedAdapterEvidence<'_>,
    admitted_by: &ActorId,
    admitted_at_ms: i64,
    redactor: &Redactor,
) -> Result<QualifiedAdapterAssessment, QualifiedAdapterError> {
    candidate.validate()?;
    let candidate_json = jcs::canonicalize(
        &serde_json::to_value(candidate)
            .map_err(|e| QualifiedAdapterError::CanonicalizationFailed(e.to_string()))?,
    )
    .map_err(|e| QualifiedAdapterError::CanonicalizationFailed(e.to_string()))?;
    assert_redaction_clean(&candidate_json, redactor)
        .map_err(|_| QualifiedAdapterError::SecretDetected)?;

    let mut reasons = Vec::new();

    // 0. Base route and LocalFree connection prerequisites
    let is_embedded = connection.is_some_and(|c| c.profile == QUALIFIED_ADAPTER_EMBEDDED_PROFILE);
    if is_embedded && !is_valid_sha256_hex(candidate.route_model_id.as_str()) {
        return Err(QualifiedAdapterError::InvalidInput(
            "EmbeddedLocal qualified adapter route_model_id must be a 64-character lowercase hex digest"
                .into(),
        ));
    }
    let base_ok = base_model_row.is_some_and(|base| {
        base.id == candidate.base_route_model_id
            && !is_qualified_adapter_upstream(&base.upstream_model_id)
            && (!is_embedded
                || (base.endpoint_profile == QUALIFIED_ADAPTER_EMBEDDED_PROFILE
                    && base.connection_id.as_ref() == Some(&candidate.connection_id)))
    });
    if !base_ok {
        reasons.push(AdapterUnavailabilityReason::BaseRouteNotConfigured);
    }

    let local_free_ok = connection.is_some_and(|c| {
        c.id == candidate.connection_id && is_supported_local_adapter_connection(c)
    });
    if !local_free_ok {
        reasons.push(AdapterUnavailabilityReason::LocalFreeConnectionRequired);
    }

    // 1. Qwen 3.8 bf16-only gate + Serving qualification matrix (`SW-7394` / `SW-7293`)
    let expected_source = ServingMatrixSource::for_family(candidate.base_model.family);
    if candidate.base_model.family == BaseModelFamily::Qwen38Dense
        && candidate.build_tier != BuildQuantizationTier::Bf16
    {
        reasons.push(AdapterUnavailabilityReason::Qwen38NonBf16Unsupported {
            requested_tier: candidate.build_tier,
        });
    }

    let mut matched_matrix_entry_id: Option<String> = None;
    match evidence.serving_matrix {
        None => reasons.push(AdapterUnavailabilityReason::MissingServingMatrixEntry),
        Some(matrix) => match matrix.verify_digest() {
            Err(err) => reasons.push(AdapterUnavailabilityReason::ServingMatrixMismatch {
                detail: err.to_string(),
            }),
            Ok(()) => {
                match matrix.find_exact(
                    &candidate.runtime_tag,
                    &candidate.backend,
                    &candidate.platform,
                    candidate.build_tier,
                    &candidate.base_model,
                ) {
                    None => reasons.push(AdapterUnavailabilityReason::MissingServingMatrixEntry),
                    Some(entry) => {
                        if entry.source != expected_source {
                            reasons.push(AdapterUnavailabilityReason::ServingMatrixMismatch {
                                detail: format!(
                                    "entry `{}` uses matrix `{}` instead of expected `{}`",
                                    entry.entry_id,
                                    entry.source.as_str(),
                                    expected_source.as_str()
                                ),
                            });
                        } else if !entry.source.supports_tier(entry.build_tier) {
                            reasons.push(AdapterUnavailabilityReason::Qwen38NonBf16Unsupported {
                                requested_tier: entry.build_tier,
                            });
                        } else if !entry.qualified {
                            reasons.push(
                                AdapterUnavailabilityReason::ServingMatrixEntryUnqualified {
                                    entry_id: entry.entry_id.clone(),
                                },
                            );
                        } else {
                            matched_matrix_entry_id = Some(entry.entry_id.clone());
                        }
                    }
                }
            }
        },
    }

    // 2. Accepted DW-477 (D5) qualifying sealed-comparison evidence for this exact offered build
    let mut verified_d5_digest: Option<String> = None;
    match evidence.d5_report {
        None => reasons.push(AdapterUnavailabilityReason::MissingD5SealedComparison),
        Some(report) => match report.verify_digest() {
            Err(err) => reasons.push(AdapterUnavailabilityReason::D5ReportIntegrityFailed {
                detail: err.to_string(),
            }),
            Ok(()) => {
                let mut report_ok = true;
                if report.schema_version != SEALED_COMPARISON_REPORT_SCHEMA_VERSION {
                    reasons.push(AdapterUnavailabilityReason::D5ReportIntegrityFailed {
                        detail: format!(
                            "unsupported schema_version `{}` (expected `{SEALED_COMPARISON_REPORT_SCHEMA_VERSION}`)",
                            report.schema_version
                        ),
                    });
                    report_ok = false;
                }
                if !is_valid_digest_ref(&report.preregistration_digest) {
                    reasons.push(AdapterUnavailabilityReason::D5ReportIntegrityFailed {
                        detail: format!(
                            "invalid preregistration_digest `{}`",
                            report.preregistration_digest
                        ),
                    });
                    report_ok = false;
                }
                if let Err(err) = report.bindings.validate() {
                    reasons.push(AdapterUnavailabilityReason::D5ReportIntegrityFailed {
                        detail: format!("invalid bindings: {err}"),
                    });
                    report_ok = false;
                }
                if let Err(err) = report.thresholds.validate() {
                    reasons.push(AdapterUnavailabilityReason::D5ReportIntegrityFailed {
                        detail: format!("invalid thresholds: {err}"),
                    });
                    report_ok = false;
                }
                if let Err(err) = report.efficiency_gate.validate() {
                    reasons.push(AdapterUnavailabilityReason::D5ReportIntegrityFailed {
                        detail: format!("invalid efficiency_gate: {err}"),
                    });
                    report_ok = false;
                }
                if let Err(err) = report.parity_gate.validate() {
                    reasons.push(AdapterUnavailabilityReason::D5ReportIntegrityFailed {
                        detail: format!("invalid parity_gate: {err}"),
                    });
                    report_ok = false;
                }
                if report.decision != QualificationDecision::Qualified {
                    reasons.push(AdapterUnavailabilityReason::D5NotQualified {
                        decision: report.decision,
                    });
                    report_ok = false;
                } else {
                    if !report.failed_gates.is_empty() {
                        reasons.push(AdapterUnavailabilityReason::D5ReportIntegrityFailed {
                            detail: format!(
                                "qualified report cannot carry {} failed_gates",
                                report.failed_gates.len()
                            ),
                        });
                        report_ok = false;
                    }
                    if report.qualification_path.is_none() {
                        reasons.push(AdapterUnavailabilityReason::D5ReportIntegrityFailed {
                            detail: "qualified report is missing qualification_path".into(),
                        });
                        report_ok = false;
                    }
                }
                if report.bindings.base_model != candidate.base_model {
                    reasons.push(AdapterUnavailabilityReason::D5BindingMismatch {
                        field: "bindings.base_model".into(),
                    });
                    report_ok = false;
                }
                if report.bindings.adapter.adapter_id != candidate.adapter_id {
                    reasons.push(AdapterUnavailabilityReason::D5BindingMismatch {
                        field: "bindings.adapter.adapter_id".into(),
                    });
                    report_ok = false;
                }
                if report.bindings.adapter.adapter_digest != candidate.adapter_digest {
                    reasons.push(AdapterUnavailabilityReason::D5BindingMismatch {
                        field: "bindings.adapter.adapter_digest".into(),
                    });
                    report_ok = false;
                }
                let expected_offered_build = RuntimeBuildBinding {
                    quantization_tier: candidate.build_tier,
                    runtime_tag: candidate.runtime_tag.clone(),
                    backend: candidate.backend.clone(),
                    externally_merged: false,
                };
                if report.bindings.offered_build != expected_offered_build {
                    reasons.push(AdapterUnavailabilityReason::D5BindingMismatch {
                        field: "bindings.offered_build".into(),
                    });
                    report_ok = false;
                }
                if report.bindings.requires_build_parity() && !d5_build_parity_is_valid(report) {
                    reasons.push(AdapterUnavailabilityReason::D5BuildParityMissingOrFailed);
                    report_ok = false;
                }
                if report_ok {
                    verified_d5_digest = Some(report.report_digest.clone());
                }
            }
        },
    }

    // 3. Live installed-build identity & accepted DW-472 exact installed-build qualification receipt
    match evidence.installed_build {
        None => reasons.push(AdapterUnavailabilityReason::InstalledBuildMismatch {
            field: "live_installed_build".into(),
        }),
        Some(live_build) => {
            reasons.extend(live_build.mismatch_reasons(
                &candidate.installed_build_digest,
                &candidate.platform,
                &candidate.runtime_tag,
                &candidate.backend,
            ));
        }
    }
    let mut verified_build_qual_digest: Option<String> = None;
    match evidence.installed_build_receipt {
        None => reasons.push(AdapterUnavailabilityReason::MissingInstalledBuildQualification),
        Some(receipt) => match receipt.verify_digest() {
            Err(_) => reasons.push(AdapterUnavailabilityReason::InstalledBuildMismatch {
                field: "receipt_digest".into(),
            }),
            Ok(()) => {
                let mut receipt_ok = true;
                if !receipt.accepted {
                    reasons
                        .push(AdapterUnavailabilityReason::InstalledBuildQualificationNotAccepted);
                    receipt_ok = false;
                }
                if receipt.installed_build_digest != candidate.installed_build_digest {
                    reasons.push(AdapterUnavailabilityReason::InstalledBuildMismatch {
                        field: "installed_build_digest".into(),
                    });
                    receipt_ok = false;
                }
                if receipt.platform != candidate.platform {
                    reasons.push(AdapterUnavailabilityReason::InstalledBuildMismatch {
                        field: "platform".into(),
                    });
                    receipt_ok = false;
                }
                if receipt.runtime_tag != candidate.runtime_tag {
                    reasons.push(AdapterUnavailabilityReason::InstalledBuildMismatch {
                        field: "runtime_tag".into(),
                    });
                    receipt_ok = false;
                }
                if receipt.backend != candidate.backend {
                    reasons.push(AdapterUnavailabilityReason::InstalledBuildMismatch {
                        field: "backend".into(),
                    });
                    receipt_ok = false;
                }
                if receipt_ok {
                    verified_build_qual_digest = Some(receipt.receipt_digest.clone());
                }
            }
        },
    }

    // 4. Complete DevWorks capability witnesses for that exact installed configuration
    let mut verified_witness_digest: Option<String> = None;
    match evidence.capability_witnesses {
        None => reasons.push(AdapterUnavailabilityReason::MissingCapabilityWitnesses),
        Some(witnesses) => match witnesses.verify_digest() {
            Err(_) => reasons.push(AdapterUnavailabilityReason::CapabilityWitnessMismatch {
                field: "witness_set_digest".into(),
            }),
            Ok(()) => {
                let mut witness_ok = true;
                if witnesses.installed_build_digest != candidate.installed_build_digest {
                    reasons.push(AdapterUnavailabilityReason::CapabilityWitnessMismatch {
                        field: "installed_build_digest".into(),
                    });
                    witness_ok = false;
                }
                if witnesses.platform != candidate.platform {
                    reasons.push(AdapterUnavailabilityReason::CapabilityWitnessMismatch {
                        field: "platform".into(),
                    });
                    witness_ok = false;
                }
                if witnesses.runtime_tag != candidate.runtime_tag {
                    reasons.push(AdapterUnavailabilityReason::CapabilityWitnessMismatch {
                        field: "runtime_tag".into(),
                    });
                    witness_ok = false;
                }
                if witnesses.backend != candidate.backend {
                    reasons.push(AdapterUnavailabilityReason::CapabilityWitnessMismatch {
                        field: "backend".into(),
                    });
                    witness_ok = false;
                }
                if witnesses.build_tier != candidate.build_tier {
                    reasons.push(AdapterUnavailabilityReason::CapabilityWitnessMismatch {
                        field: "build_tier".into(),
                    });
                    witness_ok = false;
                }
                if witnesses.base_model != candidate.base_model {
                    reasons.push(AdapterUnavailabilityReason::CapabilityWitnessMismatch {
                        field: "base_model".into(),
                    });
                    witness_ok = false;
                }
                if witnesses.adapter_digest != candidate.adapter_digest {
                    reasons.push(AdapterUnavailabilityReason::CapabilityWitnessMismatch {
                        field: "adapter_digest".into(),
                    });
                    witness_ok = false;
                }
                for failed_cap in witnesses.failed_capabilities() {
                    reasons.push(AdapterUnavailabilityReason::CapabilityWitnessFailed {
                        capability: failed_cap,
                    });
                    witness_ok = false;
                }
                if witness_ok {
                    verified_witness_digest = Some(witnesses.witness_set_digest.clone());
                }
            }
        },
    }

    let block_codes = dedup_block_codes(&reasons);
    if !reasons.is_empty() {
        return Ok(QualifiedAdapterAssessment {
            available: false,
            reasons,
            block_codes,
            record: None,
        });
    }

    let mut record = QualifiedAdapterRouteRecord {
        schema_version: QUALIFIED_ADAPTER_ROUTE_SCHEMA_VERSION.to_owned(),
        route_digest: String::new(),
        route_model_id: candidate.route_model_id.clone(),
        display_name: candidate.display_name.clone(),
        base_route_model_id: candidate.base_route_model_id.clone(),
        connection_id: candidate.connection_id.clone(),
        upstream_model_id: candidate.upstream_model_id(),
        base_model: candidate.base_model.clone(),
        adapter_id: candidate.adapter_id.clone(),
        adapter_digest: candidate.adapter_digest.clone(),
        runtime_tag: candidate.runtime_tag.clone(),
        backend: candidate.backend.clone(),
        platform: candidate.platform.clone(),
        build_tier: candidate.build_tier,
        installed_build_digest: candidate.installed_build_digest.clone(),
        d5_report_digest: verified_d5_digest.expect("verified above"),
        serving_matrix_entry_id: matched_matrix_entry_id.expect("verified above"),
        serving_matrix_source: expected_source,
        installed_build_qualification_digest: verified_build_qual_digest.expect("verified above"),
        capability_witness_set_digest: verified_witness_digest.expect("verified above"),
        opt_in_only: true,
        admitted_by: admitted_by.clone(),
        admitted_at_ms,
    };
    record.route_digest = record.compute_digest()?;
    record.verify_digest()?;

    Ok(QualifiedAdapterAssessment {
        available: true,
        reasons: Vec::new(),
        block_codes: Vec::new(),
        record: Some(record),
    })
}

fn d5_build_parity_is_valid(report: &SealedComparisonReport) -> bool {
    let bp = &report.build_parity;
    if !bp.parity_required
        || !bp.parity_present
        || !bp.parity_passed
        || !bp.failure_reasons.is_empty()
    {
        return false;
    }
    let Some(ev) = &bp.evidence else {
        return false;
    };
    if ev.validate().is_err() {
        return false;
    }
    if ev.offered_build != report.bindings.offered_build
        || ev.offered_build.externally_merged
        || ev.evaluated_build != report.bindings.evaluated_build
        || ev.base_model != report.bindings.base_model
        || ev.adapter_digest != report.bindings.adapter.adapter_digest
        || ev.harness_revision != report.bindings.harness_revision
        || ev.grader_digest != report.bindings.grader_digest
    {
        return false;
    }
    let gate = &report.parity_gate;
    if ev.sample_count < gate.min_parity_samples
        || ev.measured_pass_rate_delta > gate.max_pass_rate_delta
        || ev.measured_output_divergence > gate.max_output_divergence
    {
        return false;
    }
    if let Some(max_logit) = gate.max_logit_delta
        && !ev
            .measured_max_logit_delta
            .is_some_and(|measured| measured <= max_logit)
    {
        return false;
    }
    true
}

fn dedup_block_codes(reasons: &[AdapterUnavailabilityReason]) -> Vec<&'static str> {
    let mut codes: Vec<&'static str> = reasons.iter().map(|r| r.block_code()).collect();
    codes.sort_unstable();
    codes.dedup();
    codes
}

// ---------------------------------------------------------------------------
// Durable router persistence, authority, lookup, revocation & reload checks
// ---------------------------------------------------------------------------

/// Current durable status of a qualified adapter route loaded from `history`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoredQualifiedAdapterState {
    Active {
        revision: i64,
        record: QualifiedAdapterRouteRecord,
    },
    Revoked {
        revision: i64,
        reason: String,
    },
    Missing,
    Corrupt(String),
}

fn require_owner_authority(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
) -> Result<(), QualifiedAdapterError> {
    if &tx.store().store_id != ctx.store_id()
        || tx.store().restore_epoch != ctx.restore_epoch().get()
    {
        return Err(QualifiedAdapterError::PermissionDenied(
            "caller context store_id or restore_epoch does not match active store".into(),
        ));
    }
    if tx.actors().actor_kind(ctx.principal())? != Some(ctx.principal_kind()) {
        return Err(QualifiedAdapterError::PermissionDenied(
            "caller principal is not registered with declared kind".into(),
        ));
    }
    match ctx.principal_kind() {
        PrincipalKind::Human | PrincipalKind::Host => Ok(()),
        other => Err(QualifiedAdapterError::PermissionDenied(format!(
            "principal kind `{}` cannot admit or revoke qualified adapter routes",
            other.as_str()
        ))),
    }
}

/// Evaluate an installed adapter configuration against live router storage without mutating state.
pub fn evaluate_installed_adapter_offer(
    snapshot: &dyn ReadSnapshot,
    candidate: &QualifiedAdapterRouteCandidate,
    evidence: &QualifiedAdapterEvidence<'_>,
    actor: &ActorId,
    redactor: &Redactor,
) -> Result<QualifiedAdapterAssessment, QualifiedAdapterError> {
    let connection = snapshot.router().connection(&candidate.connection_id)?;
    let base_row = snapshot
        .router()
        .route_model(&candidate.base_route_model_id)?;
    assess_qualified_adapter_candidate(
        candidate,
        connection.as_ref(),
        base_row.as_ref(),
        evidence,
        actor,
        snapshot.stamp().now_ms,
        redactor,
    )
}

/// Admit a qualified exact adapter as an opt-in named route in the existing router (AC1, AC2).
///
/// - Requires `Human` or `Host` principal authority.
/// - Runs all four qualification gates + `LocalFree` connection + base route preservation checks.
/// - On failure: records a sanitized refusal audit event in `history`, makes NO catalog mutation,
///   and returns `Err(QualifiedAdapterError::Unavailable { .. })`.
/// - On success: persists the durable `QualifiedAdapterRouteRecord` in `history` and registers
///   the opt-in named route row in `router_models` without modifying any tier membership or
///   existing session pin.
pub fn admit_qualified_adapter_route(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    candidate: &QualifiedAdapterRouteCandidate,
    evidence: &QualifiedAdapterEvidence<'_>,
    redactor: &Redactor,
) -> Result<QualifiedAdapterRouteRecord, QualifiedAdapterError> {
    require_owner_authority(tx, ctx)?;
    candidate.validate()?;

    let connection = tx.router().connection(&candidate.connection_id)?;
    let base_row = tx.router().route_model(&candidate.base_route_model_id)?;
    let now = tx.now_ms();

    let assessment = assess_qualified_adapter_candidate(
        candidate,
        connection.as_ref(),
        base_row.as_ref(),
        evidence,
        ctx.principal(),
        now,
        redactor,
    )?;

    if !assessment.available {
        let audit = QualifiedAdapterRefusalAudit::build(
            candidate,
            assessment.reasons.clone(),
            assessment.block_codes.clone(),
            redactor,
        )?;
        let next_rev = latest_aggregate_revision(
            tx.history(),
            QUALIFIED_ADAPTER_REFUSAL_AGGREGATE,
            candidate.route_model_id.as_str(),
        )? + 1;
        let event_id = EventId(tx.new_id(IdKind::Event));
        tx.history().append(NewEvent {
            id: event_id,
            actor: ctx.principal().clone(),
            project_id: None,
            root_id: None,
            operation_id: None,
            aggregate_kind: QUALIFIED_ADAPTER_REFUSAL_AGGREGATE.into(),
            aggregate_id: candidate.route_model_id.as_str().to_owned(),
            aggregate_revision: next_rev,
            kind: QUALIFIED_ADAPTER_REFUSED_EVENT.into(),
            payload: serde_json::to_value(&audit)
                .map_err(|e| QualifiedAdapterError::CanonicalizationFailed(e.to_string()))?,
        })?;
        return Err(QualifiedAdapterError::Unavailable {
            reasons: assessment.reasons,
            block_codes: assessment.block_codes,
            audit_digest: Some(audit.audit_digest),
        });
    }

    let record = assessment
        .record
        .expect("available assessment carries verified record");

    // Refuse colliding with a non-adapter catalog model or a decision model.
    if tx
        .router()
        .decision_model(&record.route_model_id)?
        .is_some()
    {
        return Err(QualifiedAdapterError::InvalidInput(format!(
            "route_model_id `{}` collides with a SystemOne decision model",
            record.route_model_id.as_str()
        )));
    }
    let existing = tx.router().route_model(&record.route_model_id)?;
    if let Some(ref row) = existing
        && !is_qualified_adapter_upstream(&row.upstream_model_id)
    {
        return Err(QualifiedAdapterError::InvalidInput(format!(
            "route_model_id `{}` already belongs to a non-adapter catalog model",
            record.route_model_id.as_str()
        )));
    }

    let position = match &existing {
        Some(row) => row.position,
        None => super::all_models(tx.router())?
            .iter()
            .map(|m| m.position)
            .max()
            .unwrap_or(0)
            .saturating_add(10),
    };
    let endpoint_profile = connection
        .as_ref()
        .map(|c| c.profile.clone())
        .unwrap_or_else(|| QUALIFIED_ADAPTER_ENDPOINT_PROFILE.to_owned());
    let efforts =
        if candidate.efforts.is_empty() && endpoint_profile == QUALIFIED_ADAPTER_EMBEDDED_PROFILE {
            base_row
                .as_ref()
                .map(|b| b.efforts.clone())
                .unwrap_or_default()
        } else {
            candidate.efforts.clone()
        };
    let catalog_row = StoredRouteModel {
        id: record.route_model_id.clone(),
        display_name: record.display_name.clone(),
        endpoint_profile,
        upstream_model_id: record.upstream_model_id.clone(),
        enabled: true,
        efforts,
        // Qualified capability witnesses proved tools & image input on this exact configuration.
        image_input: true,
        tools: true,
        context_tokens: candidate
            .context_tokens
            .or_else(|| base_row.as_ref().and_then(|b| b.context_tokens)),
        connection_id: Some(record.connection_id.clone()),
        position,
        revision: existing.as_ref().map_or(1, |row| row.revision),
        updated_at_ms: now,
    };
    tx.router()
        .put_route_model(&catalog_row, existing.as_ref().map(|row| row.revision))?;
    tx.router().clear_cooldown(&record.route_model_id)?;

    let next_rev = latest_aggregate_revision(
        tx.history(),
        QUALIFIED_ADAPTER_AGGREGATE,
        record.route_model_id.as_str(),
    )? + 1;
    let event_id = EventId(tx.new_id(IdKind::Event));
    tx.history().append(NewEvent {
        id: event_id,
        actor: ctx.principal().clone(),
        project_id: None,
        root_id: None,
        operation_id: None,
        aggregate_kind: QUALIFIED_ADAPTER_AGGREGATE.into(),
        aggregate_id: record.route_model_id.as_str().to_owned(),
        aggregate_revision: next_rev,
        kind: QUALIFIED_ADAPTER_ADMITTED_EVENT.into(),
        payload: json!({
            "record": record,
            "comparisonExclusions": evidence.d5_report.map(|report| report.paired_cases.iter().map(|case| (&case.case_identity, &case.lineage_id)).collect::<Vec<_>>()),
        }),
    })?;

    Ok(record)
}

/// Revoke/disable a previously admitted qualified adapter route without disturbing the base route.
pub fn revoke_qualified_adapter_route(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    route_model_id: &Id,
    reason: &str,
    redactor: &Redactor,
) -> Result<(), QualifiedAdapterError> {
    require_owner_authority(tx, ctx)?;
    validate_bounded_str("revocation.reason", reason, MAX_DETAIL_BYTES)?;
    assert_redaction_clean(reason, redactor).map_err(|_| QualifiedAdapterError::SecretDetected)?;

    if let Some(mut row) = tx.router().route_model(route_model_id)? {
        if !is_qualified_adapter_upstream(&row.upstream_model_id) {
            return Err(QualifiedAdapterError::InvalidInput(format!(
                "model `{}` is not a qualified adapter route",
                route_model_id.as_str()
            )));
        }
        let expected_rev = row.revision;
        row.enabled = false;
        row.updated_at_ms = tx.now_ms();
        tx.router().put_route_model(&row, Some(expected_rev))?;
    }

    let next_rev = latest_aggregate_revision(
        tx.history(),
        QUALIFIED_ADAPTER_AGGREGATE,
        route_model_id.as_str(),
    )? + 1;
    let revoked_at_ms = tx.now_ms();
    let event_id = EventId(tx.new_id(IdKind::Event));
    tx.history().append(NewEvent {
        id: event_id,
        actor: ctx.principal().clone(),
        project_id: None,
        root_id: None,
        operation_id: None,
        aggregate_kind: QUALIFIED_ADAPTER_AGGREGATE.into(),
        aggregate_id: route_model_id.as_str().to_owned(),
        aggregate_revision: next_rev,
        kind: QUALIFIED_ADAPTER_REVOKED_EVENT.into(),
        payload: json!({
            "routeModelId": route_model_id.as_str(),
            "reason": reason,
            "revokedAtMs": revoked_at_ms,
        }),
    })?;
    Ok(())
}

/// Comparison-only lineage evidence retained at admission. Earlier admissions
/// remain routable; an experiment requires the original D5 case exclusions.
pub fn adapter_comparison_exclusions(
    tx: &mut dyn WriteTransaction,
    record: &QualifiedAdapterRouteRecord,
) -> Result<Vec<(Digest, Id)>, StorageError> {
    let event = latest_adapter_event(tx.history(), &record.route_model_id)?
        .ok_or(StorageError::ScopeDenied)?;
    if event.kind != QUALIFIED_ADAPTER_ADMITTED_EVENT
        || event.payload["record"]["routeDigest"] != record.route_digest
    {
        return Err(StorageError::ScopeDenied);
    }
    if let Some(cases) = event.payload.get("comparisonExclusions") {
        return serde_json::from_value(cases.clone()).map_err(|_| {
            StorageError::InvalidRecord("Invalid adapter comparison lineage evidence".into())
        });
    }
    let report = crate::services::evals::sealed_comparison::load_unique_sealed_report(
        tx.evals(),
        &record.d5_report_digest,
    )?;
    if report.bindings.base_model != record.base_model
        || report.bindings.adapter.adapter_digest != record.adapter_digest
        || report.bindings.offered_build.quantization_tier != record.build_tier
        || report.bindings.offered_build.runtime_tag != record.runtime_tag
        || report.bindings.offered_build.backend != record.backend
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(report
        .paired_cases
        .into_iter()
        .map(|case| (case.case_identity, case.lineage_id))
        .collect())
}

fn latest_adapter_event(
    history: &dyn HistoryRead,
    route_model_id: &Id,
) -> Result<Option<crate::ports::storage::EventRecord>, StorageError> {
    let filter = EventFilter::Aggregate {
        kind: QUALIFIED_ADAPTER_AGGREGATE.to_owned(),
        id: route_model_id.as_str().to_owned(),
    };
    let mut after = 0;
    let mut latest = None;
    loop {
        let page = history.page(&filter, after, MAX_PAGE)?;
        if let Some(last) = page.events.last() {
            latest = Some(last.clone());
        }
        if !page.has_more {
            break;
        }
        after = page.next_after;
    }
    Ok(latest)
}

/// Load the latest durable state of a qualified adapter route from `history`.
pub fn load_qualified_adapter_state(
    history: &dyn HistoryRead,
    route_model_id: &Id,
) -> Result<StoredQualifiedAdapterState, StorageError> {
    let latest = latest_adapter_event(history, route_model_id)?;
    let Some(event) = latest else {
        return Ok(StoredQualifiedAdapterState::Missing);
    };
    match event.kind.as_str() {
        QUALIFIED_ADAPTER_ADMITTED_EVENT => {
            let record: QualifiedAdapterRouteRecord =
                match serde_json::from_value(event.payload["record"].clone()) {
                    Ok(rec) => rec,
                    Err(e) => {
                        return Ok(StoredQualifiedAdapterState::Corrupt(format!(
                            "corrupt qualified adapter record: {e}"
                        )));
                    }
                };
            if &record.route_model_id != route_model_id {
                return Ok(StoredQualifiedAdapterState::Corrupt(
                    "qualified adapter record route_model_id mismatch".into(),
                ));
            }
            if let Err(err) = record.verify_digest() {
                return Ok(StoredQualifiedAdapterState::Corrupt(err.to_string()));
            }
            Ok(StoredQualifiedAdapterState::Active {
                revision: event.aggregate_revision,
                record,
            })
        }
        QUALIFIED_ADAPTER_REVOKED_EVENT => {
            let reason = event.payload["reason"]
                .as_str()
                .unwrap_or("revoked")
                .to_owned();
            Ok(StoredQualifiedAdapterState::Revoked {
                revision: event.aggregate_revision,
                reason,
            })
        }
        other => Ok(StoredQualifiedAdapterState::Corrupt(format!(
            "unexpected qualified adapter event kind `{other}`"
        ))),
    }
}

/// Load the active verified [`QualifiedAdapterRouteRecord`] if present and intact.
pub fn load_active_qualified_adapter_route(
    history: &dyn HistoryRead,
    route_model_id: &Id,
) -> Result<Option<QualifiedAdapterRouteRecord>, StorageError> {
    match load_qualified_adapter_state(history, route_model_id)? {
        StoredQualifiedAdapterState::Active { record, .. } => Ok(Some(record)),
        _ => Ok(None),
    }
}

/// Verify that a catalog row pointing to a qualified adapter still satisfies all durable router
/// admission, integrity, and `LocalFree` connection invariants. Returns `Ok(())` when eligible or
/// `Err(block_code)` when unavailable (fail-closed).
pub fn verify_catalog_adapter_eligibility(
    model: &StoredRouteModel,
    connection: Option<&StoredConnection>,
    history: &dyn HistoryRead,
) -> Result<Option<QualifiedAdapterRouteRecord>, &'static str> {
    if !is_qualified_adapter_upstream(&model.upstream_model_id) {
        return Ok(None);
    }
    let state =
        load_qualified_adapter_state(history, &model.id).map_err(|_| ADAPTER_ROUTE_UNVERIFIED)?;
    let record = match state {
        StoredQualifiedAdapterState::Active { record, .. } => record,
        StoredQualifiedAdapterState::Revoked { .. } => return Err(ADAPTER_ROUTE_DISABLED),
        StoredQualifiedAdapterState::Missing | StoredQualifiedAdapterState::Corrupt(_) => {
            return Err(ADAPTER_ROUTE_UNVERIFIED);
        }
    };
    let Some(conn) = connection else {
        return Err(ADAPTER_REQUIRES_LOCAL_FREE_CONNECTION);
    };
    if conn.id != record.connection_id || !is_supported_local_adapter_connection(conn) {
        return Err(ADAPTER_REQUIRES_LOCAL_FREE_CONNECTION);
    }
    if record.upstream_model_id != model.upstream_model_id
        || model.connection_id.as_ref() != Some(&record.connection_id)
        || model.endpoint_profile != conn.profile
    {
        return Err(ADAPTER_ROUTE_UNVERIFIED);
    }
    Ok(Some(record))
}

/// Fail-closed re-verification executed when reloading an evicted adapter or restoring after
/// process restart (AC3). Verifies durable qualification admission, `LocalFree` connection, exact
/// live installed-build identity (`DW-472`), exact observed adapter artifact digest, and exact
/// observed base `config.json` SHA-256.
pub fn reverify_qualified_adapter_for_reload(
    history: &dyn HistoryRead,
    router: &dyn RouterRead,
    route_model_id: &Id,
    observed_adapter_digest: &str,
    observed_base_config_sha256: &str,
    live_installed_build: &InstalledBuildIdentity,
) -> Result<QualifiedAdapterRouteRecord, QualifiedAdapterError> {
    let Some(model) = router.route_model(route_model_id)? else {
        return Err(QualifiedAdapterError::Unavailable {
            reasons: vec![AdapterUnavailabilityReason::AdapterRouteDisabledOrRevoked],
            block_codes: vec![ADAPTER_ROUTE_DISABLED],
            audit_digest: None,
        });
    };
    if !model.enabled || !is_qualified_adapter_upstream(&model.upstream_model_id) {
        return Err(QualifiedAdapterError::Unavailable {
            reasons: vec![AdapterUnavailabilityReason::AdapterRouteDisabledOrRevoked],
            block_codes: vec![ADAPTER_ROUTE_DISABLED],
            audit_digest: None,
        });
    }
    let conn = model
        .connection_id
        .as_ref()
        .map(|id| router.connection(id))
        .transpose()?
        .flatten();
    let record = match verify_catalog_adapter_eligibility(&model, conn.as_ref(), history) {
        Ok(Some(record)) => record,
        Ok(None) => {
            return Err(QualifiedAdapterError::Unavailable {
                reasons: vec![AdapterUnavailabilityReason::AdapterRouteDisabledOrRevoked],
                block_codes: vec![ADAPTER_ROUTE_DISABLED],
                audit_digest: None,
            });
        }
        Err(code) => {
            let reason = match code {
                ADAPTER_REQUIRES_LOCAL_FREE_CONNECTION => {
                    AdapterUnavailabilityReason::LocalFreeConnectionRequired
                }
                _ => AdapterUnavailabilityReason::AdapterRouteDisabledOrRevoked,
            };
            return Err(QualifiedAdapterError::Unavailable {
                reasons: vec![reason],
                block_codes: vec![code],
                audit_digest: None,
            });
        }
    };

    // Re-check base route still exists and is intact (and for EmbeddedLocal, that the underlying
    // local snapshot registration is still enabled and ready).
    let base_row = router.route_model(&record.base_route_model_id)?;
    let base_intact = base_row.as_ref().is_some_and(|base| {
        !is_qualified_adapter_upstream(&base.upstream_model_id)
            && (model.endpoint_profile != QUALIFIED_ADAPTER_EMBEDDED_PROFILE
                || (base.endpoint_profile == QUALIFIED_ADAPTER_EMBEDDED_PROFILE
                    && base.connection_id.as_ref() == Some(&record.connection_id)))
    });
    if !base_intact {
        return Err(QualifiedAdapterError::Unavailable {
            reasons: vec![AdapterUnavailabilityReason::BaseRouteNotConfigured],
            block_codes: vec![ADAPTER_BASE_ROUTE_MISSING],
            audit_digest: None,
        });
    }
    if model.endpoint_profile == QUALIFIED_ADAPTER_EMBEDDED_PROFILE {
        let snapshot_ready = router.local_snapshots()?.into_iter().any(|snap| {
            snap.identity == record.base_route_model_id.as_str()
                && snap.enabled
                && snap.state == crate::ports::storage::LocalSnapshotState::Ready
        });
        if !snapshot_ready {
            return Err(QualifiedAdapterError::Unavailable {
                reasons: vec![AdapterUnavailabilityReason::BaseRouteNotConfigured],
                block_codes: vec![ADAPTER_BASE_ROUTE_MISSING],
                audit_digest: None,
            });
        }
    }

    // Re-verify live installed-build identity (DW-472), base config SHA-256, and adapter digest.
    let mut failure_reasons = live_installed_build.mismatch_reasons(
        &record.installed_build_digest,
        &record.platform,
        &record.runtime_tag,
        &record.backend,
    );
    if !is_valid_sha256_hex(observed_base_config_sha256)
        || observed_base_config_sha256 != record.base_model.config_sha256
    {
        failure_reasons.push(AdapterUnavailabilityReason::BaseConfigTampered {
            expected: record.base_model.config_sha256.clone(),
            actual: observed_base_config_sha256.to_owned(),
        });
    }
    if !is_valid_digest_ref(observed_adapter_digest)
        || observed_adapter_digest != record.adapter_digest
    {
        failure_reasons.push(AdapterUnavailabilityReason::AdapterArtifactTampered {
            expected: record.adapter_digest.clone(),
            actual: observed_adapter_digest.to_owned(),
        });
    }
    if !failure_reasons.is_empty() {
        let codes = dedup_block_codes(&failure_reasons);
        return Err(QualifiedAdapterError::Unavailable {
            reasons: failure_reasons,
            block_codes: codes,
            audit_digest: None,
        });
    }

    Ok(record)
}

fn latest_aggregate_revision(
    history: &dyn HistoryRead,
    kind: &str,
    id: &str,
) -> Result<i64, StorageError> {
    let filter = EventFilter::Aggregate {
        kind: kind.to_owned(),
        id: id.to_owned(),
    };
    let mut after = 0;
    let mut rev = 0;
    loop {
        let page = history.page(&filter, after, MAX_PAGE)?;
        if let Some(last) = page.events.last() {
            rev = last.aggregate_revision;
        }
        if !page.has_more {
            return Ok(rev);
        }
        after = page.next_after;
    }
}

fn validate_bounded_str(
    field: &str,
    value: &str,
    max_bytes: usize,
) -> Result<(), QualifiedAdapterError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(QualifiedAdapterError::InvalidInput(format!(
            "field `{field}` cannot be empty"
        )));
    }
    if value.len() > max_bytes {
        return Err(QualifiedAdapterError::InvalidInput(format!(
            "field `{field}` exceeds maximum of {max_bytes} bytes"
        )));
    }
    if value.chars().any(char::is_control) {
        return Err(QualifiedAdapterError::InvalidInput(format!(
            "field `{field}` cannot contain control characters"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ProjectId;
    use crate::services::evals::sealed_comparison::{
        AdapterBinding, ArmCaseObservation, ArmExecutionSpec, BuildParityEvidence,
        BuildParityGateSpec, ComparisonArmKind, DatasetSplit, EfficiencyGateSpec,
        EfficiencyMetricKind, FrozenArmConfig, PreregisteredThresholds, SealedAttemptObservation,
        SealedAttemptOutcome, SealedCaseSpec, SealedComparisonBindings,
        SealedComparisonPreregistration, ThinkingMode, WorkflowKind, evaluate_sealed_comparison,
    };
    use crate::services::evals::training_pilot::{
        QWEN4_OFFICIAL_BASE_CONFIG_SHA256, QWEN4_OFFICIAL_BASE_REPO, QWEN4_OFFICIAL_BASE_REVISION,
        QWEN38_OFFICIAL_BASE_CONFIG_SHA256, QWEN38_OFFICIAL_BASE_REPO,
        QWEN38_OFFICIAL_BASE_REVISION,
    };

    fn id(s: &str) -> Id {
        Id::new(s).unwrap()
    }

    fn digest_ref(ch: char) -> String {
        format!("sha256:{}", ch.to_string().repeat(64))
    }

    fn qwen4_base() -> BaseModelBinding {
        BaseModelBinding {
            family: BaseModelFamily::Qwen4Moe,
            repo_id: QWEN4_OFFICIAL_BASE_REPO.into(),
            revision: QWEN4_OFFICIAL_BASE_REVISION.into(),
            config_sha256: QWEN4_OFFICIAL_BASE_CONFIG_SHA256.into(),
        }
    }

    fn qwen38_base() -> BaseModelBinding {
        BaseModelBinding {
            family: BaseModelFamily::Qwen38Dense,
            repo_id: QWEN38_OFFICIAL_BASE_REPO.into(),
            revision: QWEN38_OFFICIAL_BASE_REVISION.into(),
            config_sha256: QWEN38_OFFICIAL_BASE_CONFIG_SHA256.into(),
        }
    }

    fn local_free_connection() -> StoredConnection {
        StoredConnection {
            id: id("local-qwen-conn"),
            name: "Local Native Qwen".into(),
            profile: QUALIFIED_ADAPTER_ENDPOINT_PROFILE.into(),
            endpoint: "http://127.0.0.1:18080/v1".into(),
            enabled: true,
            local_free: true,
            open_router: None,
            credential_ref: None,
            credential_revision: 0,
            credential_epoch: None,
            lifecycle: "Connected".into(),
            state_reason: None,
            account_revision: 1,
            refresh_operation_id: None,
            account_digest: None,
            access_expires_at_ms: None,
            risk: None,
            discovered: None,
            discovered_at_ms: None,
            healthy: Some(true),
            checked_at_ms: Some(1000),
            revision: 1,
            created_at_ms: 1000,
            updated_at_ms: 1000,
        }
    }

    fn base_route_row(model_id: &str) -> StoredRouteModel {
        StoredRouteModel {
            id: id(model_id),
            display_name: "Qwen4 Base".into(),
            endpoint_profile: QUALIFIED_ADAPTER_ENDPOINT_PROFILE.into(),
            upstream_model_id: QWEN4_OFFICIAL_BASE_REPO.into(),
            enabled: true,
            efforts: vec!["Medium".into(), "High".into()],
            image_input: true,
            tools: true,
            context_tokens: Some(131_072),
            connection_id: Some(id("local-qwen-conn")),
            position: 10,
            revision: 1,
            updated_at_ms: 1000,
        }
    }

    fn make_matrix(entries: Vec<ServingMatrixEntry>) -> ServingQualificationMatrix {
        ServingQualificationMatrix::build(entries).unwrap()
    }

    fn qwen4_matrix_entry(tier: BuildQuantizationTier, qualified: bool) -> ServingMatrixEntry {
        ServingMatrixEntry {
            entry_id: format!("sw-7394:qwen4:mlx:{}:v1", tier.as_str()),
            source: ServingMatrixSource::Qwen4Sw7394,
            runtime_tag: "inference-v0.12.0".into(),
            backend: "mlx".into(),
            platform: "macos-arm64".into(),
            build_tier: tier,
            base_model: qwen4_base(),
            qualified,
            published_digest: digest_ref('1'),
        }
    }

    fn qwen38_matrix_entry(tier: BuildQuantizationTier, qualified: bool) -> ServingMatrixEntry {
        ServingMatrixEntry {
            entry_id: format!("sw-7293:qwen38:mlx:{}:v1", tier.as_str()),
            source: ServingMatrixSource::Qwen38Sw7293,
            runtime_tag: "inference-v0.12.0".into(),
            backend: "mlx".into(),
            platform: "macos-arm64".into(),
            build_tier: tier,
            base_model: qwen38_base(),
            qualified,
            published_digest: digest_ref('2'),
        }
    }

    fn make_d5_report(
        base: BaseModelBinding,
        adapter_digest: &str,
        evaluated_tier: BuildQuantizationTier,
        offered_tier: BuildQuantizationTier,
        include_passing_parity: bool,
        qualifying: bool,
    ) -> SealedComparisonReport {
        let redactor = Redactor::default();
        let eval_build = RuntimeBuildBinding {
            quantization_tier: evaluated_tier,
            runtime_tag: "inference-v0.12.0".into(),
            backend: "mlx".into(),
            externally_merged: false,
        };
        let offered_build = RuntimeBuildBinding {
            quantization_tier: offered_tier,
            runtime_tag: "inference-v0.12.0".into(),
            backend: "mlx".into(),
            externally_merged: false,
        };
        let bindings = SealedComparisonBindings {
            base_model: base.clone(),
            adapter: AdapterBinding {
                adapter_id: "qwen-harness-v1".into(),
                adapter_digest: adapter_digest.to_owned(),
                peft_config_digest: Some(digest_ref('3')),
                pilot_provenance_digest: Some(digest_ref('4')),
            },
            evaluated_build: eval_build.clone(),
            offered_build: offered_build.clone(),
            sealed_split_manifest_digest: digest_ref('5'),
            harness_revision: "devworks-harness-abc123".into(),
            suite_id: id("sealed-suite-1"),
            suite_revision: crate::protocol::Revision::new(1).unwrap(),
            grader_digest: Digest::try_from("6".repeat(64)).unwrap(),
        };
        let exec = ArmExecutionSpec {
            tools: vec!["code.source".into(), "work.read".into()],
            max_turns: 8,
            max_output_tokens: 4096,
            wall_time_budget_ms: 60_000,
            thinking_mode: ThinkingMode::Enabled {
                max_thinking_tokens: 2048,
            },
            role_peers: Default::default(),
            max_infra_retries: 1,
            temperature: 0.0,
            top_p: 1.0,
        };
        let base_arm = FrozenArmConfig {
            arm_kind: ComparisonArmKind::Base,
            frozen_checkpoint_digest: digest_ref('a'),
            mutable_weights: false,
            execution: exec.clone(),
        };
        let adapter_arm = FrozenArmConfig {
            arm_kind: ComparisonArmKind::Adapter,
            frozen_checkpoint_digest: adapter_digest.to_owned(),
            mutable_weights: false,
            execution: exec,
        };
        let project = ProjectId(id("proj-1"));
        let mut planned = Vec::new();
        let mut base_obs = Vec::new();
        let mut adapter_obs = Vec::new();
        for idx in 0..10u32 {
            let cid = id(&format!("case-{idx:02}"));
            let cdigest = Digest::try_from(format!("{idx:064x}")).unwrap();
            let lid = id(&format!("lineage-{idx:02}"));
            planned.push(SealedCaseSpec {
                case_id: cid.clone(),
                case_identity: cdigest.clone(),
                lineage_id: lid.clone(),
                project_id: project.clone(),
                workflow: WorkflowKind::Coding,
                split: DatasetSplit::SealedFinal,
                required_seeds: vec![11],
            });
            let base_passed = idx < 4;
            let adapter_passed = if qualifying { idx < 9 } else { idx < 3 };
            base_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Base,
                case_id: cid.clone(),
                case_identity: cdigest.clone(),
                lineage_id: lid.clone(),
                project_id: project.clone(),
                workflow: WorkflowKind::Coding,
                split: DatasetSplit::SealedFinal,
                attempts: vec![SealedAttemptObservation {
                    seed: 11,
                    outcome: if base_passed {
                        SealedAttemptOutcome::Passed {
                            turns_used: 3,
                            budget_limit: 8,
                        }
                    } else {
                        SealedAttemptOutcome::Failed {
                            turns_used: 4,
                            budget_limit: 8,
                            reason: "base_failed".into(),
                        }
                    },
                    infra_retries_used: 0,
                    broker_refusal: false,
                    early_completion: false,
                    wall_time_ms: 1000,
                    total_tokens: 1000,
                    turns_used: if base_passed { 3 } else { 4 },
                }],
            });
            adapter_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Adapter,
                case_id: cid,
                case_identity: cdigest,
                lineage_id: lid,
                project_id: project.clone(),
                workflow: WorkflowKind::Coding,
                split: DatasetSplit::SealedFinal,
                attempts: vec![SealedAttemptObservation {
                    seed: 11,
                    outcome: if adapter_passed {
                        SealedAttemptOutcome::Passed {
                            turns_used: 2,
                            budget_limit: 8,
                        }
                    } else {
                        SealedAttemptOutcome::Failed {
                            turns_used: 3,
                            budget_limit: 8,
                            reason: "adapter_failed".into(),
                        }
                    },
                    infra_retries_used: 0,
                    broker_refusal: false,
                    early_completion: false,
                    wall_time_ms: 800,
                    total_tokens: 800,
                    turns_used: if adapter_passed { 2 } else { 3 },
                }],
            });
        }
        let thresholds = PreregisteredThresholds {
            min_paired_cases: 10,
            min_coverage: 0.9,
            max_unavailable_rate: 0.1,
            confidence_level: 0.95,
            bootstrap_resamples: 200,
            min_correctness_lift: 0.05,
            noninferiority_margin: 0.02,
            max_workflow_regression: 0.05,
            max_broker_refusal_regression: 0.02,
            max_early_completion_regression: 0.02,
        };
        let eff_gate = EfficiencyGateSpec {
            primary_metric: EfficiencyMetricKind::WallTimeMs,
            min_relative_reduction: 0.05,
            max_wall_time_regression: Some(0.1),
            max_token_regression: Some(0.1),
            max_turns_regression: Some(0.1),
        };
        let parity_gate = BuildParityGateSpec {
            min_parity_samples: 8,
            max_pass_rate_delta: 0.02,
            max_output_divergence: 0.05,
            max_logit_delta: Some(0.05),
        };
        let prereg = SealedComparisonPreregistration::build(
            "cmp-001",
            bindings,
            base_arm,
            adapter_arm,
            planned,
            thresholds,
            eff_gate,
            parity_gate,
            &redactor,
        )
        .unwrap();
        let parity = include_passing_parity.then(|| BuildParityEvidence {
            offered_build,
            evaluated_build: eval_build,
            base_model: base,
            base_checkpoint_digest: digest_ref('a'),
            adapter_digest: adapter_digest.to_owned(),
            harness_revision: "devworks-harness-abc123".into(),
            grader_digest: Digest::try_from("6".repeat(64)).unwrap(),
            sample_count: 10,
            measured_pass_rate_delta: 0.0,
            measured_output_divergence: 0.01,
            measured_max_logit_delta: Some(0.01),
            parity_evidence_digest: digest_ref('7'),
        });
        evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &base_obs,
            &adapter_obs,
            parity.as_ref(),
            None,
            &redactor,
        )
        .unwrap()
    }

    fn make_live_build() -> InstalledBuildIdentity {
        InstalledBuildIdentity {
            installed_build_digest: digest_ref('8'),
            platform: "macos-arm64".into(),
            runtime_tag: "inference-v0.12.0".into(),
            backend: "mlx".into(),
        }
    }

    fn make_receipt(accepted: bool) -> InstalledBuildQualificationReceipt {
        InstalledBuildQualificationReceipt::build(
            digest_ref('8'),
            "macos-arm64",
            "inference-v0.12.0",
            "mlx",
            accepted,
            2000,
        )
        .unwrap()
    }

    fn make_witnesses(
        base: BaseModelBinding,
        tier: BuildQuantizationTier,
        adapter_digest: &str,
        fail: Option<AdapterCapabilityKind>,
    ) -> AdapterCapabilityWitnessSet {
        let mk = |cap: AdapterCapabilityKind| {
            if fail == Some(cap) {
                CapabilityWitness::failed(cap, digest_ref('9'), "probe failed").unwrap()
            } else {
                CapabilityWitness::passed(cap, digest_ref('9')).unwrap()
            }
        };
        AdapterCapabilityWitnessSet::build(
            digest_ref('8'),
            "macos-arm64",
            "inference-v0.12.0",
            "mlx",
            tier,
            base,
            adapter_digest,
            mk(AdapterCapabilityKind::Tools),
            mk(AdapterCapabilityKind::Reasoning),
            mk(AdapterCapabilityKind::StructuredOutput),
            mk(AdapterCapabilityKind::Images),
            mk(AdapterCapabilityKind::CleanCancellation),
        )
        .unwrap()
    }

    fn make_candidate(
        base: BaseModelBinding,
        tier: BuildQuantizationTier,
        adapter_digest: &str,
    ) -> QualifiedAdapterRouteCandidate {
        QualifiedAdapterRouteCandidate {
            route_model_id: id("qwen-adapter-route"),
            display_name: format!("Qwen Harness Adapter ({})", tier.as_str()),
            base_route_model_id: id("qwen-base-route"),
            connection_id: id("local-qwen-conn"),
            base_model: base,
            adapter_id: "qwen-harness-v1".into(),
            adapter_digest: adapter_digest.to_owned(),
            runtime_tag: "inference-v0.12.0".into(),
            backend: "mlx".into(),
            platform: "macos-arm64".into(),
            build_tier: tier,
            installed_build_digest: digest_ref('8'),
            context_tokens: Some(131_072),
            efforts: vec!["High".into()],
        }
    }

    #[test]
    fn qwen4_q4_q8_bf16_pass_when_all_four_gates_and_local_free_hold() {
        let redactor = Redactor::default();
        let conn = local_free_connection();
        let base_row = base_route_row("qwen-base-route");
        let actor = ActorId(id("owner-human"));
        let adapter_digest = digest_ref('b');
        let live_build = make_live_build();

        for tier in [
            BuildQuantizationTier::Q4,
            BuildQuantizationTier::Q8,
            BuildQuantizationTier::Bf16,
        ] {
            let matrix = make_matrix(vec![qwen4_matrix_entry(tier, true)]);
            let d5 = make_d5_report(
                qwen4_base(),
                &adapter_digest,
                BuildQuantizationTier::Bf16,
                tier,
                tier != BuildQuantizationTier::Bf16,
                true,
            );
            assert_eq!(d5.decision, QualificationDecision::Qualified);
            let receipt = make_receipt(true);
            let witnesses = make_witnesses(qwen4_base(), tier, &adapter_digest, None);
            let candidate = make_candidate(qwen4_base(), tier, &adapter_digest);
            let assessment = assess_qualified_adapter_candidate(
                &candidate,
                Some(&conn),
                Some(&base_row),
                &QualifiedAdapterEvidence {
                    serving_matrix: Some(&matrix),
                    d5_report: Some(&d5),
                    installed_build: Some(&live_build),
                    installed_build_receipt: Some(&receipt),
                    capability_witnesses: Some(&witnesses),
                },
                &actor,
                5000,
                &redactor,
            )
            .unwrap();
            assert!(
                assessment.available,
                "tier {} should qualify: {:?}",
                tier.as_str(),
                assessment.reasons
            );
            let rec = assessment.record.unwrap();
            assert!(rec.opt_in_only);
            assert_eq!(rec.build_tier, tier);
            assert_eq!(rec.adapter_digest, adapter_digest);
            assert_eq!(rec.d5_report_digest, d5.report_digest);
            assert_eq!(
                rec.installed_build_qualification_digest,
                receipt.receipt_digest
            );
            assert_eq!(
                rec.serving_matrix_entry_id,
                format!("sw-7394:qwen4:mlx:{}:v1", tier.as_str())
            );
            rec.verify_digest().unwrap();
        }
    }

    #[test]
    fn qwen38_accepts_bf16_and_unconditionally_refuses_q4_and_q8() {
        let redactor = Redactor::default();
        let conn = local_free_connection();
        let base_row = base_route_row("qwen-base-route");
        let actor = ActorId(id("owner-human"));
        let adapter_digest = digest_ref('c');
        let live_build = make_live_build();

        // Qwen 3.8 bf16 succeeds.
        let bf16_matrix = make_matrix(vec![qwen38_matrix_entry(BuildQuantizationTier::Bf16, true)]);
        let bf16_d5 = make_d5_report(
            qwen38_base(),
            &adapter_digest,
            BuildQuantizationTier::Bf16,
            BuildQuantizationTier::Bf16,
            false,
            true,
        );
        let receipt = make_receipt(true);
        let bf16_witnesses = make_witnesses(
            qwen38_base(),
            BuildQuantizationTier::Bf16,
            &adapter_digest,
            None,
        );
        let bf16_candidate =
            make_candidate(qwen38_base(), BuildQuantizationTier::Bf16, &adapter_digest);
        let ok = assess_qualified_adapter_candidate(
            &bf16_candidate,
            Some(&conn),
            Some(&base_row),
            &QualifiedAdapterEvidence {
                serving_matrix: Some(&bf16_matrix),
                d5_report: Some(&bf16_d5),
                installed_build: Some(&live_build),
                installed_build_receipt: Some(&receipt),
                capability_witnesses: Some(&bf16_witnesses),
            },
            &actor,
            5000,
            &redactor,
        )
        .unwrap();
        assert!(ok.available);

        // Qwen 3.8 q4 and q8 MUST fail with Qwen38NonBf16Unsupported even if someone tries to
        // supply a matrix row, D5 report, receipt, and witnesses for them.
        for bad_tier in [BuildQuantizationTier::Q4, BuildQuantizationTier::Q8] {
            let bad_matrix = make_matrix(vec![qwen38_matrix_entry(bad_tier, true)]);
            let bad_d5 = make_d5_report(
                qwen38_base(),
                &adapter_digest,
                BuildQuantizationTier::Bf16,
                bad_tier,
                true,
                true,
            );
            let bad_witnesses = make_witnesses(qwen38_base(), bad_tier, &adapter_digest, None);
            let bad_candidate = make_candidate(qwen38_base(), bad_tier, &adapter_digest);
            let refused = assess_qualified_adapter_candidate(
                &bad_candidate,
                Some(&conn),
                Some(&base_row),
                &QualifiedAdapterEvidence {
                    serving_matrix: Some(&bad_matrix),
                    d5_report: Some(&bad_d5),
                    installed_build: Some(&live_build),
                    installed_build_receipt: Some(&receipt),
                    capability_witnesses: Some(&bad_witnesses),
                },
                &actor,
                5000,
                &redactor,
            )
            .unwrap();
            assert!(!refused.available);
            assert!(refused.record.is_none());
            assert!(refused.block_codes.contains(&ADAPTER_QWEN38_REQUIRES_BF16));
            assert!(refused.reasons.iter().any(|r| matches!(
                r,
                AdapterUnavailabilityReason::Qwen38NonBf16Unsupported { requested_tier }
                    if *requested_tier == bad_tier
            )));
        }
    }

    #[test]
    fn every_missing_or_failed_gate_produces_concrete_structured_reason() {
        let redactor = Redactor::default();
        let conn = local_free_connection();
        let base_row = base_route_row("qwen-base-route");
        let actor = ActorId(id("owner-human"));
        let adapter_digest = digest_ref('d');
        let tier = BuildQuantizationTier::Q4;
        let candidate = make_candidate(qwen4_base(), tier, &adapter_digest);
        let matrix = make_matrix(vec![qwen4_matrix_entry(tier, true)]);
        let d5 = make_d5_report(
            qwen4_base(),
            &adapter_digest,
            BuildQuantizationTier::Bf16,
            tier,
            true,
            true,
        );
        let live_build = make_live_build();
        let receipt = make_receipt(true);
        let witnesses = make_witnesses(qwen4_base(), tier, &adapter_digest, None);

        // 1. Unqualified matrix entry
        let unqual_matrix = make_matrix(vec![qwen4_matrix_entry(tier, false)]);
        let res = assess_qualified_adapter_candidate(
            &candidate,
            Some(&conn),
            Some(&base_row),
            &QualifiedAdapterEvidence {
                serving_matrix: Some(&unqual_matrix),
                d5_report: Some(&d5),
                installed_build: Some(&live_build),
                installed_build_receipt: Some(&receipt),
                capability_witnesses: Some(&witnesses),
            },
            &actor,
            5000,
            &redactor,
        )
        .unwrap();
        assert!(!res.available);
        assert!(
            res.block_codes
                .contains(&ADAPTER_SERVING_MATRIX_UNQUALIFIED)
        );

        // 2. Non-qualifying D5 report
        let bad_d5 = make_d5_report(
            qwen4_base(),
            &adapter_digest,
            BuildQuantizationTier::Bf16,
            tier,
            true,
            false,
        );
        let res = assess_qualified_adapter_candidate(
            &candidate,
            Some(&conn),
            Some(&base_row),
            &QualifiedAdapterEvidence {
                serving_matrix: Some(&matrix),
                d5_report: Some(&bad_d5),
                installed_build: Some(&live_build),
                installed_build_receipt: Some(&receipt),
                capability_witnesses: Some(&witnesses),
            },
            &actor,
            5000,
            &redactor,
        )
        .unwrap();
        assert!(!res.available);
        assert!(res.block_codes.contains(&ADAPTER_NOT_QUALIFIED));

        // 3. Cross-build D5 pilot for bf16 does NOT qualify q4 without q4 offered_build binding
        let bf16_only_d5 = make_d5_report(
            qwen4_base(),
            &adapter_digest,
            BuildQuantizationTier::Bf16,
            BuildQuantizationTier::Bf16,
            false,
            true,
        );
        let res = assess_qualified_adapter_candidate(
            &candidate,
            Some(&conn),
            Some(&base_row),
            &QualifiedAdapterEvidence {
                serving_matrix: Some(&matrix),
                d5_report: Some(&bf16_only_d5),
                installed_build: Some(&live_build),
                installed_build_receipt: Some(&receipt),
                capability_witnesses: Some(&witnesses),
            },
            &actor,
            5000,
            &redactor,
        )
        .unwrap();
        assert!(!res.available);
        assert!(
            res.block_codes
                .contains(&ADAPTER_SEALED_COMPARISON_MISMATCH)
        );

        // 4. Unaccepted DW-472 installed-build receipt
        let unaccepted_receipt = make_receipt(false);
        let res = assess_qualified_adapter_candidate(
            &candidate,
            Some(&conn),
            Some(&base_row),
            &QualifiedAdapterEvidence {
                serving_matrix: Some(&matrix),
                d5_report: Some(&d5),
                installed_build: Some(&live_build),
                installed_build_receipt: Some(&unaccepted_receipt),
                capability_witnesses: Some(&witnesses),
            },
            &actor,
            5000,
            &redactor,
        )
        .unwrap();
        assert!(!res.available);
        assert!(
            res.block_codes
                .contains(&ADAPTER_INSTALLED_BUILD_UNQUALIFIED)
        );

        // 5. Each of the 5 capability witnesses failing produces its concrete block code
        for cap in AdapterCapabilityKind::ALL {
            let failing_witnesses = make_witnesses(qwen4_base(), tier, &adapter_digest, Some(cap));
            let res = assess_qualified_adapter_candidate(
                &candidate,
                Some(&conn),
                Some(&base_row),
                &QualifiedAdapterEvidence {
                    serving_matrix: Some(&matrix),
                    d5_report: Some(&d5),
                    installed_build: Some(&live_build),
                    installed_build_receipt: Some(&receipt),
                    capability_witnesses: Some(&failing_witnesses),
                },
                &actor,
                5000,
                &redactor,
            )
            .unwrap();
            assert!(!res.available);
            assert!(res.block_codes.contains(&cap.failure_block_code()));
        }

        // 6. Paid (non-LocalFree) connection is refused
        let mut paid_conn = conn.clone();
        paid_conn.local_free = false;
        let res = assess_qualified_adapter_candidate(
            &candidate,
            Some(&paid_conn),
            Some(&base_row),
            &QualifiedAdapterEvidence {
                serving_matrix: Some(&matrix),
                d5_report: Some(&d5),
                installed_build: Some(&live_build),
                installed_build_receipt: Some(&receipt),
                capability_witnesses: Some(&witnesses),
            },
            &actor,
            5000,
            &redactor,
        )
        .unwrap();
        assert!(!res.available);
        assert!(
            res.block_codes
                .contains(&ADAPTER_REQUIRES_LOCAL_FREE_CONNECTION)
        );
    }

    #[test]
    fn forged_or_inconsistent_d5_reports_and_mismatched_live_build_fail_closed() {
        use crate::services::evals::sealed_comparison::QualificationGateFailure;

        let redactor = Redactor::default();
        let conn = local_free_connection();
        let base_row = base_route_row("qwen-base-route");
        let actor = ActorId(id("owner-human"));
        let adapter_digest = digest_ref('e');
        let tier = BuildQuantizationTier::Q4;
        let candidate = make_candidate(qwen4_base(), tier, &adapter_digest);
        let matrix = make_matrix(vec![qwen4_matrix_entry(tier, true)]);
        let live_build = make_live_build();
        let receipt = make_receipt(true);
        let witnesses = make_witnesses(qwen4_base(), tier, &adapter_digest, None);

        let base_valid_d5 = make_d5_report(
            qwen4_base(),
            &adapter_digest,
            BuildQuantizationTier::Bf16,
            tier,
            true,
            true,
        );
        let assess_with = |report: &SealedComparisonReport,
                           live: Option<&InstalledBuildIdentity>| {
            assess_qualified_adapter_candidate(
                &candidate,
                Some(&conn),
                Some(&base_row),
                &QualifiedAdapterEvidence {
                    serving_matrix: Some(&matrix),
                    d5_report: Some(report),
                    installed_build: live,
                    installed_build_receipt: Some(&receipt),
                    capability_witnesses: Some(&witnesses),
                },
                &actor,
                5000,
                &redactor,
            )
            .unwrap()
        };

        // 1. Wrong schema_version (even with recomputed digest)
        let mut bad_schema = base_valid_d5.clone();
        bad_schema.schema_version = "devworks.sealed_comparison_report.v999".into();
        bad_schema.report_digest = bad_schema.compute_digest().unwrap();
        let res = assess_with(&bad_schema, Some(&live_build));
        assert!(!res.available);
        assert!(res.block_codes.contains(&ADAPTER_SEALED_COMPARISON_CORRUPT));

        // 2. Non-empty failed_gates while claiming Qualified (with recomputed digest)
        let mut with_failed_gate = base_valid_d5.clone();
        with_failed_gate
            .failed_gates
            .push(QualificationGateFailure::InsufficientPairedSample {
                paired_evaluable: 2,
                required: 10,
            });
        with_failed_gate.report_digest = with_failed_gate.compute_digest().unwrap();
        let res = assess_with(&with_failed_gate, Some(&live_build));
        assert!(!res.available);
        assert!(res.block_codes.contains(&ADAPTER_SEALED_COMPARISON_CORRUPT));

        // 3. Missing qualification_path while claiming Qualified (with recomputed digest)
        let mut missing_path = base_valid_d5.clone();
        missing_path.qualification_path = None;
        missing_path.report_digest = missing_path.compute_digest().unwrap();
        let res = assess_with(&missing_path, Some(&live_build));
        assert!(!res.available);
        assert!(res.block_codes.contains(&ADAPTER_SEALED_COMPARISON_CORRUPT));

        // 4. Mismatched adapter_id (with recomputed digest)
        let mut wrong_adapter_id = base_valid_d5.clone();
        wrong_adapter_id.bindings.adapter.adapter_id = "different-adapter-id".into();
        wrong_adapter_id.report_digest = wrong_adapter_id.compute_digest().unwrap();
        let res = assess_with(&wrong_adapter_id, Some(&live_build));
        assert!(!res.available);
        assert!(
            res.block_codes
                .contains(&ADAPTER_SEALED_COMPARISON_MISMATCH)
        );

        // 5. Forged cross-build parity claiming passed with missing BuildParityEvidence
        let mut missing_parity_ev = base_valid_d5.clone();
        missing_parity_ev.build_parity.evidence = None;
        missing_parity_ev.report_digest = missing_parity_ev.compute_digest().unwrap();
        let res = assess_with(&missing_parity_ev, Some(&live_build));
        assert!(!res.available);
        assert!(res.block_codes.contains(&ADAPTER_BUILD_PARITY_FAILED));

        // 6. Forged cross-build parity claiming passed while measured_pass_rate_delta exceeds limit
        let mut out_of_band_parity = base_valid_d5.clone();
        out_of_band_parity
            .build_parity
            .evidence
            .as_mut()
            .unwrap()
            .measured_pass_rate_delta = 0.25;
        out_of_band_parity.report_digest = out_of_band_parity.compute_digest().unwrap();
        let res = assess_with(&out_of_band_parity, Some(&live_build));
        assert!(!res.available);
        assert!(res.block_codes.contains(&ADAPTER_BUILD_PARITY_FAILED));

        // 7. Forged cross-build parity with mismatched harness_revision
        let mut bad_parity_harness = base_valid_d5.clone();
        bad_parity_harness
            .build_parity
            .evidence
            .as_mut()
            .unwrap()
            .harness_revision = "forged-harness".into();
        bad_parity_harness.report_digest = bad_parity_harness.compute_digest().unwrap();
        let res = assess_with(&bad_parity_harness, Some(&live_build));
        assert!(!res.available);
        assert!(res.block_codes.contains(&ADAPTER_BUILD_PARITY_FAILED));

        // 8. Missing or mismatched live InstalledBuildIdentity fails closed
        let res_none = assess_with(&base_valid_d5, None);
        assert!(!res_none.available);
        assert!(
            res_none
                .block_codes
                .contains(&ADAPTER_INSTALLED_BUILD_MISMATCH)
        );

        let mut wrong_build = live_build.clone();
        wrong_build.installed_build_digest = digest_ref('f');
        let res_digest = assess_with(&base_valid_d5, Some(&wrong_build));
        assert!(!res_digest.available);
        assert!(
            res_digest
                .block_codes
                .contains(&ADAPTER_INSTALLED_BUILD_MISMATCH)
        );

        let mut wrong_backend = live_build.clone();
        wrong_backend.backend = "vulkan".into();
        let res_backend = assess_with(&base_valid_d5, Some(&wrong_backend));
        assert!(!res_backend.available);
        assert!(
            res_backend
                .block_codes
                .contains(&ADAPTER_INSTALLED_BUILD_MISMATCH)
        );
    }

    #[test]
    fn embedded_local_connection_assessment_and_discovery_alias_rules() {
        use crate::ports::router::{ConnectionState, ConnectionStatus};
        use crate::services::router::select;

        let redactor = Redactor::default();
        let actor = ActorId(id("owner"));
        let base_snapshot_id = id(&"a".repeat(64));
        let conn_id = id("embedded-local-conn");
        let adapter_digest = digest_ref('2');
        let adapter_id = qualified_adapter_embedded_route_id(&base_snapshot_id, &adapter_digest);
        assert_ne!(adapter_id, base_snapshot_id);
        assert!(is_valid_sha256_hex(adapter_id.as_str()));
        let base = qwen4_base();

        let matrix = make_matrix(vec![qwen4_matrix_entry(BuildQuantizationTier::Q4, true)]);
        let d5 = make_d5_report(
            base.clone(),
            &adapter_digest,
            BuildQuantizationTier::Q4,
            BuildQuantizationTier::Q4,
            false,
            true,
        );
        let receipt = make_receipt(true);
        let live_build = make_live_build();
        let witnesses = make_witnesses(
            base.clone(),
            BuildQuantizationTier::Q4,
            &adapter_digest,
            None,
        );
        let evidence = QualifiedAdapterEvidence {
            serving_matrix: Some(&matrix),
            d5_report: Some(&d5),
            installed_build: Some(&live_build),
            installed_build_receipt: Some(&receipt),
            capability_witnesses: Some(&witnesses),
        };

        let mut candidate = make_candidate(base, BuildQuantizationTier::Q4, &adapter_digest);
        candidate.route_model_id = adapter_id.clone();
        candidate.base_route_model_id = base_snapshot_id.clone();
        candidate.connection_id = conn_id.clone();

        let mut embedded_conn = local_free_connection();
        embedded_conn.id = conn_id.clone();
        embedded_conn.profile = QUALIFIED_ADAPTER_EMBEDDED_PROFILE.into();
        embedded_conn.endpoint = "embedded-local".into();
        embedded_conn.credential_ref = None;
        embedded_conn.state_reason = Some("RegisteredLocalSnapshots".into());
        let embedded_base = StoredRouteModel {
            id: base_snapshot_id.clone(),
            display_name: "Qwen4 Q4".into(),
            endpoint_profile: QUALIFIED_ADAPTER_EMBEDDED_PROFILE.into(),
            upstream_model_id: base_snapshot_id.as_str().to_owned(),
            enabled: true,
            efforts: vec!["Low".into(), "High".into(), "XHigh".into()],
            image_input: true,
            tools: true,
            context_tokens: Some(1_048_576),
            connection_id: Some(conn_id.clone()),
            position: 10,
            revision: 1,
            updated_at_ms: 1000,
        };

        // 1. Valid EmbeddedLocal connection + matching EmbeddedLocal base snapshot succeeds.
        let ok = assess_qualified_adapter_candidate(
            &candidate,
            Some(&embedded_conn),
            Some(&embedded_base),
            &evidence,
            &actor,
            5000,
            &redactor,
        )
        .unwrap();
        assert!(ok.available, "reasons: {:?}", ok.reasons);
        let record = ok.record.unwrap();

        // 2. Credentialed or non-embedded-local endpoint fails closed.
        let mut with_cred = embedded_conn.clone();
        with_cred.credential_ref = Some(id("secret-ref"));
        let res_cred = assess_qualified_adapter_candidate(
            &candidate,
            Some(&with_cred),
            Some(&embedded_base),
            &evidence,
            &actor,
            5000,
            &redactor,
        )
        .unwrap();
        assert!(!res_cred.available);
        assert!(
            res_cred
                .block_codes
                .contains(&ADAPTER_REQUIRES_LOCAL_FREE_CONNECTION)
        );

        let mut bad_endpoint = embedded_conn.clone();
        bad_endpoint.endpoint = "https://remote.invalid".into();
        let res_ep = assess_qualified_adapter_candidate(
            &candidate,
            Some(&bad_endpoint),
            Some(&embedded_base),
            &evidence,
            &actor,
            5000,
            &redactor,
        )
        .unwrap();
        assert!(!res_ep.available);
        assert!(
            res_ep
                .block_codes
                .contains(&ADAPTER_REQUIRES_LOCAL_FREE_CONNECTION)
        );

        // 3. EmbeddedLocal adapter pointing at a non-EmbeddedLocal base fails closed.
        let mut wrong_base = embedded_base.clone();
        wrong_base.endpoint_profile = QUALIFIED_ADAPTER_ENDPOINT_PROFILE.into();
        let res_base = assess_qualified_adapter_candidate(
            &candidate,
            Some(&embedded_conn),
            Some(&wrong_base),
            &evidence,
            &actor,
            5000,
            &redactor,
        )
        .unwrap();
        assert!(!res_base.available);
        assert!(res_base.block_codes.contains(&ADAPTER_BASE_ROUTE_MISSING));

        // 4. Discovery alias matches installed EmbeddedLocal base snapshot ID and fails closed
        //    when the base snapshot is absent from `discovered`.
        let adapter_row = StoredRouteModel {
            id: adapter_id.clone(),
            display_name: candidate.display_name.clone(),
            endpoint_profile: QUALIFIED_ADAPTER_EMBEDDED_PROFILE.into(),
            upstream_model_id: record.upstream_model_id.clone(),
            enabled: true,
            efforts: embedded_base.efforts.clone(),
            image_input: true,
            tools: true,
            context_tokens: embedded_base.context_tokens,
            connection_id: Some(conn_id.clone()),
            position: 20,
            revision: 1,
            updated_at_ms: 5000,
        };
        let status_with_base = vec![ConnectionStatus {
            id: conn_id.clone(),
            profile: QUALIFIED_ADAPTER_EMBEDDED_PROFILE.into(),
            state: ConnectionState::Connected,
            discovered: Some([base_snapshot_id.as_str().to_owned()].into_iter().collect()),
            allowed: vec![],
            excluded: vec![],
        }];
        let status_without_base = vec![ConnectionStatus {
            id: conn_id.clone(),
            profile: QUALIFIED_ADAPTER_EMBEDDED_PROFILE.into(),
            state: ConnectionState::Connected,
            discovered: Some(BTreeSet::new()),
            allowed: vec![],
            excluded: vec![],
        }];
        let inv_ok = select::inventory_with_alias(
            &adapter_row,
            Some(base_snapshot_id.as_str()),
            &status_with_base,
        );
        assert_eq!(inv_ok.available, Some(true));
        let inv_missing = select::inventory_with_alias(
            &adapter_row,
            Some(base_snapshot_id.as_str()),
            &status_without_base,
        );
        assert_eq!(inv_missing.available, Some(false));
        assert_eq!(inv_missing.reason, Some("NotDiscovered"));

        let need = select::Need::parse("High", ["tools", "vision"]).unwrap();
        let ok_assessed = select::assess_with_alias(
            &adapter_id,
            Some(&adapter_row),
            Some(base_snapshot_id.as_str()),
            &status_with_base,
            &std::collections::BTreeMap::new(),
            &need,
            None,
        );
        assert!(ok_assessed.eligible());
        let missing_assessed = select::assess_with_alias(
            &adapter_id,
            Some(&adapter_row),
            Some(base_snapshot_id.as_str()),
            &status_without_base,
            &std::collections::BTreeMap::new(),
            &need,
            None,
        );
        assert_eq!(missing_assessed.blocks, vec![select::Block::NotDiscovered]);
    }
}
