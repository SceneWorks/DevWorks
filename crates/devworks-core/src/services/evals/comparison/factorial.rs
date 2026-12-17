//! Report paired contrasts on independent, host-verified case lineages. This
//! analysis cannot install a harness, admit an adapter, or qualify a proposal.
use super::{Digest, Id, StorageError, invalid, rsi};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub struct Case<const N: usize> {
    pub identity: Digest,
    pub lineage: Digest,
    pub workflow: Id,
    pub critical: bool,
    pub arms: [rsi::Observation; N],
}

type Contrast<const N: usize> = (&'static str, [i8; N]);
const ADAPTER: [Contrast<4>; 5] = [
    ("harnessOnBase", [-1, 1, 0, 0]),
    ("adapterOnBaseline", [-1, 0, 1, 0]),
    ("combined", [-1, 0, 0, 1]),
    ("harnessOnAdapter", [0, 0, -1, 1]),
    ("interaction", [1, -1, -1, 1]),
];
pub const POLICY_PAIRS: [(&str, usize, usize); 4] =
    [("B-A", 0, 1), ("C-B", 1, 2), ("D-C", 2, 3), ("E-A", 0, 4)];

/// Arm order is current, planning, planning with context, planning with context
/// and guarded actions, and current with guarded actions. Keep incomplete
/// pairs visible so an unmeasured outcome cannot appear as a tie.
pub fn assess_policies(
    cases: &[Case<5>],
    limits: &rsi::Limits,
    diagnostic: bool,
) -> Result<Value, StorageError> {
    let contrasts = POLICY_PAIRS.map(|(name, baseline, treatment)| {
        let mut coefficients = [0; 5];
        coefficients[baseline] = -1;
        coefficients[treatment] = 1;
        (name, coefficients)
    });
    let mut report = assess(cases, limits, &contrasts, diagnostic, true)?;
    for (name, _, _) in POLICY_PAIRS {
        let result = &report["contrasts"][name];
        let quality = result["qualityDelta"]["lower"].as_f64();
        let resource = result["resourceDelta"]["upper"].as_f64();
        let covered = report["byWorkflow"]
            .as_object()
            .is_some_and(|groups| groups.values().all(|group| group[name]["complete"] == true));
        let protected = report["byWorkflow"].as_object().is_some_and(|groups| {
            groups.values().all(|group| {
                group[name]["qualityDelta"]["lower"]
                    .as_f64()
                    .is_some_and(|lower| lower >= -limits.subgroup_noninferiority)
            })
        });
        let better = quality.is_some_and(|lower| {
            (lower >= limits.min_quality_gain
                && resource.is_some_and(|upper| upper <= limits.max_mean_increase))
                || (lower >= -limits.quality_noninferiority
                    && result["successAdjustedSaving"]["lower"]
                        .as_f64()
                        .is_some_and(|saving| saving >= limits.min_saving))
        });
        let conclusion = if result["criticalLosses"].as_u64().is_some_and(|n| n > 0) {
            "criticalRegression"
        } else if diagnostic {
            "diagnostic"
        } else if result["complete"] == true && covered && protected && better {
            "demonstratedImprovement"
        } else {
            "noDemonstratedImprovement"
        };
        report["contrasts"][name]["conclusion"] = json!(conclusion);
    }
    Ok(report)
}

/// Arm order is old harness, new harness, old with adapter, new with adapter.
/// The interaction is the change in harness effect after enabling the adapter.
/// Every arm must have a scored outcome, including a measured failure.
pub fn assess_adapter(
    cases: &[Case<4>],
    limits: &rsi::Limits,
    diagnostic: bool,
) -> Result<Value, StorageError> {
    if cases
        .iter()
        .any(|case| case.arms.iter().any(|arm| arm.passed.is_none()))
    {
        return Err(invalid("A comparison arm has no verified outcome"));
    }
    assess(cases, limits, &ADAPTER, diagnostic, false)
}

fn summarize<const N: usize>(
    rows: &[&Case<N>],
    limits: &rsi::Limits,
    contrasts: &[Contrast<N>],
    alpha: f64,
    adjust_savings: bool,
) -> Value {
    let mut result = json!({});
    for (key, coefficients) in contrasts {
        let mut quality = vec![];
        let mut cost = vec![];
        let mut adjusted = vec![];
        let pair = adjust_savings
            .then(|| {
                coefficients
                    .iter()
                    .position(|&n| n == -1)
                    .zip(coefficients.iter().position(|&n| n == 1))
            })
            .flatten();
        let mut wins = 0;
        let mut losses = 0;
        let mut critical_losses = 0;
        let mut over_cap = 0;
        let mut basis = BTreeSet::new();
        for row in rows {
            let mut q = Some(0i32);
            let mut c = Some(0i128);
            let mut excess = false;
            for (coefficient, arm) in coefficients.iter().zip(&row.arms).filter(|(k, _)| **k != 0) {
                q = q
                    .zip(arm.passed)
                    .map(|(v, p)| v + i32::from(*coefficient) * i32::from(p));
                c = c
                    .zip(arm.resource)
                    .map(|(v, n)| v + i128::from(*coefficient) * i128::from(n));
                excess |= arm
                    .resource
                    .is_some_and(|n| n > u64::from(limits.max_resource));
                basis.insert(arm.price_basis.as_deref());
            }
            if let Some(delta) = q {
                quality.push(f64::from(delta));
                wins += usize::from(delta > 0);
                losses += usize::from(delta < 0);
                critical_losses += usize::from(row.critical && delta < 0);
            }
            if excess {
                over_cap += 1;
            }
            if let Some(delta) = c {
                cost.push(delta as f64);
                if let Some((baseline, treatment)) = pair
                    && q.is_some()
                    && let (Some(before), Some(after), Some(passed)) = (
                        row.arms[baseline].resource,
                        row.arms[treatment].resource,
                        row.arms[treatment].passed,
                    )
                {
                    adjusted.push(
                        before as f64 - rsi::success_adjusted_cost(before, after, passed) as f64,
                    );
                }
            }
        }
        let mass = coefficients
            .iter()
            .filter(|n| **n > 0)
            .map(|n| f64::from(*n))
            .sum::<f64>();
        let comparable = basis.len() == 1
            && (!matches!(limits.resource, rsi::Resource::PricedMicroUsd)
                || !basis.contains(&None));
        let resource_delta = if comparable && over_cap == 0 {
            rsi::interval(&cost, mass * f64::from(limits.max_resource), alpha)
        } else {
            None
        };
        result[*key] = json!({"qualityDelta":rsi::interval(&quality,mass,alpha),"resourceDelta":resource_delta,
            "wins":wins,"losses":losses,"ties":quality.len()-wins-losses,"criticalLosses":critical_losses,
            "qualityPairs":quality.len(),"resourcePairs":cost.len(),"total":rows.len(),
            "overCap":over_cap,"comparablePrices":comparable,
            "complete":quality.len()==rows.len() && cost.len()==rows.len() && comparable && over_cap==0 && rows.len()>=limits.min_pairs});
        if adjust_savings {
            result[*key]["successAdjustedSaving"] = json!(if comparable && over_cap == 0 {
                rsi::interval(&adjusted, f64::from(limits.max_resource), alpha)
            } else {
                None
            });
        }
    }
    result
}

fn assess<const N: usize>(
    cases: &[Case<N>],
    limits: &rsi::Limits,
    contrasts: &[Contrast<N>],
    diagnostic: bool,
    adjust_savings: bool,
) -> Result<Value, StorageError> {
    rsi::validate_limits(limits)?;
    if cases.is_empty() || cases.len() > super::MAX_RUNS_PER_ARM {
        return Err(invalid("invalid paired case count"));
    }
    let (mut identities, mut lineages, mut receipts) =
        (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    let mut details = vec![];
    for row in cases {
        if !identities.insert(row.identity.as_str())
            || !lineages.insert(row.lineage.as_str())
            || row
                .arms
                .iter()
                .any(|a| !receipts.insert(a.receipt.as_str()))
        {
            return Err(invalid(
                "paired comparison repeats a case, lineage or receipt",
            ));
        }
        groups.entry(row.workflow.as_str()).or_default().push(row);
        details.push(
            json!({"identity":row.identity,"lineage":row.lineage,"workflow":row.workflow,
            "critical":row.critical,"arms":row.arms.as_slice()}),
        );
    }
    // Simultaneous distribution-free bounds across the measured outcomes, every
    // contrast and each published workflow. No retuning on the sealed cohort.
    let metrics = if adjust_savings { 3 } else { 2 };
    let alpha = (1. - limits.confidence) / (metrics * contrasts.len() * (1 + groups.len())) as f64;
    let mut by_workflow = json!({});
    for (name, rows) in groups {
        by_workflow[name] = summarize(&rows, limits, contrasts, alpha, adjust_savings);
    }
    Ok(json!({"diagnostic":diagnostic,"adoptionAuthorized":false,
        "resource":limits.resource,"confidence":limits.confidence,"cases":details,
        "contrasts":summarize(&cases.iter().collect::<Vec<_>>(),limits,contrasts,alpha,adjust_savings),
        "byWorkflow":by_workflow}))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn limits() -> rsi::Limits {
        rsi::Limits {
            resource: rsi::Resource::Calls,
            max_resource: 100,
            max_mean_increase: 1.,
            min_saving: 1.,
            min_quality_gain: 0.05,
            quality_noninferiority: 0.01,
            subgroup_noninferiority: 0.01,
            confidence: 0.95,
            min_pairs: 2,
        }
    }
    fn sample(i: u8) -> Case<4> {
        let d = |n: u8| Digest::try_from(format!("{:064x}", i * 10 + n)).unwrap();
        Case {
            identity: d(0),
            lineage: d(1),
            workflow: Id::new("debugging").unwrap(),
            critical: true,
            arms: std::array::from_fn(|n| rsi::Observation {
                receipt: d(n as u8 + 2),
                passed: Some(n > 0),
                budget_exhausted: false,
                resource: Some([10, 8, 9, 5][n]),
                price_basis: None,
            }),
        }
    }
    #[test]
    fn factorial_preserves_interaction_and_never_authorizes_diagnostic_adoption() {
        let rows = [sample(0), sample(1)];
        let r = assess_adapter(&rows, &limits(), true).unwrap();
        assert_eq!(r["contrasts"]["interaction"]["qualityDelta"]["mean"], -1.);
        assert_eq!(r["contrasts"]["interaction"]["resourceDelta"]["mean"], -2.);
        assert_eq!(r["contrasts"]["combined"]["wins"], 2);
        assert_eq!(r["adoptionAuthorized"], false);
    }
    #[test]
    fn factorial_accepts_a_measured_loss_and_refuses_an_unscored_arm() {
        let mut rows = [sample(0), sample(1)];
        rows[1].arms[3].passed = Some(false);
        let report = assess_adapter(&rows, &limits(), true).unwrap();
        assert_eq!(report["contrasts"]["harnessOnAdapter"]["losses"], 1);
        assert_eq!(report["contrasts"]["harnessOnAdapter"]["qualityPairs"], 2);
        rows[1].arms[3].passed = None;
        assert!(assess_adapter(&rows, &limits(), true).is_err());
        assert!(assess_adapter(&rows, &limits(), false).is_err());
    }
    #[test]
    fn factorial_exposes_missing_usage_and_refuses_duplicate_arms() {
        let mut rows = [sample(0), sample(1)];
        rows[1].arms[3].resource = None;
        let r = assess_adapter(&rows, &limits(), false).unwrap();
        assert_eq!(r["contrasts"]["combined"]["complete"], false);
        assert_eq!(r["contrasts"]["combined"]["resourcePairs"], 1);
        rows[1].arms[3] = rows[1].arms[1].clone();
        assert!(assess_adapter(&rows, &limits(), false).is_err());
    }

    #[test]
    fn policy_contrasts_keep_arm_order_and_report_missing_pairs() {
        let rows = [0_u8, 1].map(|case| Case {
            identity: Digest::try_from(format!("{:064x}", case * 10)).unwrap(),
            lineage: Digest::try_from(format!("{:064x}", case * 10 + 1)).unwrap(),
            workflow: Id::new("dreaming").unwrap(),
            critical: true,
            arms: std::array::from_fn(|arm| rsi::Observation {
                receipt: Digest::try_from(format!("{:064x}", usize::from(case) * 10 + arm + 2))
                    .unwrap(),
                passed: [Some(true), Some(false), Some(true), None, Some(true)][arm],
                budget_exhausted: false,
                resource: Some([10, 11, 9, 5, 4][arm]),
                price_basis: None,
            }),
        });
        let report = assess_policies(&rows, &limits(), true).unwrap();
        assert_eq!(report["contrasts"]["B-A"]["criticalLosses"], 2);
        assert_eq!(report["contrasts"]["C-B"]["wins"], 2);
        assert_eq!(report["contrasts"]["D-C"]["qualityPairs"], 0);
        assert_eq!(report["contrasts"]["D-C"]["complete"], false);
        assert_eq!(
            report["byWorkflow"]["dreaming"]["E-A"]["resourceDelta"]["mean"],
            -6.
        );
        assert_eq!(report["adoptionAuthorized"], false);
    }

    #[test]
    fn policy_contrasts_do_not_reward_cheaper_failures() {
        let rows: Vec<_> = (0..200)
            .map(|case| {
                let digest = |i| Digest::try_from(format!("{:064x}", case * 10 + i)).unwrap();
                Case {
                    identity: digest(0),
                    lineage: digest(1),
                    workflow: Id::new("implementation").unwrap(),
                    critical: false,
                    arms: std::array::from_fn(|i| rsi::Observation {
                        receipt: digest(i + 2),
                        passed: Some(false),
                        budget_exhausted: false,
                        resource: Some([90, 10, 15, 8, 9][i]),
                        price_basis: None,
                    }),
                }
            })
            .collect();
        let mut controls = limits();
        controls.quality_noninferiority = 0.5;
        controls.subgroup_noninferiority = 0.5;
        let report = assess_policies(&rows, &controls, false).unwrap();
        let improvement = &report["contrasts"]["B-A"];
        assert_eq!(improvement["resourceDelta"]["mean"], -80.);
        assert_eq!(improvement["successAdjustedSaving"]["mean"], 0.);
        assert_eq!(improvement["conclusion"], "noDemonstratedImprovement");
        assert_eq!(
            report["contrasts"]["C-B"]["successAdjustedSaving"]["mean"],
            -5.
        );
    }
}
