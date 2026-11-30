//! Immutable model-graded evidence. The native engine supplies the independent routed votes.
//! The gate reads these records from its own transaction; callers cannot supply a calibration
//! percentage or substitute a different measurement.
use super::invalid;
use crate::context::{InvocationContext, PrincipalKind};
use crate::fingerprint::canonical_digest_or_text;
use crate::ports::storage::{EvalEvidence, EvalRead, StorageError, WriteTransaction};
use crate::protocol::provider::Digest;
use crate::protocol::records::{EvalMeasurementKind, EvalStepSource};
use crate::protocol::{ActorId, Counter, Id, ProjectId, Revision};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Judge {
    pub model: Id,
    pub max_tokens: u32,
    pub temperature: Option<f64>,
    pub votes: u8,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Rubric {
    pub id: Id,
    pub revision: Revision,
    pub rule_reference: String,
    pub measurement: EvalMeasurementKind,
    pub instructions: String,
    pub judge: Judge,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum OutputSource {
    Session { step: EvalStepSource },
    Trial { run: Id, step: Id },
    Mcp { command: Id, sequence: Counter },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Output {
    /// Identifier within the sample. A comparison verifies the optional durable source, subject
    /// content and revision against its arm before using this output as evidence.
    pub id: Id,
    pub arm: Option<String>,
    pub revision: Option<String>,
    pub source: Option<OutputSource>,
    pub subject_digest: Option<Digest>,
    pub text: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Instance {
    pub id: Id,
    /// False if the source collector could not withhold producer identity.
    pub source_blind: bool,
    pub outputs: Vec<Output>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Run {
    pub id: Id,
    pub project: ProjectId,
    pub suite_run: Id,
    pub proposal: Option<Id>,
    pub rubric: Rubric,
    pub population: String,
    pub population_size: u32,
    pub sample: Vec<Instance>,
}

impl Run {
    pub fn validate(&self) -> Result<(), StorageError> {
        let judge = &self.rubric.judge;
        let mut instances = HashSet::new();
        if !(3..=15).contains(&judge.votes)
            || !(1..=4096).contains(&judge.max_tokens)
            || judge
                .temperature
                .is_some_and(|t| !t.is_finite() || !(0.0..=2.0).contains(&t))
            || self.population.trim().is_empty()
            || self.rubric.instructions.trim().is_empty()
            || self.rubric.rule_reference.trim().is_empty()
            || self.sample.is_empty()
            || self.sample.len() > 128
            || self.population_size < self.sample.len() as u32
            || self.sample.iter().any(|i| {
                !instances.insert(&i.id)
                    || !(1..=2).contains(&i.outputs.len())
                    || i.outputs.len() == 2 && i.outputs[0].id == i.outputs[1].id
                    || i.outputs.iter().any(|o| o.text.len() > 65536)
            })
            || serde_json::to_vec(self)
                .map_err(|_| invalid("rubric input"))?
                .len()
                > 900_000
        {
            return Err(invalid("invalid rubric settings, population or sample"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub run: Run,
    pub owner: ActorId,
    /// Independent random bit for each instance. Replays use the original presentation.
    pub reversed: Vec<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Presentation {
    pub instructions: String,
    pub outputs: Vec<String>,
}
impl Manifest {
    pub fn instance(&self, index: usize) -> Result<&Instance, StorageError> {
        self.run
            .sample
            .get(index)
            .ok_or_else(|| invalid("unknown rubric instance"))
    }
    pub fn presentation(&self, index: usize) -> Result<Presentation, StorageError> {
        let mut outputs: Vec<_> = self
            .instance(index)?
            .outputs
            .iter()
            .map(|o| o.text.clone())
            .collect();
        if self.reversed[index] {
            outputs.reverse();
        }
        Ok(Presentation {
            instructions: self.run.rubric.instructions.clone(),
            outputs,
        })
    }
    pub fn blind(&self, index: usize) -> Result<bool, StorageError> {
        let i = self.instance(index)?;
        let p = self.presentation(index)?;
        let texts: Vec<_> = std::iter::once(&p.instructions)
            .chain(&p.outputs)
            .map(|s| s.to_lowercase())
            .collect();
        let contains = |s: &str, markers: &[&str]| {
            let identity = s.trim().to_lowercase();
            !identity.is_empty()
                && texts
                    .iter()
                    .any(|text| reveals_identity(text, &identity, markers))
        };
        Ok(i.source_blind
            && !self
                .run
                .proposal
                .as_ref()
                .is_some_and(|id| contains(id.as_str(), &["proposal"]))
            && !i.outputs.iter().any(|o| {
                o.arm
                    .as_deref()
                    .is_some_and(|s| contains(s, &["arm", "variant"]))
                    || o.revision
                        .as_deref()
                        .is_some_and(|s| contains(s, &["revision", "rev", "commit", "version"]))
                    || contains(o.id.as_str(), &["output", "source"])
                    || o.subject_digest
                        .as_ref()
                        .is_some_and(|d| contains(d.as_str(), &["digest", "sha256"]))
                    || match &o.source {
                        Some(OutputSource::Session { step }) => {
                            contains(step.session_id.as_str(), &["session"])
                                || contains(step.entry_id.as_str(), &["entry"])
                        }
                        Some(OutputSource::Trial { run, step }) => {
                            contains(run.as_str(), &["run"]) || contains(step.as_str(), &["step"])
                        }
                        Some(OutputSource::Mcp { command, .. }) => {
                            contains(command.as_str(), &["command"])
                        }
                        None => false,
                    }
            }))
    }
    pub fn request(&self, index: usize, vote: u8) -> Result<Id, StorageError> {
        if vote >= self.run.rubric.judge.votes {
            return Err(invalid("unknown rubric vote"));
        }
        let digest = canonical_digest_or_text(&json!([
            self.run.project,
            self.run.id,
            self.instance(index)?.id,
            vote
        ]));
        Ok(Id::new(format!("judge-{digest}")).expect("sha256 id"))
    }
}

/// Compare whole identifiers. Opaque IDs and digests can disclose themselves, while short
/// labels such as A/B or 1/2 need an explicit identity marker in the evidence.
fn reveals_identity(text: &str, identity: &str, markers: &[&str]) -> bool {
    let delimiter = |c: char| !(c.is_alphanumeric() || matches!(c, '_' | '-'));
    let opaque = (identity.len() >= 8 && identity.contains(['-', '_']))
        || (identity.len() >= 7 && identity.bytes().all(|c| c.is_ascii_hexdigit()));
    text.match_indices(identity).any(|(start, matched)| {
        let before = &text[..start];
        let after = &text[start + matched.len()..];
        if before.ends_with(|c| !delimiter(c)) || after.starts_with(|c| !delimiter(c)) {
            return false;
        }
        // Accept ordinary prose and serialized "arm": "A", revision=1 and proposal id X.
        let mut words = before.rsplit(delimiter).filter(|s| !s.is_empty());
        let marker = match words.next() {
            Some("id") => words.next(),
            word => word,
        };
        opaque || marker.is_some_and(|word| markers.contains(&word))
    })
}

/// The concrete binding and effective options of the actual accounted attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgeBinding {
    pub catalog_model: Id,
    /// Exact upstream model selected and priced before dispatch.
    pub upstream_model: String,
    /// Concrete identity as reported by the provider, when supplied.
    pub reported_model: Option<String>,
    pub connection: Id,
    pub account_revision: Option<Revision>,
    pub endpoint_profile: String,
    pub effective_effort: Option<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Fail,
    Unclear,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Judgment {
    pub verdict: Verdict,
    pub reason: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Vote {
    pub blind: bool,
    pub request: Id,
    pub attempt: Id,
    pub binding: JudgeBinding,
    /// Ordered by the immutable source-output list (the presentation order is separately recorded).
    pub judgments: Vec<Judgment>,
    /// Malformed or truncated provider output is a grader error, retained outside pass/fail rates.
    pub grader_error: Option<String>,
}
pub fn recorded<T: DeserializeOwned>(
    read: &dyn EvalRead,
    project: &ProjectId,
    run: &Id,
    key: &str,
) -> Result<Option<T>, StorageError> {
    read.eval_evidence(project, run, key)?
        .map(|v| serde_json::from_value(v).map_err(|_| invalid("stored rubric evidence")))
        .transpose()
}
pub fn manifest(
    read: &dyn EvalRead,
    project: &ProjectId,
    run: &Id,
) -> Result<Manifest, StorageError> {
    recorded(read, project, run, "manifest")?.ok_or_else(|| invalid("unknown rubric run"))
}
pub fn vote_key(index: usize, vote: u8) -> String {
    format!("vote/{index}/{vote}")
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VoteSplit {
    pub passed: u8,
    pub failed: u8,
    pub unclear: u8,
}
impl VoteSplit {
    pub fn majority(&self, expected: u8) -> Option<Verdict> {
        [
            (self.passed, Verdict::Pass),
            (self.failed, Verdict::Fail),
            (self.unclear, Verdict::Unclear),
        ]
        .into_iter()
        .find(|(n, _)| *n > expected / 2)
        .map(|(_, v)| v)
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Calibration {
    pub agreed: i64,
    pub labeled: i64,
    pub given_blind: i64,
    pub agreement_rate: Option<f64>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InstanceReport {
    pub rubric: Rubric,
    pub population: String,
    pub population_size: u32,
    pub sample_size: usize,
    pub instance: Id,
    pub outputs: Vec<Id>,
    pub blind: bool,
    pub votes: Vec<Vote>,
    pub splits: Vec<VoteSplit>,
    pub configuration: Option<String>,
    pub calibration: Calibration,
    /// Eligibility of the measurement only. The proposal gate owns the comparison and decision.
    pub gate_eligible: bool,
}

/// Read from the same snapshot/transaction that decides the proposal, including current human labels.
pub fn report(
    read: &dyn EvalRead,
    project: &ProjectId,
    run: &Id,
    index: usize,
) -> Result<InstanceReport, StorageError> {
    report_for(read, &manifest(read, project, run)?, index)
}
pub(super) fn report_for(
    read: &dyn EvalRead,
    m: &Manifest,
    index: usize,
) -> Result<InstanceReport, StorageError> {
    report_with_agreement(read, m, index, |project, configuration| {
        read.rubric_agreement(project, configuration)
    })
}

pub(super) fn report_with_agreement(
    read: &dyn EvalRead,
    m: &Manifest,
    index: usize,
    mut agreement: impl FnMut(&ProjectId, &str) -> Result<(i64, i64, i64), StorageError>,
) -> Result<InstanceReport, StorageError> {
    let instance = m.instance(index)?;
    let mut votes = Vec::<Vote>::new();
    let expected = m.run.rubric.judge.votes;
    let mut splits = vec![VoteSplit::default(); instance.outputs.len()];
    for ordinal in 0..expected {
        if let Some(vote) =
            recorded::<Vote>(read, &m.run.project, &m.run.id, &vote_key(index, ordinal))?
        {
            for (split, judgment) in splits.iter_mut().zip(&vote.judgments) {
                match judgment.verdict {
                    Verdict::Pass => split.passed += 1,
                    Verdict::Fail => split.failed += 1,
                    Verdict::Unclear => split.unclear += 1,
                }
            }
            votes.push(vote);
        }
    }
    let blind = m.blind(index)? && votes.iter().all(|v| v.blind);
    let configuration = votes
        .first()
        .filter(|first| {
            votes.len() == usize::from(expected)
                && votes.iter().all(|v| {
                    v.grader_error.is_none()
                        && v.judgments.len() == splits.len()
                        && v.binding == first.binding
                })
        })
        .map(|v| {
            canonical_digest_or_text(&json!([
                "rubric-ballot-v1",
                m.run.rubric,
                v.binding,
                instance.outputs.len()
            ]))
        });
    let (agreed, labeled, given_blind) = match &configuration {
        Some(config) => agreement(&m.run.project, config)?,
        None => (0, 0, 0),
    };
    Ok(InstanceReport {
        rubric: m.run.rubric.clone(),
        population: m.run.population.clone(),
        population_size: m.run.population_size,
        sample_size: m.run.sample.len(),
        instance: instance.id.clone(),
        outputs: instance.outputs.iter().map(|o| o.id.clone()).collect(),
        blind,
        votes,
        gate_eligible: blind
            && labeled > 0
            && splits
                .iter()
                .all(|s| matches!(s.majority(expected), Some(Verdict::Pass | Verdict::Fail))),
        splits,
        configuration,
        calibration: Calibration {
            agreed,
            labeled,
            given_blind,
            agreement_rate: (labeled > 0).then(|| agreed as f64 / labeled as f64),
        },
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HumanLabel {
    /// Index in the blind presentation, never an arm name.
    pub position: usize,
    pub judgment: Judgment,
    pub given_blind: bool,
}

/// Record one person's verdict on a sampled output. The first label of each output counts once.
/// Disclose explicitly unblinded human judgments. An unblinded model verdict cannot calibrate others.
pub fn calibrate(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    run: &Id,
    index: usize,
    label: HumanLabel,
) -> Result<(), StorageError> {
    let project = ctx.project_id().ok_or(StorageError::ScopeDenied)?;
    if ctx.principal_kind() != PrincipalKind::Human
        || tx.actors().actor_kind(ctx.principal())? != Some(PrincipalKind::Human)
        || ctx.store_id() != &tx.store().store_id
        || ctx.restore_epoch().get() != tx.store().restore_epoch
        || !tx
            .projects()
            .project(project)?
            .is_some_and(|p| p.lifecycle == crate::ports::storage::ACTIVE)
    {
        return Err(StorageError::ScopeDenied);
    }
    let m = manifest(tx.evals(), project, run)?;
    let count = m.instance(index)?.outputs.len();
    if label.position >= count
        || label.judgment.reason.trim().is_empty()
        || label.judgment.reason.len() > 4096
    {
        return Err(invalid("invalid human rubric judgment"));
    }
    let output = if m.reversed[index] {
        count - 1 - label.position
    } else {
        label.position
    };
    let report = report_for(tx.evals(), &m, index)?;
    let key = format!("human/{index}/{output}");
    let blind = label.given_blind && report.blind;
    let body = json!({"person":ctx.principal(),"judgment":label.judgment,"given_blind":blind});
    if let Some(existing) = tx.evals().eval_evidence(project, run, &key)? {
        return if existing == body {
            Ok(())
        } else {
            Err(invalid("rubric output already labeled"))
        };
    }
    // Incomplete or mixed-configuration votes have no judge verdict to calibrate.
    let config = report
        .configuration
        .ok_or_else(|| invalid("rubric votes incomplete or incomparable"))?;
    let majority = report.splits[output].majority(m.run.rubric.judge.votes);
    tx.evals().insert_eval_evidence(&EvalEvidence {
        run_id: run.clone(),
        project_id: project.clone(),
        key,
        body,
        calibration: majority
            .filter(|_| report.blind)
            .map(|verdict| (config, verdict == label.judgment.verdict, blind)),
    })
}

pub fn encode<T: Serialize>(v: &T) -> Result<Value, StorageError> {
    serde_json::to_value(v).map_err(|_| invalid("invalid rubric evidence"))
}
