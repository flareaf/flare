//! The `seat` item (docs/guidelines/keys.md K13; docs/guidelines/delivery.md
//! D1; docs/guidelines/cells.md C9): the cell's own notice to every mailbox
//! of a room, on this cell and on others, that its engagement invite was
//! declined or expired. Like a request it has no sender; unlike one it
//! names its room. Its body is `{"selector", "state"}` and nothing more.

use rusqlite::Transaction;

use crate::api::delivery::mailbox::ItemKind;
use crate::store::groups::deliver_tx;
use crate::store::outbox::Room;
use crate::store::{StoreError, StoreResult};

/// Why the seat will not be taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeatState {
    /// The link's holder declined it.
    Declined,
    /// It reached its end with nobody in it.
    Expired,
}

impl SeatState {
    fn text(self) -> &'static str {
        match self {
            SeatState::Declined => "declined",
            SeatState::Expired => "expired",
        }
    }
}

/// Queues the notice for every member of `group_id`, in the caller's
/// transaction, and returns the local mailboxes to wake after commit.
pub(crate) fn seat_tx(
    tx: &Transaction<'_>,
    room: &mut Room,
    group_id: &str,
    selector: &str,
    state: SeatState,
    now: i64,
) -> StoreResult<Vec<i64>> {
    let body = serde_json::json!({ "selector": selector, "state": state.text() });
    let bytes = serde_json::to_vec(&body).map_err(|_| StoreError::Task)?;
    deliver_tx(tx, room, group_id, ItemKind::Seat, &bytes, now)
}
