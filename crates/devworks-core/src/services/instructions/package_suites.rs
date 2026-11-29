//! Observe package-authored suites as immutable drafts of the existing suite owner. The
//! package registry is the authority for the exact version and per-project enablement.
use super::scan::{self, ScannedFile};
use super::suite;
use super::sync::{Capture, RecordedRevision, SyncReport, record_capture};
use super::{InstructionService, event, refusal};
use crate::context::InvocationContext;
use crate::fingerprint::sha256_hex;
use crate::ports::packages::{InspectedContribution, Inspection};
use crate::ports::storage::{
    ConfigScope, InstructionKind, InstructionOrigin, InstructionRead, InstructionRevisionState,
    MAX_PAGE, PackageRegistryRead, StorageError, StoredInstructionItem, StoredInstructionRevision,
    StoredPackage, WriteOptions, read_snapshot, run_write,
};
use crate::protocol::records::{EvalPredicate, EvalSubjectKind, EvalSuitePackage};
use crate::protocol::support::Check;
use crate::protocol::{DomainErrorCode, Id};
use crate::services::kernel::{Failure, not_found};
use crate::services::packages::{PackageService, policy, subject_files};
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::Arc;

pub(super) const REVISION: u32 = 34;
const ORIGIN: &str = "PackageSuite";
const RETRY_MS: i64 = 5_000;

/// Caches work on immutable manifests and bounds retries while an installed file or the
/// artifact store is temporarily unavailable. The cache holds only the current manifests.
#[derive(Default)]
pub(crate) struct PackageSync {
    head: Option<i64>,
    retry_after_ms: Option<i64>,
    refused: BTreeSet<(String, String)>,
}

enum CaptureFailure {
    Invalid(String),
    Unavailable(String),
}
impl From<String> for CaptureFailure {
    fn from(reason: String) -> Self {
        Self::Invalid(reason)
    }
}
impl From<&str> for CaptureFailure {
    fn from(reason: &str) -> Self {
        Self::Invalid(reason.to_owned())
    }
}
impl From<StorageError> for CaptureFailure {
    fn from(error: StorageError) -> Self {
        Self::Unavailable(error.to_string())
    }
}

pub(super) fn origin(
    revision: &StoredInstructionRevision,
) -> Result<EvalSuitePackage, StorageError> {
    serde_json::from_value(revision.origin["packageOrigin"].clone())
        .map_err(|e| StorageError::InvalidRecord(format!("package suite provenance: {e}")))
}

fn package_in_scope(
    read: &dyn PackageRegistryRead,
    ctx: &InvocationContext,
    source: &EvalSuitePackage,
) -> Result<Option<StoredPackage>, StorageError> {
    Ok(read.package(source.package_id.as_str())?.filter(|entry| {
        !ctx.project_id()
            .is_some_and(|project| policy::project_disabled(entry, project.0.as_str()))
    }))
}

pub(super) fn require_schema(item: &StoredInstructionItem, schema: u32) -> Result<(), Failure> {
    if item.origin == InstructionOrigin::Package && schema < REVISION {
        return Err(not_found("eval_suite", &item.id).into());
    }
    Ok(())
}

pub(super) fn require_history_scope(
    read: &dyn PackageRegistryRead,
    ctx: &InvocationContext,
    item: &StoredInstructionItem,
    revision: &StoredInstructionRevision,
) -> Result<(), Failure> {
    if package_in_scope(read, ctx, &origin(revision)?)?.is_none() {
        return Err(not_found("eval_suite", &item.id).into());
    }
    Ok(())
}

/// The durable package pointer can change between preparation and commit. Compare it again
/// inside the same transaction that applies the saved approval, activation or exception.
pub(super) fn require_current(
    read: &dyn PackageRegistryRead,
    ctx: &InvocationContext,
    item: &StoredInstructionItem,
    revision: &StoredInstructionRevision,
    schema: u32,
) -> Result<(), Failure> {
    if item.origin != InstructionOrigin::Package {
        return Ok(());
    }
    require_schema(item, schema)?;
    let source = origin(revision)?;
    let entry =
        package_in_scope(read, ctx, &source)?.ok_or_else(|| not_found("eval_suite", &item.id))?;
    if current(&entry, source.manifest_digest.as_str()) {
        return Ok(());
    }
    Err(refusal(
        DomainErrorCode::SourceChanged,
        "eval_suite_package_version",
        Some(&item.id),
    ))
}

pub(crate) fn active_for_scope(
    read: &dyn PackageRegistryRead,
    scope: &ConfigScope,
    revision: &StoredInstructionRevision,
) -> Result<bool, StorageError> {
    let source = origin(revision)?;
    Ok(read.package(source.package_id.as_str())?.is_some_and(|p| {
        current(&p, source.manifest_digest.as_str())
            && scope
                .project_id()
                .is_none_or(|project| !policy::project_disabled(&p, project.0.as_str()))
    }))
}

fn current(package: &StoredPackage, digest: &str) -> bool {
    package.installed && package.enabled && package.active_digest.as_deref() == Some(digest)
}

fn revision_for(
    read: &dyn InstructionRead,
    item: &StoredInstructionItem,
    digest: &str,
) -> Result<Option<StoredInstructionRevision>, StorageError> {
    if let Some(latest) = read.instruction_revision(&item.id, item.latest_revision)?
        && origin(&latest)?.manifest_digest.as_str() == digest
    {
        return Ok(Some(latest));
    }
    let mut before = Some(item.latest_revision);
    loop {
        let revisions = read.instruction_revisions(&item.id, before, MAX_PAGE)?;
        for revision in &revisions {
            if origin(revision)?.manifest_digest.as_str() == digest {
                return Ok(Some(revision.clone()));
            }
        }
        if revisions.len() < MAX_PAGE as usize {
            return Ok(None);
        }
        before = revisions.last().map(|r| r.revision);
    }
}

/// Reviews fence the newest revision of their package version. An unrelated package
/// upgrade cannot strand a pending review when the exact version is installed again.
pub(super) fn latest_for_review(
    read: &dyn InstructionRead,
    item: &StoredInstructionItem,
    target: &StoredInstructionRevision,
) -> Result<i64, Failure> {
    let source = origin(target)?;
    revision_for(read, item, source.manifest_digest.as_str())?
        .map(|latest| latest.revision)
        .ok_or_else(|| not_found("eval_suite", &item.id).into())
}

/// Resolve the package's current suite for the caller. The stored active pointer retains
/// history across opt-outs and rollback; callers only see it as active for its exact digest.
pub(super) fn view(
    packages: &dyn PackageRegistryRead,
    instructions: &dyn InstructionRead,
    ctx: &InvocationContext,
    item: &mut StoredInstructionItem,
) -> Result<Option<StoredInstructionRevision>, Failure> {
    let latest = instructions
        .instruction_revision(&item.id, item.latest_revision)?
        .ok_or_else(|| not_found("eval_suite", &item.id))?;
    let source = origin(&latest)?;
    let entry = package_in_scope(packages, ctx, &source)?;
    let digest = entry
        .as_ref()
        .filter(|entry| entry.installed && entry.enabled)
        .and_then(|entry| entry.active_digest.as_deref());
    let active = item.active_revision.take();
    let Some(digest) = digest else {
        return Ok(None);
    };
    if let Some(number) = active
        && let Some(revision) = instructions.instruction_revision(&item.id, number)?
        && origin(&revision)?.manifest_digest.as_str() == digest
    {
        item.active_revision = Some(number);
        return Ok(Some(revision));
    }
    if source.manifest_digest.as_str() == digest {
        return Ok(Some(latest));
    }
    Ok(revision_for(instructions, item, digest)?)
}

fn capture(
    packages: &PackageService,
    inspection: &Inspection,
    contribution: &InspectedContribution,
    subjects: &BTreeSet<&str>,
) -> Result<(EvalSuitePackage, Capture, suite::Parsed), CaptureFailure> {
    let directory = contribution
        .verified_descriptor()
        .and_then(|declaration| declaration["directory"].as_str())
        .ok_or("invalid eval suite descriptor")?;
    let prefix = format!("{directory}/");
    let source: EvalSuitePackage = serde_json::from_value(json!({
        "packageId": inspection.package_id,
        "version": inspection.version,
        "manifestDigest": inspection.manifest_digest,
        "contributionId": contribution.id,
        "directory": directory,
    }))
    .map_err(|e| e.to_string())?;
    source.check()?;
    let mut instruction = None;
    let mut resources = Vec::new();
    let mut total = 0;
    for file in &inspection.files {
        let Some(path) = file.path.strip_prefix(&prefix) else {
            continue;
        };
        if file.executable
            || path
                .rsplit('/')
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case(suite::EXCEPTIONS_FILE))
            || path.chars().any(char::is_control)
            || suite::is_skill_manifest(path)
        {
            return Err("package suite carries an executable, exception or skill".into());
        }
        if subjects.contains(file.path.as_str()) {
            return Err(
                "a package suite shares a file with package content, Help or schemas".into(),
            );
        }
        let doc = path == suite::SUITE_FILE;
        let limit = if doc {
            scan::MAX_INSTRUCTION_BYTES
        } else {
            scan::MAX_RESOURCE_BYTES
        };
        total += file.byte_length;
        if file.byte_length > limit
            || total > scan::MAX_SKILL_TOTAL_BYTES
            || (!doc && resources.len() >= suite::MAX_ENTRIES)
        {
            return Err("package suite exceeds the file or byte limit".into());
        }
        let bytes = packages
            .read_suite_file(inspection, file, limit)
            .map_err(|error| CaptureFailure::Unavailable(error.to_string()))?;
        let scanned = ScannedFile::new(path.to_owned(), bytes);
        if doc {
            instruction = Some(scanned);
        } else {
            resources.push(scanned);
        }
    }
    let instruction = instruction.ok_or("missing SUITE.md")?;
    let documentation = std::str::from_utf8(&instruction.bytes).map_err(|e| e.to_string())?;
    let files = resources
        .iter()
        .map(|f| (f.path.as_str(), f.bytes.as_slice()))
        .collect::<Vec<_>>();
    let parsed = suite::parse(documentation, &files)?;
    if !parsed.measures.iter().all(|subject| {
        matches!(subject.kind, EvalSubjectKind::PackageContribution)
            && inspection.contributions.iter().any(|owned| {
                owned.id == subject.name.0.as_str()
                    && owned.kind != "EvalSuite"
                    && owned.verified_descriptor().is_some()
            })
    }) {
        return Err("a package can measure only its own declared contributions".into());
    }
    // The exact capability ID is the current evaluator's evidence of which contribution
    // ran. Free-form transcript text and session/work records carry no such binding.
    if !parsed.checks.iter().all(|check| {
        matches!(&check.predicate, EvalPredicate::ToolSucceeded { operation }
            if parsed.measures.iter().any(|subject| subject.name.0 == operation.0))
    }) {
        return Err("a package suite check must bind to one of its declared contributions".into());
    }
    let capture = scan::ScannedSkill::from_files(contribution.id.clone(), instruction, resources);
    Ok((source, Capture::from(capture), parsed))
}

impl InstructionService {
    pub(super) fn sync_package_suites(
        &self,
        packages: &PackageService,
        state: &mut PackageSync,
        report: &mut SyncReport,
    ) -> Result<(), StorageError> {
        let now = self.clock.now_ms().get();
        let snapshot = read_snapshot(&*self.store, &Default::default(), |read| {
            let head = read.packages().registry_revision()?;
            if state.head == Some(head) && state.retry_after_ms.is_none_or(|retry| now < retry) {
                return Ok(None);
            }
            Ok(Some((head, packages.suite_manifests(read.packages())?)))
        })?;
        let Some((head, inspections)) = snapshot else {
            return Ok(());
        };
        let active: BTreeSet<_> = inspections
            .iter()
            .map(|i| i.manifest_digest.as_str())
            .collect();
        state
            .refused
            .retain(|(digest, _)| active.contains(digest.as_str()));
        let mut needs_retry = false;
        for inspection in inspections {
            let subjects = subject_files(&inspection);
            for declaration in inspection
                .contributions
                .iter()
                .filter(|c| c.kind == "EvalSuite")
            {
                let key = (inspection.manifest_digest.clone(), declaration.id.clone());
                if state.refused.contains(&key) {
                    continue;
                }
                match self.sync_declaration(packages, &inspection, declaration, &subjects) {
                    Ok(true) => report.observed += 1,
                    Ok(false) => {}
                    Err(CaptureFailure::Invalid(reason)) => {
                        state.refused.insert(key);
                        report.skipped.push((declaration.id.clone(), reason));
                    }
                    Err(CaptureFailure::Unavailable(reason)) => {
                        needs_retry = true;
                        report.skipped.push((declaration.id.clone(), reason));
                    }
                }
            }
        }
        state.head = Some(head);
        state.retry_after_ms = needs_retry.then(|| now.saturating_add(RETRY_MS));
        Ok(())
    }

    fn sync_declaration(
        &self,
        packages: &PackageService,
        inspection: &Inspection,
        declaration: &InspectedContribution,
        subjects: &BTreeSet<&str>,
    ) -> Result<bool, CaptureFailure> {
        let id = Id::new(format!(
            "eval-package-{}",
            sha256_hex(declaration.id.as_bytes())
        ))
        .expect("stable package suite identity");
        let exists = read_snapshot(&*self.store, &Default::default(), |read| {
            let Some(item) = read.instructions().instruction_item(&id)? else {
                return Ok(false);
            };
            Ok(revision_for(read.instructions(), &item, &inspection.manifest_digest)?.is_some())
        })?;
        if exists {
            return Ok(false);
        }
        let (source, capture, parsed) = capture(packages, inspection, declaration, subjects)?;
        Ok(self.observe_package_suite(id, source, capture, parsed)?)
    }

    fn observe_package_suite(
        &self,
        id: Id,
        source: EvalSuitePackage,
        capture: Capture,
        parsed: suite::Parsed,
    ) -> Result<bool, StorageError> {
        let staged =
            self.stage_capture(&capture, json!({"kind": ORIGIN, "packageOrigin": source}))?;
        let staged = Arc::new(staged);
        let retained = staged.clone();
        let artifacts = self.artifacts.clone();
        let result = run_write(&*self.store, WriteOptions::observed(), move |tx| {
            if !tx
                .packages()
                .package(source.package_id.as_str())?
                .is_some_and(|row| current(&row, source.manifest_digest.as_str()))
            {
                return Ok(false);
            }
            let now = tx.now_ms();
            let mut item = match tx.instructions().instruction_item(&id)? {
                Some(item) => {
                    if revision_for(tx.instructions(), &item, source.manifest_digest.as_str())?
                        .is_some()
                    {
                        return Ok(false);
                    }
                    item
                }
                None => {
                    let item = StoredInstructionItem {
                        id: id.clone(),
                        kind: InstructionKind::Suite,
                        name: id.as_str().to_owned(),
                        scope: ConfigScope::Workspace,
                        origin: InstructionOrigin::Package,
                        root_path: None,
                        source_path: None,
                        latest_revision: 0,
                        active_revision: None,
                        enabled: true,
                        materialized_digest: None,
                        observed_digest: None,
                        present: true,
                        version: 1,
                        created_at_ms: now,
                        updated_at_ms: now,
                        confined_project: None,
                    };
                    tx.instructions().insert_instruction_item(&item)?;
                    item
                }
            };
            let host = tx.store().host_actor.clone();
            let revision = record_capture(
                tx,
                &artifacts,
                &item,
                &retained,
                RecordedRevision {
                    state: InstructionRevisionState::Draft,
                    author: host.clone(),
                    origin: json!({
                        "kind": ORIGIN,
                        "packageOrigin": source,
                        "suite": parsed,
                        "validation": suite::validation(),
                    }),
                    applicability: Vec::new(),
                    title: format!("Eval suite {}", source.contribution_id.0.as_str()),
                    carried_resources: None,
                    extra_resources: Vec::new(),
                    confined: None,
                },
            )?;
            item.latest_revision = revision.revision;
            item.version += 1;
            item.updated_at_ms = now;
            tx.instructions().update_instruction_item(&item)?;
            event(
                tx,
                &host,
                &item,
                "InstructionRevisionObserved",
                json!({
                    "revision": revision.revision, "contentDigest": revision.content_digest,
                    "packageOrigin": source, "awaitingApproval": true,
                }),
            )?;
            Ok(true)
        });
        self.settle_capture(&staged, matches!(result, Ok(true)));
        result
    }
}
