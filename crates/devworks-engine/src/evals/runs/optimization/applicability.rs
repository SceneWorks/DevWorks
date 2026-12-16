//! Scope is trained only on matched trials, once per candidate revision. The same
//! contexts and fallback are applied to independent validation and sealed fixtures.
use super::*;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GroupEvidence {
    context: DecisionContext,
    pairs: usize,
    wins: usize,
    losses: usize,
    mean_saving: f64,
    quality_interval: [f64; 2],
    saving_interval: Option<[f64; 2]>,
    supported: bool,
}

pub(super) fn context(input: &Input, c: &Contract) -> Option<DecisionContext> {
    Some(DecisionContext {
        project: input.case.origin.clone(),
        model: c.request.model.clone(),
        family: input.workflow.clone(),
        phase: input.phase.clone()?,
        role: input.role.clone()?,
    })
}

pub(super) fn eligible(scope: &FrozenScope, i: &Input, c: &Contract, transfer: bool) -> bool {
    context(i, c).is_some_and(|mut ctx| {
        if transfer {
            ctx.project = c.request.project.clone();
        }
        scope.allows(&ctx)
    })
}

fn compare(
    contexts: &[Option<DecisionContext>],
    base: &Score,
    candidate: &Score,
    limits: &rsi::Limits,
) -> Vec<GroupEvidence> {
    let mut groups = Vec::new();
    for context in contexts.iter().flatten() {
        if groups.iter().any(|g: &GroupEvidence| &g.context == context) {
            continue;
        }
        let mut wins = 0;
        let mut losses = 0;
        let mut within_cap = true;
        let mut saving = 0i128;
        let mut pairs = 0;
        for (i, _) in contexts
            .iter()
            .enumerate()
            .filter(|(_, c)| c.as_ref() == Some(context))
        {
            pairs += 1;
            wins += usize::from(candidate.passed[i] && !base.passed[i]);
            losses += usize::from(!candidate.passed[i] && base.passed[i]);
            within_cap &=
                base.resource[i].max(candidate.resource[i]) <= u64::from(limits.max_resource);
            let delta = i128::from(base.resource[i]) - i128::from(candidate.resource[i]);
            saving += if candidate.passed[i] {
                delta
            } else {
                delta.min(0)
            };
        }
        let n = pairs as f64;
        let mean_saving = saving as f64 / n;
        let quality = (wins as f64 - losses as f64) / n;
        let half = (2.0 * (2.0 / (1.0 - limits.confidence)).ln() / n).sqrt();
        let cap = f64::from(limits.max_resource);
        groups.push(GroupEvidence {
            context: context.clone(),
            pairs,
            wins,
            losses,
            mean_saving,
            quality_interval: [(quality - half).max(-1.0), (quality + half).min(1.0)],
            saving_interval: within_cap.then_some([
                (mean_saving - cap * half).max(-cap),
                (mean_saving + cap * half).min(cap),
            ]),
            supported: pairs >= limits.min_pairs
                && within_cap
                && losses == 0
                && (quality >= limits.min_quality_gain && mean_saving >= -limits.max_mean_increase
                    || mean_saving >= limits.min_saving),
        });
    }
    groups
}

pub(super) fn freeze(
    variant: &mut Variant,
    contexts: &[Option<DecisionContext>],
    base: &Score,
    candidate: &mut Score,
    limits: &rsi::Limits,
) {
    variant.groups = compare(contexts, base, candidate, limits);
    // Legacy suites lack role/phase evidence. They retain their existing controlled trials
    // but cannot authorize delivery in any native context.
    if variant.groups.is_empty() {
        return;
    }
    let scope = FrozenScope {
        groups: variant
            .groups
            .iter()
            .filter(|g| g.supported)
            .map(|g| g.context.clone())
            .collect(),
    };
    for (i, context) in contexts.iter().enumerate() {
        if context.as_ref().is_none_or(|c| !scope.allows(c)) {
            candidate.passed[i] = base.passed[i];
            candidate.resource[i] = base.resource[i];
        }
    }
    variant.scope = Some(scope);
}

pub(super) fn validate(
    variant: &Variant,
    inputs: &[&Input],
    c: &Contract,
    base: &Score,
    candidate: &Score,
) -> (bool, Vec<GroupEvidence>) {
    let contexts: Vec<_> = inputs.iter().map(|i| context(i, c)).collect();
    let groups = compare(&contexts, base, candidate, &c.request.limits);
    let Some(scope) = &variant.scope else {
        return (true, groups);
    };
    (validated(scope, &groups, &c.request.project), groups)
}

fn validated(scope: &FrozenScope, groups: &[GroupEvidence], project: &ProjectId) -> bool {
    !scope.groups.is_empty()
        && scope
            .groups
            .iter()
            .all(|g| &g.project == project && groups.iter().any(|e| e.context == *g && e.supported))
}

/// Project-only ranking must not depend on the number or outcome of optional
/// transfer probes. Preserve all original receipts and observations in the journal.
pub(super) fn local_scores(score: &Score, local: &[usize]) -> Score {
    let mut out = score.clone();
    out.passed = local.iter().map(|i| score.passed[*i]).collect();
    out.resource = local.iter().map(|i| score.resource[*i]).collect();
    out.economics = local
        .iter()
        .filter_map(|i| score.economics.get(*i).cloned())
        .collect();
    out.trials = local
        .iter()
        .filter_map(|i| score.trials.get(*i).cloned())
        .collect();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn context(model: &str) -> DecisionContext {
        let id = |s: &str| Id::new(s).unwrap();
        DecisionContext {
            project: ProjectId(id("project")),
            model: id(model),
            family: id("issue"),
            phase: id("implementation"),
            role: id("worker"),
        }
    }
    #[test]
    fn applicability_accepts_frozen_dreaming_context_path() {
        let fixture = serde_json::from_value(json!({"source":"frozen","capturedAtMs":1,"task":"inspect changes","files":{},"readOnly":true,"checksPass":true,"reviewApproved":true,"grade":{"expectedAnswer":"done"}})).unwrap();
        let case = Case {
            path: "cases/train/dreaming/dreaming/dreaming/sweep.json".into(),
            check: Id::new("check").unwrap(),
            origin: context("model").project,
            frozen: FrozenTrial::freeze(fixture).unwrap(),
        };
        let input = split_case(case).unwrap();
        assert_eq!(input.split, Split::Train);
        assert_eq!(input.workflow.as_str(), "dreaming");
        assert_eq!(input.phase.unwrap().as_str(), "dreaming");
        assert_eq!(input.role.unwrap().as_str(), "dreaming");
    }

    fn score(passed: Vec<bool>) -> Score {
        let d = hash("control").unwrap();
        Score {
            economics: vec![],
            trials: vec![],
            resource: vec![1; passed.len()],
            passed,
            basis: None,
            settings: TrialSettings {
                models: d.clone(),
                tools: d.clone(),
                budgets: d.clone(),
                environment: d.clone(),
                other: d,
            },
        }
    }
    #[test]
    fn applicability_freezes_opposite_model_results_and_falls_back_on_unknown_inputs() {
        let a = context("a");
        let b = context("b");
        let cases = vec![
            Some(a.clone()),
            Some(a.clone()),
            Some(b.clone()),
            Some(b.clone()),
            None,
        ];
        let limits = rsi::Limits {
            resource: rsi::Resource::Calls,
            max_resource: 4,
            max_mean_increase: 0.0,
            min_saving: 1.0,
            min_quality_gain: 0.2,
            quality_noninferiority: 0.1,
            subgroup_noninferiority: 0.1,
            confidence: 0.95,
            min_pairs: 2,
        };
        let mut candidate = score(vec![true, true, false, false, false]);
        let base = score(vec![false, false, true, true, true]);
        let mut v = Variant {
            revision: SubjectRevision {
                revision: Revision::new(2).unwrap(),
                content: hash("edit").unwrap(),
            },
            policy: Default::default(),
            hypothesis: "improve".into(),
            replacement: Some("new".into()),
            scope: None,
            groups: vec![],
        };
        freeze(&mut v, &cases, &base, &mut candidate, &limits);
        let scope = v.scope.unwrap();
        assert_eq!(scope.groups, vec![a.clone()]);
        assert!(!scope.allows(&b));
        assert_eq!(candidate.passed, vec![true, true, true, true, true]);
        assert_eq!(v.groups[1].losses, 2);
        assert!(v.groups[0].quality_interval[0] < v.groups[0].quality_interval[1]);
        let mut transfer = v.groups[0].clone();
        transfer.context.project = ProjectId(Id::new("other").unwrap());
        let mut validation = vec![v.groups[0].clone(), transfer.clone()];
        assert!(validated(&scope, &validation, &a.project));
        assert!(!scope.allows(&transfer.context));
        validation[1].supported = false;
        assert!(validated(&scope, &validation, &a.project));
        validation[0].supported = false;
        assert!(!validated(&scope, &validation, &a.project));
        let observed = [
            score(vec![false, false, true]),
            score(vec![true, true, false]),
            score(vec![false, true, true]),
        ];
        let local = observed.each_ref().map(|s| local_scores(s, &[0, 1]));
        assert_eq!(super::super::drive::choose(&local, &limits).0, Some(0));
        assert_eq!(observed[1].passed, vec![true, true, false]);
        assert!(!validated(&scope, &[], &a.project));
        assert_ne!(
            scope.binding().unwrap(),
            FrozenScope { groups: vec![a, b] }.binding().unwrap()
        );
    }
}
