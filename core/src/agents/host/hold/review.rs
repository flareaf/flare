//! A held file is announced to its sponsor only once its review copy was
//! accepted into their room, and is live only once that announcement was.
//! Every way a send ends unsent goes through [`settle`]: the host tells its
//! agent, retires what it still had queued, and forgets the staged file
//! (ARCHITECTURE.md §6; agents.md A1, A4; envelopes.md E2; delivery.md D17).

use rusqlite::Connection;

use super::announce;
use crate::clock::unix_millis;
use crate::store::host_holds::{self, Outcome};
use crate::store::{StoreError, host_files};

/// Settles a host's outbox entry `seq`, in its settlement transaction: the
/// room whose activity changed, and whether a control was queued that the
/// same turn should send.
pub(crate) fn settle_entry(
    conn: &Connection,
    seq: i64,
    sent: bool,
) -> Result<(Option<String>, bool), StoreError> {
    if let Some(id) = host_holds::announcement_failed(conn, seq, sent)? {
        return Ok((settle(conn, &id, Outcome::Failed)?, false));
    }
    let Some((id, copy)) = host_files::review_posted(conn, seq)? else {
        return Ok((host_holds::finish_entry(conn, seq, sent)?, false));
    };
    if !sent {
        // The copy or the announcement was refused: no prompt can follow.
        return Ok((settle(conn, &id, Outcome::Failed)?, false));
    }
    if !copy {
        return Ok((None, false));
    }
    let hold = host_holds::get(conn, &id)?.filter(|hold| hold.state == host_holds::State::Open);
    let (Some(hold), Some(payload)) = (hold, host_files::payload(conn, &id)?) else {
        return Ok((None, false));
    };
    let Some(private) = hold.private_chat else {
        return Ok((None, false));
    };
    let view = serde_json::from_str(&payload.preview).map_err(|_| StoreError::Db)?;
    let posted = announce(conn, &private, &hold.group, &id, view, unix_millis())?;
    host_files::announced(conn, &id, posted)?;
    Ok((None, true))
}

/// Ends the send `id` unsent, for any reason: refused, removed, revoked,
/// declined or too large. Its agent hears `outcome` unless its sponsor's
/// verdict says it; a review copy or announcement still queued is retired,
/// a queued target post too, and the staged file goes with its draft. The
/// room whose activity changed.
pub(crate) fn settle(
    conn: &Connection,
    id: &str,
    outcome: Outcome,
) -> Result<Option<String>, StoreError> {
    host_files::retire_post(conn, id)?;
    host_files::discard(conn, id)?;
    host_holds::fail_pending_entry(conn, id)?;
    let told = host_holds::unseen(conn, id, outcome)?;
    Ok(host_holds::finish(conn, id, false)?.or(told))
}
