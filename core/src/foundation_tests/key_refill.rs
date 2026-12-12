//! Refill counts only key packages the cell still hands out (docs/guidelines/keys.md K12).

use super::fixture::Registered;
use crate::Core;
use crate::account::{BATCH, PACKAGE_FRESH_DAYS, new_packages};
use crate::clock::unix_seconds;
use crate::store::account;
use crate::support::Cell;

async fn ordinary(core: &Core) -> usize {
    core.with_session(|session| {
        Ok(account::key_packages_all(session.store.conn())?
            .iter()
            .filter(|row| !row.last_resort)
            .count())
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn aged_packages_are_replaced_with_a_fresh_batch() {
    let cell = Cell::start().await;
    let ana = Registered::original(&cell, "Ana", false).await;
    // The fixture registers through the cell directly; the session learns
    // its device id the way a reopened store would.
    let device = ana
        .core
        .with_session(|session| Ok(session.account()?.device_id))
        .await
        .unwrap()
        .unwrap();
    ana.net().await.set_device_id(&device);
    ana.core.refill().await.unwrap();
    assert_eq!(ordinary(&ana.core).await, BATCH);
    let age = ((PACKAGE_FRESH_DAYS + 1) * 86_400) as i64;
    ana.core
        .with_session(|session| {
            session.save(|tx| {
                tx.execute(
                    "UPDATE key_packages SET created_at = created_at - ?1 WHERE last_resort = 0",
                    [age],
                )?;
                Ok(())
            })
        })
        .await
        .unwrap();
    ana.core.refill().await.unwrap();
    assert_eq!(ordinary(&ana.core).await, 2 * BATCH);
    let waiting = ana
        .core
        .with_session(|session| Ok(account::key_packages_waiting(session.store.conn())?))
        .await
        .unwrap();
    assert!(waiting.is_empty(), "the fresh batch reached the cell");
}

#[tokio::test]
async fn an_aged_unconfirmed_backlog_is_kept_but_not_sent() {
    let cell = Cell::start().await;
    let ana = Registered::original(&cell, "Ana", false).await;
    let device = ana
        .core
        .with_session(|session| Ok(session.account()?.device_id))
        .await
        .unwrap()
        .unwrap();
    ana.net().await.set_device_id(&device);
    ana.core.refill().await.unwrap();
    // An offline device's backlog: more unconfirmed packages than the cell
    // takes in one upload (100), all made past the serving window, beside
    // the original batch, aged too.
    let age = ((PACKAGE_FRESH_DAYS + 1) * 86_400) as i64;
    let stale = ana
        .core
        .with_session(|session| {
            let host = session.account()?.cell_host;
            let rows = new_packages(&session.mls, &host, 101, false)?;
            session.save(|tx| {
                for row in &rows {
                    account::key_package_insert(tx, row, unix_seconds())?;
                }
                tx.execute(
                    "UPDATE key_packages SET created_at = created_at - ?1 WHERE last_resort = 0",
                    [age],
                )?;
                Ok(())
            })?;
            Ok(rows)
        })
        .await
        .unwrap();
    ana.core.refill().await.unwrap();
    // The cell holds the original batch and the fresh one, none of the backlog.
    let conn = rusqlite::Connection::open(cell.database()).unwrap();
    let on_cell: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM key_packages WHERE device_id = ?1 AND last_resort = 0",
            [&device],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(on_cell, 2 * BATCH as i64);
    drop(conn);
    let (waiting, held) = ana
        .core
        .with_session(|session| {
            let waiting = account::key_packages_waiting(session.store.conn())?;
            let held = stale
                .iter()
                .all(|row| session.mls.holds_key_package(&row.mls_ref));
            Ok((waiting, held))
        })
        .await
        .unwrap();
    let mut refs: Vec<_> = waiting.into_iter().map(|row| row.server_ref).collect();
    let mut want: Vec<_> = stale.into_iter().map(|row| row.server_ref).collect();
    refs.sort();
    want.sort();
    assert_eq!(refs, want, "only the aged backlog stays unconfirmed");
    assert!(held, "the backlog's private keys stay for a late Welcome");
}
