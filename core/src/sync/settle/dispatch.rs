//! What a post and its answer prove about a person's text
//! (docs/guidelines/delivery.md D15–D17; envelopes.md E1). Only the cell's
//! own refusal of an attempt that began with nothing possibly there keeps
//! the text provably unaccepted. No answer, an unreadable or unexplained
//! one, a timeout an intermediary may give after the cell took the bytes,
//! or a post after any of these leaves it possibly submitted for good; a
//! failed state never clears that (store/outbox/dispatch.rs).

use crate::net::NetError;
use crate::session::{Failure, Session};
use crate::store::outbox::dispatch::{self, Dispatch};

/// Right before the checked bytes of `seq` may leave, in the step that
/// checked them: a person's text is posting from here on.
pub(in crate::sync) fn before_post(session: &mut Session, seq: i64) -> Result<(), Failure> {
    if dispatch::state(session.store.conn(), seq)?.is_none_or(|state| state == Dispatch::Possibly) {
        return Ok(());
    }
    session.save(|tx| dispatch::begin(tx, seq))
}

/// Whether new bytes may be made for `seq` in a new epoch: never for a
/// person's text whose earlier post may be at the cell. A `group_moved_on`
/// can follow an accepted send once the cell's one-day answer is gone, and
/// a reseal would then deliver the old words again, to members added since
/// too; that send stays failed and unresolved, and Retry replays its frame.
pub(super) fn remakeable(session: &Session, seq: i64) -> Result<bool, Failure> {
    Ok(!dispatch::replays(session.store.conn(), seq)?)
}

/// The answer to the post `before_post` began. An acceptance removes the
/// entry with its record, so it needs no mark here.
pub(super) fn answered(
    session: &mut Session,
    seq: i64,
    outcome: &Result<u16, NetError>,
) -> Result<(), Failure> {
    if matches!(outcome, Ok(202))
        || dispatch::state(session.store.conn(), seq)? != Some(Dispatch::Posting)
    {
        return Ok(());
    }
    let refused = outcome.as_ref().is_err_and(refused_by_cell);
    session.save(|tx| dispatch::answered(tx, seq, refused))
}

/// Only a refusal the message send itself gives before it fans anything
/// out, with the cell's own code (`message_send` in server/src/api/delivery/
/// groups.rs, `GroupSender` in server/src/auth/extract/group.rs, codes in
/// server/src/refusal.rs): the token is not this group's, a commit moved
/// the group on with nothing under this key delivered, too large, empty or
/// a bad key, or over the group's rate. Any other code, a bare status, a
/// timeout or no answer proves nothing.
fn refused_by_cell(error: &NetError) -> bool {
    matches!(
        (error.status(), error.code()),
        (Some(401), Some("delivery_token"))
            | (Some(409), Some("group_moved_on"))
            | (Some(413), Some("message_too_large"))
            | (Some(422), Some("empty_message" | "idempotency_key"))
            | (Some(429), Some("rate_limited"))
    )
}

#[cfg(test)]
mod tests {
    use super::refused_by_cell;
    use crate::net::NetError;

    fn refusal(status: u16, code: Option<&str>) -> NetError {
        NetError::Refused {
            status,
            code: code.map(str::to_owned),
            retry_after: None,
        }
    }

    #[test]
    fn only_the_message_sends_own_refusal_proves_nothing_was_taken() {
        assert!(refused_by_cell(&refusal(413, Some("message_too_large"))));
        assert!(refused_by_cell(&refusal(422, Some("empty_message"))));
        assert!(refused_by_cell(&refusal(401, Some("delivery_token"))));
        assert!(refused_by_cell(&refusal(409, Some("group_moved_on"))));
        assert!(refused_by_cell(&refusal(429, Some("rate_limited"))));
        // Another endpoint's code, a code on the wrong status, a proxy's
        // bare status, a timeout, a server error and no answer all leave
        // the bytes possibly taken.
        assert!(!refused_by_cell(&refusal(422, Some("sealed_wrong_size"))));
        assert!(!refused_by_cell(&refusal(403, Some("agents_may_not"))));
        assert!(!refused_by_cell(&refusal(422, Some("message_too_large"))));
        assert!(!refused_by_cell(&refusal(413, None)));
        assert!(!refused_by_cell(&refusal(408, Some("timeout"))));
        assert!(!refused_by_cell(&refusal(502, Some("bad_gateway"))));
        assert!(!refused_by_cell(&NetError::Unreachable));
        assert!(!refused_by_cell(&NetError::Unexpected));
        assert!(!refused_by_cell(&NetError::AccessPaused));
    }
}
