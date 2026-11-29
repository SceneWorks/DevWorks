//! Transcript-backed paired contrasts for proposals without an applicable suite.
use super::{
    EvidenceLabel, MAX_RUNS_PER_ARM, SubjectComparison, SubjectRevision, TrialSettings, digest,
    invalid,
};
use crate::ports::storage::{ReadSnapshot, SessionRead, StorageError};
use crate::protocol::provider::Digest;
use crate::protocol::records::EvalStepSource;
use crate::protocol::support::{Check, Text};
use crate::protocol::{Counter, Id, Revision};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

const MAX_CLAIMS: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TranscriptBoundary {
    pub session_id: Id,
    pub revision: Revision,
    pub sequence: Counter,
}

/// The trial executor attests these values from the effective run, not its requested settings.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrialRun {
    pub transcript: TranscriptBoundary,
    pub subject: Id,
    pub subject_revision: SubjectRevision,
    pub snapshot: Digest,
    pub fixture: Option<Digest>,
    pub settings: TrialSettings,
    pub isolation_verified: bool,
}

impl TrialRun {
    pub(super) fn matches(
        &self,
        subject: &SubjectComparison,
        candidate: bool,
        snapshot: &Digest,
        fixture: Option<&Digest>,
        settings: &TrialSettings,
    ) -> bool {
        let expected = if candidate {
            &subject.candidate
        } else {
            &subject.baseline
        };
        self.isolation_verified
            && self.subject == subject.source_id
            && &self.subject_revision == expected
            && &self.snapshot == snapshot
            && self.fixture.as_ref() == fixture
            && &self.settings == settings
    }

    pub(super) fn recorded_at_boundary(
        &self,
        read: &dyn ReadSnapshot,
    ) -> Result<bool, StorageError> {
        let Some(session) = read.sessions().session(&self.transcript.session_id)? else {
            return Ok(false);
        };
        Ok(session.revision == self.transcript.revision.get()
            && session.last_durable_sequence() == self.transcript.sequence.get()
            && super::super::automatic::automatically_eligible(read.runs(), &session)?)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PairedContrastDefinition {
    pub subject: SubjectComparison,
    pub snapshot: Digest,
    pub fixture: Option<Digest>,
    pub settings: TrialSettings,
}

impl PairedContrastDefinition {
    pub fn binding(&self) -> Result<Digest, StorageError> {
        self.subject.check()?;
        digest("eval-paired-contrast-v1", self)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContrastClaim {
    pub statement: Text,
    pub baseline: Option<EvalStepSource>,
    pub candidate: Option<EvalStepSource>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContrastClaimResult {
    pub statement: Text,
    pub baseline: Option<EvalStepSource>,
    pub candidate: Option<EvalStepSource>,
    /// Both links resolve. The reader decides whether the steps demonstrate the claim.
    pub supported: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedContrast {
    binding: Digest,
    evidence_digest: Digest,
    definition: PairedContrastDefinition,
    baseline: Vec<TranscriptBoundary>,
    candidate: Vec<TranscriptBoundary>,
    baseline_run_count: usize,
    candidate_run_count: usize,
    claims: Vec<ContrastClaimResult>,
    label: EvidenceLabel,
}

impl PairedContrast {
    pub fn is_stale(&self, current: &PairedContrastDefinition) -> Result<bool, StorageError> {
        Ok(self.binding != current.binding()?)
    }

    pub fn evidence_digest(&self) -> &Digest {
        &self.evidence_digest
    }

    pub fn run_counts(&self) -> (usize, usize) {
        (self.baseline_run_count, self.candidate_run_count)
    }

    pub fn claims(&self) -> &[ContrastClaimResult] {
        &self.claims
    }

    pub fn label(&self) -> EvidenceLabel {
        self.label
    }
}

/// Host-only read from the exact trial sessions. The caller has already determined that no
/// suite applies to the proposal and supplies the trial executor's frozen run receipts.
pub fn paired_contrast(
    read: &dyn ReadSnapshot,
    definition: PairedContrastDefinition,
    baseline: &[TrialRun],
    candidate: &[TrialRun],
    claims: &[ContrastClaim],
) -> Result<PairedContrast, StorageError> {
    let binding = definition.binding()?;
    if baseline.len() > MAX_RUNS_PER_ARM
        || candidate.len() > MAX_RUNS_PER_ARM
        || claims.len() > MAX_CLAIMS
    {
        return Err(invalid("paired contrast exceeds its run or claim limit"));
    }
    let mut seen = HashSet::new();
    let mut capture = |runs: &[TrialRun], candidate: bool| {
        runs.iter().map(|run| {
            if !seen.insert(run.transcript.session_id.clone())
                || !run.matches(
                    &definition.subject,
                    candidate,
                    &definition.snapshot,
                    definition.fixture.as_ref(),
                    &definition.settings,
                )
                || !run.recorded_at_boundary(read)?
            {
                return Err(invalid("paired contrast requires distinct isolated runs under matched settings on the frozen snapshot"));
            }
            Ok(run.transcript.clone())
        }).collect::<Result<Vec<_>, StorageError>>()
    };
    let baseline = capture(baseline, false)?;
    let candidate = capture(candidate, true)?;
    let claims = resolve_claims(&baseline, &candidate, claims, |link| {
        transcript_step(read.sessions(), link)
    })?;
    let evidence_digest = digest(
        "eval-paired-contrast-evidence-v1",
        &(&binding, &baseline, &candidate, &claims),
    )?;
    Ok(PairedContrast {
        binding,
        evidence_digest,
        definition,
        baseline_run_count: baseline.len(),
        candidate_run_count: candidate.len(),
        baseline,
        candidate,
        claims,
        label: EvidenceLabel::Unvalidated,
    })
}

fn transcript_step(read: &dyn SessionRead, link: &EvalStepSource) -> Result<bool, StorageError> {
    let entries = read.entries(&link.session_id, link.sequence.get() - 1, 1)?;
    Ok(entries.first().is_some_and(|entry| {
        entry.session_id == link.session_id
            && entry.sequence == link.sequence.get()
            && entry.entry_id == link.entry_id
            && entry.kind == link.kind.0
    }))
}

fn resolve_claims(
    baseline: &[TranscriptBoundary],
    candidate: &[TranscriptBoundary],
    claims: &[ContrastClaim],
    mut exists: impl FnMut(&EvalStepSource) -> Result<bool, StorageError>,
) -> Result<Vec<ContrastClaimResult>, StorageError> {
    let index = |runs: &[TranscriptBoundary]| {
        runs.iter()
            .map(|run| (run.session_id.clone(), run.sequence.get()))
            .collect::<HashMap<_, _>>()
    };
    let baseline = index(baseline);
    let candidate = index(candidate);
    let mut resolve = |link: &Option<EvalStepSource>, boundaries: &HashMap<Id, i64>| {
        let Some(link) = link else {
            return Ok(None);
        };
        link.check().map_err(StorageError::InvalidRecord)?;
        let sequence = link.sequence.get();
        if sequence > 0
            && boundaries
                .get(&link.session_id)
                .is_some_and(|end| sequence <= *end)
            && exists(link)?
        {
            Ok(Some(link.clone()))
        } else {
            Ok(None)
        }
    };
    claims
        .iter()
        .map(|claim| {
            claim
                .statement
                .check()
                .map_err(StorageError::InvalidRecord)?;
            let baseline = resolve(&claim.baseline, &baseline)?;
            let candidate = resolve(&claim.candidate, &candidate)?;
            Ok(ContrastClaimResult {
                statement: claim.statement.clone(),
                supported: baseline.is_some() && candidate.is_some(),
                baseline,
                candidate,
            })
        })
        .collect()
}
