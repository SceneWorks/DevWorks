//! Automatic evaluation is authorized only at a durable terminal boundary. These checks also
//! run when persisting a captured report, so a concurrent Continue cannot grade a live session.
use crate::ports::storage::{
    ActivationPhase, AssignmentState, RunRead, StorageError, StoredSession,
};

const PAGE: u16 = 64;

/// Closing a conversation and stopping an activation are distinct terminal boundaries. An
/// open coordinator or worker conversation is eligible when its assignment's activation has
/// stopped. Reusing that conversation for any live activation makes it ineligible again.
pub fn automatically_eligible(
    runs: &dyn RunRead,
    session: &StoredSession,
) -> Result<bool, StorageError> {
    Ok(terminal_work(runs, session)?.is_some())
}

pub(super) struct TerminalWork {
    pub at_ms: Option<i64>,
    pub outcome: &'static str,
}

pub(super) fn terminal_work(
    runs: &dyn RunRead,
    session: &StoredSession,
) -> Result<Option<TerminalWork>, StorageError> {
    let mut boundary = session.closed_at_ms.map(|at| TerminalWork {
        at_ms: Some(at),
        outcome: "closed",
    });
    let Some(root) = &session.root_id else {
        return Ok(boundary);
    };
    let mut after = None;
    loop {
        let page = runs.assignments(root, false, after.as_ref(), PAGE)?;
        let more = page.len() == usize::from(PAGE);
        after = page.last().map(|a| a.id.clone());
        for a in page.into_iter().filter(|a| a.session_id == session.id) {
            if a.state == AssignmentState::Active {
                return Ok(None);
            }
            if let Some(execution) = a.execution_id {
                match runs.activation(&execution)? {
                    Some(a) if a.phase == ActivationPhase::Stopped => {
                        if boundary
                            .as_ref()
                            .is_none_or(|b| b.outcome == "closed" || a.stopped_at_ms > b.at_ms)
                        {
                            boundary = Some(TerminalWork {
                                at_ms: a.stopped_at_ms,
                                outcome: a.outcome.map_or("stopped", |o| o.as_str()),
                            });
                        }
                    }
                    Some(_) => return Ok(None),
                    None => {}
                }
            }
        }
        if !more {
            if let Some(end) = &mut boundary {
                end.at_ms = end.at_ms.max(session.closed_at_ms);
            }
            return Ok(boundary);
        }
    }
}
