use crate::{
    backend::Backend,
    frame::{self, Negotiate},
};
use devworks_core::{
    operations::{OperationInput, evals},
    protocol::{Id, ProjectId, Revision, records::*, support::BoundedList},
};

pub(super) fn request(b: &dyn Backend, input: evals::Input) -> Vec<u8> {
    frame::build(b, Negotiate::Latest, Some(OperationInput::Evals(input)))
}

pub(super) fn suites(b: &dyn Backend, cursor: Option<&str>) -> Vec<u8> {
    frame::page(30, cursor).map_or_else(Vec::new, |page| {
        request(b, evals::Input::Suites(evals::SuitesInput { page }))
    })
}

pub(super) fn history(b: &dyn Backend, suite_id: Id, cursor: Option<&str>) -> Vec<u8> {
    frame::page(30, cursor).map_or_else(Vec::new, |page| {
        request(
            b,
            evals::Input::SuiteHistory(evals::SuiteHistoryInput { suite_id, page }),
        )
    })
}

pub(super) fn results(
    b: &dyn Backend,
    project_id: Option<ProjectId>,
    suite_id: Id,
    suite_revision: Option<Revision>,
    cursor: Option<&str>,
) -> Vec<u8> {
    frame::page(8, cursor).map_or_else(Vec::new, |page| {
        request(
            b,
            evals::Input::SuiteResults(evals::SuiteResultsInput {
                suite_id,
                project_id,
                suite_revision,
                page,
            }),
        )
    })
}

pub(super) fn snapshot(suite: &EvalSuiteRecord) -> EvalSuiteSnapshot {
    EvalSuiteSnapshot {
        id: suite.id.clone(),
        revision: suite.revision.clone(),
        name: suite.name.clone(),
        checks: BoundedList(suite.checks.0.clone()),
    }
}

pub(super) fn draft(suite: Option<&EvalSuiteRecord>) -> String {
    let value = if let Some(suite) = suite {
        let resources: Vec<_> = suite
            .resources
            .0
            .iter()
            .map(|r| EvalSuiteResourceInput {
                path: r.path.clone(),
                artifact: r.artifact.clone(),
            })
            .collect();
        serde_json::json!({
            "name": suite.name, "documentation": suite.documentation,
            "measures": suite.measures, "checks": suite.checks, "resources": resources,
        })
    } else {
        serde_json::json!({
            "name": "",
            "documentation": null,
            "measures": [],
            "checks": [],
            "resources": [],
        })
    };
    serde_json::to_string_pretty(&value).expect("typed suite editing fields")
}
