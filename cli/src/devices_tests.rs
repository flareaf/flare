//! `flare devices send-history`'s retry rule and the `--agent` refusal
//! (docs/guidelines/mirror.md M7; ARCHITECTURE.md D12).

use flare_core::outcome::SendHistory;

use super::send::{Next, history_next, unanswered};
use super::*;

const WAIT: Duration = Duration::from_secs(120);
const BEFORE: Duration = Duration::from_secs(10);
const AFTER: Duration = Duration::from_secs(120);

fn code(next: Next) -> Option<&'static str> {
    match next {
        Next::Fail(Out::Error { code, .. }) => Some(code),
        _ => None,
    }
}

#[test]
fn devices_history_next_sent_and_already_sent_end_at_any_time() {
    for elapsed in [BEFORE, AFTER] {
        assert!(matches!(
            history_next(SendHistory::Sent, elapsed, WAIT, "`flare listen`"),
            Next::Done("sent")
        ));
        assert!(matches!(
            history_next(SendHistory::AlreadySent, elapsed, WAIT, "`flare listen`"),
            Next::Done("already_sent")
        ));
    }
}

#[test]
fn devices_history_next_failed_is_an_error_at_once() {
    for elapsed in [BEFORE, AFTER] {
        assert_eq!(
            code(history_next(
                SendHistory::Failed,
                elapsed,
                WAIT,
                "`flare listen`"
            )),
            Some("history_failed")
        );
    }
}

#[test]
fn devices_history_next_pending_waits_for_an_event_until_the_deadline() {
    assert!(matches!(
        history_next(SendHistory::Pending, BEFORE, WAIT, "`flare listen`"),
        Next::AfterEvent
    ));
    assert_eq!(
        code(history_next(
            SendHistory::Pending,
            AFTER,
            WAIT,
            "`flare listen`"
        )),
        Some("history_pending")
    );
}

#[test]
fn devices_history_deadline_before_an_answer_is_unconfirmed_unless_an_export_ran() {
    let code = |out: Out| match out {
        Out::Error { code, .. } => Some(code),
        _ => None,
    };
    assert_eq!(
        code(unanswered(false, "`flare listen`")),
        Some("history_unconfirmed")
    );
    assert_eq!(
        code(unanswered(true, "`flare listen`")),
        Some("history_pending")
    );
}

#[test]
fn devices_history_next_not_allowed_retries_until_the_deadline() {
    assert!(matches!(
        history_next(SendHistory::NotAllowed, BEFORE, WAIT, "`flare listen`"),
        Next::AfterPause
    ));
    assert_eq!(
        code(history_next(
            SendHistory::NotAllowed,
            AFTER,
            WAIT,
            "`flare listen`"
        )),
        Some("not_allowed")
    );
    assert_eq!(
        code(history_next(
            SendHistory::NotAllowed,
            Duration::ZERO,
            Duration::ZERO,
            "`flare listen`"
        )),
        Some("not_allowed")
    );
}
