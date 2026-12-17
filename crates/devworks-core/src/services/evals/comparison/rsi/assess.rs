use super::{Case, Limits, Plan, Resource, digest, invalid, trial};
use crate::{
    ports::storage::StorageError, protocol::provider::Digest,
    services::evals::task_qualification::TrialOutcome,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Observation {
    pub receipt: Digest,
    pub passed: Option<bool>,
    pub budget_exhausted: bool,
    pub resource: Option<u64>,
    pub price_basis: Option<String>,
}
pub(super) fn observation(
    r: &trial::TrialReceipt,
    usage: &Value,
    metric: Resource,
) -> Result<Observation, StorageError> {
    let outcome = r
        .outcome
        .as_ref()
        .ok_or_else(|| invalid("sealed trial has no typed outcome"))?;
    outcome
        .validate()
        .map_err(|_| invalid("invalid sealed trial outcome"))?;
    if let TrialOutcome::BudgetExhausted { budget_limit, .. }
    | TrialOutcome::Completed { budget_limit, .. } = outcome
        && *budget_limit != r.configuration.max_turns
    {
        return Err(invalid("outcome budget differs from native trial controls"));
    }
    let (passed, budget_exhausted) = match &r.outcome {
        Some(TrialOutcome::BudgetExhausted { .. }) => (Some(false), true),
        Some(TrialOutcome::Completed { .. }) if r.unavailable.is_none() => (r.passed, false),
        Some(
            TrialOutcome::InfrastructureFailure { .. }
            | TrialOutcome::Cancelled { .. }
            | TrialOutcome::Completed { .. },
        ) => (None, false),
        _ => return Err(invalid("contaminated or untyped sealed trial")),
    };
    let totals = &usage["totals"];
    let n = |k: &str| totals[k].as_u64();
    let basis = totals["priceBasis"].as_str();
    let resource = if usage["attributionComplete"] != true {
        None
    } else {
        match metric {
            Resource::Calls => n("calls"),
            Resource::ElapsedMs => n("elapsedMs"),
            Resource::LocalInferenceMs => n("localInferenceMs"),
            Resource::Tokens => n("inputTokens").and_then(|v| v.checked_add(n("outputTokens")?)),
            Resource::PricedMicroUsd
                if matches!(
                    basis,
                    Some(
                        "ReportedCharge"
                            | "ConfiguredEstimate"
                            | "OfficialEstimate"
                            | "SubscriptionApiEquivalent"
                            | "LocalFree"
                    )
                ) =>
            {
                n("pricedMicroUsd")
            }
            Resource::PricedMicroUsd => None,
        }
    };
    Ok(Observation {
        receipt: digest("eval-native-trial-receipt-v1", r)?,
        passed,
        budget_exhausted,
        resource,
        price_basis: matches!(metric, Resource::PricedMicroUsd)
            .then(|| basis.map(str::to_owned))
            .flatten(),
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Change {
    /// Candidate pass minus control pass, and control resource minus candidate resource.
    pub quality: Option<i8>,
    pub saving: Option<i128>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CaseResult {
    pub case: Case,
    pub arms: [Observation; 3],
    pub original: Change,
    pub incumbent: Change,
}
impl CaseResult {
    pub(super) fn new(case: Case, arms: [Observation; 3]) -> Self {
        let change = |base: &Observation| Change {
            quality: base
                .passed
                .zip(arms[2].passed)
                .map(|(b, c)| i8::from(c) - i8::from(b)),
            saving: base
                .resource
                .zip(arms[2].resource)
                .filter(|_| base.price_basis == arms[2].price_basis)
                .map(|(b, c)| i128::from(b) - i128::from(c)),
        };
        Self {
            case,
            original: change(&arms[0]),
            incumbent: change(&arms[1]),
            arms,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Interval {
    pub mean: f64,
    pub lower: f64,
    pub upper: f64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Path {
    Quality,
    Efficiency,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub planned: usize,
    pub covered: usize,
    pub wins: usize,
    pub losses: usize,
    pub quality: Option<Interval>,
    pub saving: Option<Interval>,
    pub success_adjusted_saving: Option<Interval>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Contrast {
    pub overall: Summary,
    pub success_adjusted_saving: Option<Interval>,
    pub workflows: BTreeMap<String, Summary>,
    pub critical_losses: usize,
    pub path: Option<Path>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub preregistration: Digest,
    /// This native route sends no provider RNG seed. Each case fixes its fixture and repetition.
    pub provider_seed: Option<u64>,
    pub qualified: bool,
    pub cases: Vec<CaseResult>,
    pub original: Contrast,
    pub incumbent: Contrast,
}

// Independent unit = one previously unseen lineage. Both observations are bounded by
// the preregistered cap. Hoeffding's two-sided interval also guards zero variance.
pub(in crate::services::evals::comparison) fn interval(
    values: &[f64],
    cap: f64,
    alpha: f64,
) -> Option<Interval> {
    if values.is_empty() {
        return None;
    }
    let n = values.len() as f64;
    let mean = values.iter().sum::<f64>() / n;
    let half = cap * (2. * (2. / alpha).ln() / n).sqrt();
    Some(Interval {
        mean,
        lower: (mean - half).max(-cap),
        upper: (mean + half).min(cap),
    })
}

fn summarize(cases: &[&CaseResult], base: usize, limits: &Limits, alpha: f64) -> Summary {
    let mut quality = Vec::new();
    let mut saving = Vec::new();
    let mut conservative = Vec::new();
    let basis = cases
        .first()
        .and_then(|c| c.arms[base].price_basis.as_ref());
    let comparable = cases.iter().all(|c| {
        c.arms[base].price_basis.as_ref() == basis && c.arms[2].price_basis.as_ref() == basis
    });
    let mut wins = 0;
    let mut losses = 0;
    for c in cases {
        let (b, t) = (&c.arms[base], &c.arms[2]);
        if let (Some(before), Some(after)) = (b.passed, t.passed) {
            let delta = f64::from(u8::from(after)) - f64::from(u8::from(before));
            wins += usize::from(delta > 0.);
            losses += usize::from(delta < 0.);
            quality.push(delta);
            if let (Some(x), Some(y)) = (b.resource, t.resource)
                && x.max(y) <= u64::from(limits.max_resource)
                && comparable
            {
                let delta = x as f64 - y as f64;
                saving.push(delta);
                conservative.push(x as f64 - super::success_adjusted_cost(x, y, after) as f64);
            }
        }
    }
    Summary {
        planned: cases.len(),
        covered: saving.len(),
        wins,
        losses,
        quality: interval(&quality, 1., alpha),
        saving: interval(&saving, f64::from(limits.max_resource), alpha),
        success_adjusted_saving: interval(&conservative, f64::from(limits.max_resource), alpha),
    }
}

fn contrast(cases: &[CaseResult], base: usize, limits: &Limits) -> Contrast {
    let mut by_workflow: BTreeMap<String, Vec<&CaseResult>> = BTreeMap::new();
    for c in cases {
        by_workflow
            .entry(c.case.workflow.as_str().to_owned())
            .or_default()
            .push(c);
    }
    // Simultaneous intervals over both controls, overall quality, cost, and each subgroup.
    let alpha = (1. - limits.confidence) / (2. * (3. + 2. * by_workflow.len() as f64));
    let workflows: BTreeMap<_, _> = by_workflow
        .into_iter()
        .map(|(k, v)| (k, summarize(&v, base, limits, alpha)))
        .collect();
    let all: Vec<_> = cases.iter().collect();
    let overall = summarize(&all, base, limits, alpha);
    let critical_losses = cases
        .iter()
        .filter(|c| {
            c.case.critical && c.arms[base].passed == Some(true) && c.arms[2].passed == Some(false)
        })
        .count();
    let supported = critical_losses == 0
        && overall.covered == overall.planned
        && overall.covered >= limits.min_pairs
        && workflows.values().all(|s| {
            s.quality
                .as_ref()
                .is_some_and(|i| i.lower >= -limits.subgroup_noninferiority)
        });
    let success_adjusted_saving = overall.success_adjusted_saving.clone();
    let path = match (&overall.quality, &overall.saving) {
        (Some(q), Some(s))
            if supported
                && q.lower >= limits.min_quality_gain
                && s.lower >= -limits.max_mean_increase =>
        {
            Some(Path::Quality)
        }
        (Some(q), _)
            if supported
                && q.lower >= -limits.quality_noninferiority
                && success_adjusted_saving
                    .as_ref()
                    .is_some_and(|s| s.lower >= limits.min_saving) =>
        {
            Some(Path::Efficiency)
        }
        _ => None,
    };
    Contrast {
        overall,
        success_adjusted_saving,
        workflows,
        critical_losses,
        path,
    }
}

pub(super) fn report(plan: &Plan, cases: Vec<CaseResult>) -> Result<Report, StorageError> {
    let original = contrast(&cases, 0, &plan.limits);
    let incumbent = contrast(&cases, 1, &plan.limits);
    Ok(Report {
        provider_seed: None,
        preregistration: digest(super::PLAN, plan)?,
        qualified: original.path.is_some() && incumbent.path.is_some(),
        original,
        incumbent,
        cases,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Id;
    fn fixture() -> (Vec<CaseResult>, Limits) {
        let limits = Limits {
            resource: Resource::Calls,
            max_resource: 10,
            max_mean_increase: 3.,
            min_saving: 1.,
            min_quality_gain: 0.1,
            quality_noninferiority: 0.22,
            subgroup_noninferiority: 0.25,
            confidence: 0.95,
            min_pairs: 32,
        };
        let rows = (0..512)
            .map(|i| {
                let digest = Digest::try_from(format!("{i:064x}")).unwrap();
                let case = Case {
                    identity: digest.clone(),
                    lineage: digest.clone(),
                    snapshot: digest.clone(),
                    fixture: digest.clone(),
                    measurement: digest.clone(),
                    check: Id::new("check").unwrap(),
                    critical: true,
                    workflow: Id::new(if i % 2 == 0 { "review" } else { "coding" }).unwrap(),
                    repetition: 1,
                    runs: std::array::from_fn(|a| Id::new(format!("trial-{i}-{a}")).unwrap()),
                };
                let arms = std::array::from_fn(|a| Observation {
                    receipt: digest.clone(),
                    passed: Some(true),
                    budget_exhausted: false,
                    resource: Some(if a == 2 { 2 } else { 8 }),
                    price_basis: None,
                });
                CaseResult::new(case, arms)
            })
            .collect();
        (rows, limits)
    }

    #[test]
    fn both_paths_require_paired_support_and_complete_usage() {
        let (mut rows, limits) = fixture();
        assert!(matches!(
            contrast(&rows, 1, &limits).path,
            Some(Path::Efficiency)
        ));
        for r in &mut rows {
            r.arms[0].passed = Some(false);
            r.arms[0].resource = Some(2);
        }
        assert!(matches!(
            contrast(&rows, 0, &limits).path,
            Some(Path::Quality)
        ));
        assert!(contrast(&rows[..4], 0, &limits).path.is_none());
        rows[0].arms[2].resource = None;
        let result = contrast(&rows, 1, &limits);
        assert_eq!(result.overall.covered, 511);
        assert!(result.path.is_none());
        rows[1].arms[2].passed = None;
        assert_eq!(contrast(&rows, 0, &limits).overall.covered, 510);
    }

    #[test]
    fn equal_aggregates_cannot_hide_critical_losses_or_cheap_failures() {
        let (mut rows, limits) = fixture();
        rows[0].arms[2].passed = Some(false);
        rows[1].arms[1].passed = Some(false);
        let result = contrast(&rows, 1, &limits);
        assert_eq!(result.overall.quality.unwrap().mean, 0.);
        assert_eq!(result.critical_losses, 1);
        assert!(result.path.is_none());
        for r in &mut rows {
            r.arms[2].passed = Some(false);
            r.arms[1].passed = Some(false);
        }
        let result = contrast(&rows, 1, &limits);
        assert!(result.overall.saving.unwrap().lower > limits.min_saving);
        assert!(result.path.is_none());
    }

    #[test]
    fn resource_intervals_share_coverage_and_refuse_mixed_monetary_bases() {
        let (mut rows, mut limits) = fixture();
        rows[0].arms[1].resource = Some(u64::MAX);
        rows[1].arms[1].resource = None;
        rows[2].arms[1].passed = None;
        let partial = contrast(&rows, 1, &limits);
        assert_eq!(partial.overall.covered, 509);
        assert_eq!(
            partial.overall.saving.unwrap().mean,
            partial.success_adjusted_saving.unwrap().mean
        );
        assert!(partial.path.is_none());
        limits.resource = Resource::PricedMicroUsd;
        for (i, row) in rows.iter_mut().enumerate() {
            for arm in &mut row.arms {
                arm.price_basis = Some(
                    if i == 3 {
                        "SubscriptionApiEquivalent"
                    } else {
                        "ReportedCharge"
                    }
                    .into(),
                );
            }
        }
        let mixed = contrast(&rows, 1, &limits);
        assert!(
            mixed.overall.saving.is_none()
                && mixed.success_adjusted_saving.is_none()
                && mixed.path.is_none()
        );
    }
}
