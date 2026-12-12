//! Delayed, recipient-sealed history for a newly linked device
//! (ARCHITECTURE.md D12; docs/guidelines/envelopes.md E1–E4).

mod account_data;
pub(crate) mod admission;
pub(crate) mod archive;
mod export;
mod import;
pub(crate) mod peers;
pub(crate) mod pointer;
pub(crate) mod receive;
mod state;
mod transfer;
pub(crate) use archive::valid_message_id;
pub(crate) use transfer::clear_staged;

use std::sync::Arc;
use std::time::Duration;

use openmls::prelude::MlsGroup;
use serde::Serialize;

use crate::blob::Auth;
use crate::engine::Core;
use crate::session::{Failure, Net, Session};
use crate::store::{
    history::{incoming, outgoing},
    own,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum HistoryState {
    None,
    Incoming {
        due_at: u64,
    },
    Importing,
    Outgoing {
        device: String,
        device_id: String,
        due_at: u64,
    },
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SendHistory {
    Sent,
    Pending,
    AlreadySent,
    NotAllowed,
    Failed,
}

pub(crate) fn own_group(session: &Session) -> Result<Option<(String, MlsGroup)>, Failure> {
    let conn = session.store.conn();
    let Some(id) = own::delivery_id(conn)? else {
        return Ok(None);
    };
    let Some(mls_id) = own::approved(conn, &id)?.flatten() else {
        return Ok(None);
    };
    Ok(session
        .mls
        .load_group(&mls_id)?
        .filter(MlsGroup::is_active)
        .map(|group| (id, group)))
}

fn contains(group: &MlsGroup, key: &[u8; 32]) -> bool {
    group
        .members()
        .any(|leaf| leaf.signature_key.as_slice() == key)
}

struct Route {
    net: Arc<Net>,
    auth: Auth,
}

impl Route {
    fn new(session: &Session, id: String, group: &MlsGroup) -> Result<Self, Failure> {
        Ok(Self {
            net: Arc::clone(&session.net),
            auth: Auth::Token {
                token: session.mls.token(group)?,
                group_id: id,
            },
        })
    }
}

fn can_export(session: &Session) -> Result<bool, Failure> {
    Ok(incoming::state(session.store.conn())?
        .is_none_or(|state| state.phase == incoming::Phase::Done))
}

impl Core {
    /// Independently scheduled; an upload or a slow download never holds a
    /// mailbox, outbox or session turn. The worker revalidates before commit.
    pub(crate) async fn run_history(&self) {
        loop {
            let now = self.inner.maintenance.now();
            let registered = self.registered().await;
            let result = async {
                if !registered {
                    return Ok::<_, Failure>(false);
                }
                let _turn = self.inner.history_turn.lock().await;
                if self.import_history().await? {
                    return Ok(true);
                }
                if self.reconcile_history_offers().await? {
                    return Ok(true);
                }
                let next = self
                    .with_session(|session| {
                        if !can_export(session)? {
                            return Ok(None);
                        }
                        Ok(outgoing::next(
                            session.store.conn(),
                            now,
                            self.inner.retry_clock.seconds(),
                        )?)
                    })
                    .await?;
                if let Some(next) = next {
                    return self.export_history(&next.subject).await;
                }
                Ok(false)
            }
            .await;
            if matches!(result, Ok(true)) {
                tokio::task::yield_now().await;
                continue;
            }
            let retry_now = self.inner.retry_clock.seconds();
            let timers = if !registered {
                Some((None, None))
            } else if result.is_ok() {
                self.with_session(|session| {
                    let conn = session.store.conn();
                    Ok((outgoing::next_deadline(conn)?, next_retry(conn, retry_now)?))
                })
                .await
                .ok()
            } else {
                None
            };
            let (deadline, retry) = timers.unwrap_or((None, Some(retry_now.saturating_add(3))));
            let deadline = deadline
                .filter(|end| *end > now)
                .unwrap_or(now.saturating_add(60));
            tokio::select! {
                () = self.inner.history_wake.notified() => (),
                () = self.inner.maintenance.wait_until(deadline) => (),
                () = wait_retry(retry.map(|at| at.saturating_sub(retry_now))) => (),
            }
        }
    }
}

fn next_retry(
    conn: &rusqlite::Connection,
    now: u64,
) -> Result<Option<u64>, crate::store::StoreError> {
    Ok(conn
        .query_row(
            "SELECT min(retry_at) FROM (
            SELECT retry_at FROM history_out WHERE phase = 'pending' AND NOT held AND retry_at > ?1
            UNION ALL SELECT retry_at FROM history_in WHERE phase = 'ready' AND retry_at > ?1
        )",
            [now as i64],
            |row| row.get::<_, Option<i64>>(0),
        )?
        .map(|at| at as u64))
}

async fn wait_retry(delay: Option<u64>) {
    if let Some(delay) = delay {
        tokio::time::sleep(Duration::from_secs(delay.max(1))).await;
    } else {
        std::future::pending::<()>().await;
    }
}
