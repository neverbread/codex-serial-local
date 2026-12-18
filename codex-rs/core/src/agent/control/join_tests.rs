use super::JoinOutcome;
use super::settle;
use crate::agent::AgentStatus;
use crate::agent::status::is_final;
use codex_protocol::ThreadId;

/// The join reports one variant per terminal status, and never turns a non-final status into a
/// child result.
#[test]
fn serial_local_settle_maps_each_terminal_status() {
    let thread_id = ThreadId::new();
    assert_eq!(
        settle(
            thread_id,
            AgentStatus::Completed(Some("worker answer".to_string()))
        ),
        JoinOutcome::Completed {
            thread_id,
            answer: Some("worker answer".to_string()),
        }
    );
    assert_eq!(
        settle(thread_id, AgentStatus::Completed(None)),
        JoinOutcome::Completed {
            thread_id,
            answer: None,
        }
    );
    assert_eq!(
        settle(thread_id, AgentStatus::Errored("quota".to_string())),
        JoinOutcome::Errored {
            thread_id,
            message: "quota".to_string(),
        }
    );
    assert_eq!(
        settle(thread_id, AgentStatus::Shutdown),
        JoinOutcome::Shutdown { thread_id }
    );
    assert_eq!(
        settle(thread_id, AgentStatus::NotFound),
        JoinOutcome::NotFound { thread_id }
    );
    for non_final in [AgentStatus::PendingInit, AgentStatus::Running] {
        assert_eq!(
            settle(thread_id, non_final.clone()),
            JoinOutcome::Uncertain {
                thread_id,
                last_status: Some(non_final),
            }
        );
    }
}

/// `Interrupted` is deliberately not final, which is why the join bounds its wait instead of
/// waiting for another status update.
#[test]
fn serial_local_interrupted_status_is_not_final() {
    assert!(!is_final(&AgentStatus::Interrupted));
    assert!(!is_final(&AgentStatus::PendingInit));
    assert!(!is_final(&AgentStatus::Running));
    for final_status in [
        AgentStatus::Completed(None),
        AgentStatus::Errored("x".to_string()),
        AgentStatus::Shutdown,
        AgentStatus::NotFound,
    ] {
        assert!(is_final(&final_status), "{final_status:?} must be final");
    }
}

/// Only a completed child carries answer text, and every outcome names the child it observed.
#[test]
fn serial_local_uncertain_outcome_never_carries_an_answer() {
    let thread_id = ThreadId::new();
    let outcomes = [
        JoinOutcome::Completed {
            thread_id,
            answer: Some("answer".to_string()),
        },
        JoinOutcome::Errored {
            thread_id,
            message: "boom".to_string(),
        },
        JoinOutcome::Interrupted { thread_id },
        JoinOutcome::Shutdown { thread_id },
        JoinOutcome::NotFound { thread_id },
        JoinOutcome::Uncertain {
            thread_id,
            last_status: Some(AgentStatus::Running),
        },
        JoinOutcome::Uncertain {
            thread_id,
            last_status: None,
        },
    ];
    for outcome in outcomes {
        assert_eq!(outcome.thread_id(), thread_id);
        match &outcome {
            JoinOutcome::Completed {
                answer: Some(_), ..
            } => assert_eq!(outcome.answer(), Some("answer")),
            _ => assert_eq!(
                outcome.answer(),
                None,
                "{outcome:?} must not claim a result"
            ),
        }
    }
    assert_eq!(
        JoinOutcome::Uncertain {
            thread_id,
            last_status: None,
        }
        .status(),
        AgentStatus::NotFound
    );
}
