//! Local signals for the one-copy nudge, read from this device's store and
//! MLS state only; the decision rules live in the app (docs/guidelines/app.md
//! F2, F6; envelopes.md E1, E2; docs/crime-metrics.md: no analytics).

use crate::clock::unix_millis;
use crate::engine::Core;
use crate::history::own_group;
use crate::outcome::{Copies, DismissNudge};
use crate::session::{Failure, Session};
use crate::store::{copies, own};

impl Core {
    /// How many copies of this account exist and how much it is used.
    pub async fn copies(&self) -> Copies {
        self.with_session(read).await.unwrap_or(Copies::Failed)
    }

    /// Count one dismissal of the nudge, stamped now.
    pub async fn dismiss_copies_nudge(&self) -> DismissNudge {
        match self
            .with_session(|session| Ok(copies::dismiss(session.store.conn(), unix_millis())?))
            .await
        {
            Ok(()) => DismissNudge::Ok,
            Err(_) => DismissNudge::Failed,
        }
    }
}

fn read(session: &mut Session) -> Result<Copies, Failure> {
    let conn = session.store.conn();
    // A linked device holds the account's delivery id before its first
    // Welcome installs the group (and keeps it once removed): the approver
    // exists but this device cannot count it, so the count is unknown.
    let devices = match own_group(session)? {
        Some((_, group)) => Some(group.members().count().max(1)),
        None if own::delivery_id(conn)?.is_some() => None,
        None => Some(1),
    };
    let (dismissals, dismissed_at) = copies::dismissals(conn)?;
    Ok(Copies::Ok {
        devices: devices
            .map(u32::try_from)
            .transpose()
            .map_err(|_| Failure::State)?,
        mutual_reply: copies::mutual_reply(conn)?,
        active_days: copies::active_days(conn)?,
        agent_paired: copies::agent_paired(conn, unix_millis() / 1000)?,
        dismissals,
        dismissed_at,
    })
}

#[cfg(test)]
mod tests;
