//! Tests of a mailbox's bounds (docs/guidelines/delivery.md D10, D19):
//! requests, then messages, give way before anything else, oldest first,
//! never the newest item; a mailbox keeps a hundred requests, read through
//! their own index; and the counts follow every insert and delete.

use std::error::Error;

use rusqlite::Transaction;
use tempfile::TempDir;

use super::*;

type Tested = Result<(), Box<dyn Error>>;

/// A store with one device and its mailbox, whose id is returned.
async fn mailbox() -> Result<(TempDir, SqliteStore, i64), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let store = SqliteStore::open(&dir.path().join("flare.db"))?;
    let made = store.write(|tx| {
        tx.execute("INSERT INTO accounts VALUES (x'01', 0)", [])?;
        let sql = "INSERT INTO devices (device_id, identity_key, kind, subject_key, credential) \
                   VALUES ('d@cell.test', x'01', 'device', x'02', x'')";
        tx.execute(sql, [])?;
        tx.execute(
            "INSERT INTO mailboxes (device_id) VALUES ('d@cell.test')",
            [],
        )?;
        Ok(tx.last_insert_rowid())
    });
    let mailbox_id = made.await?;
    Ok((dir, store, mailbox_id))
}

/// The numbers held, oldest first, and what the mailbox counts.
fn held(tx: &Transaction<'_>, mailbox_id: i64) -> StoreResult<(Vec<i64>, i64, i64)> {
    let sql = "SELECT seq FROM mailbox_items WHERE mailbox_id = ?1 ORDER BY seq";
    let mut statement = tx.prepare(sql)?;
    let seqs = statement.query_map([mailbox_id], |row| row.get(0))?;
    let seqs = seqs.collect::<rusqlite::Result<Vec<i64>>>()?;
    let sql = "SELECT held_items, held_bytes FROM mailboxes WHERE mailbox_id = ?1";
    let (items, bytes) = tx.query_row(sql, [mailbox_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok((seqs, items, bytes))
}

/// Queues items of these kinds and sizes and returns the numbers they took.
fn queue_kinds(
    tx: &Transaction<'_>,
    mailbox_id: i64,
    items: &[(ItemKind, usize)],
) -> StoreResult<Vec<i64>> {
    let one = |(kind, size): &(ItemKind, usize)| {
        let seq = enqueue_tx(tx, mailbox_id, *kind, None, &vec![0; *size], 0)?;
        Ok(i64::try_from(seq).unwrap_or(i64::MAX))
    };
    items.iter().map(one).collect()
}

/// Queues messages of these sizes and returns the numbers they took.
fn queue(tx: &Transaction<'_>, mailbox_id: i64, sizes: &[usize]) -> StoreResult<Vec<i64>> {
    let items: Vec<_> = sizes
        .iter()
        .map(|size| (ItemKind::Message, *size))
        .collect();
    queue_kinds(tx, mailbox_id, &items)
}

#[tokio::test]
async fn the_oldest_give_way_until_the_items_fit() -> Tested {
    let (_dir, store, mailbox_id) = mailbox().await?;
    let found = store.write(move |tx| {
        queue(tx, mailbox_id, &[10; 5])?;
        let gone = make_room_tx(tx, mailbox_id, 5, (5, 50), (3, i64::MAX))?;
        Ok((gone, held(tx, mailbox_id)?))
    });
    assert_eq!(found.await?, (2, (vec![3, 4, 5], 3, 30)));
    Ok(())
}

#[tokio::test]
async fn the_oldest_give_way_until_the_bytes_fit() -> Tested {
    let (_dir, store, mailbox_id) = mailbox().await?;
    let found = store.write(move |tx| {
        queue(tx, mailbox_id, &[40, 10, 10, 30])?;
        // 90 bytes held, 60 allowed: the first item alone is enough.
        let gone = make_room_tx(tx, mailbox_id, 4, (4, 90), (i64::MAX, 60))?;
        Ok((gone, held(tx, mailbox_id)?))
    });
    assert_eq!(found.await?, (1, (vec![2, 3, 4], 3, 50)));
    Ok(())
}

#[tokio::test]
async fn the_newest_item_is_never_given_up() -> Tested {
    let (_dir, store, mailbox_id) = mailbox().await?;
    let found = store.write(move |tx| {
        queue(tx, mailbox_id, &[10, 100])?;
        // Over even when everything older has gone: the new item stays.
        let gone = make_room_tx(tx, mailbox_id, 2, (2, 110), (5, 50))?;
        Ok((gone, held(tx, mailbox_id)?))
    });
    assert_eq!(found.await?, (1, (vec![2], 1, 100)));
    Ok(())
}

#[tokio::test]
async fn messages_give_way_before_a_commit() -> Tested {
    let (_dir, store, mailbox_id) = mailbox().await?;
    let found = store.write(move |tx| {
        let (message, commit) = ((ItemKind::Message, 10), (ItemKind::Commit, 10));
        queue_kinds(tx, mailbox_id, &[message, commit, message, message])?;
        // Two must go: the two oldest messages, around the commit.
        let gone = make_room_tx(tx, mailbox_id, 4, (4, 40), (2, i64::MAX))?;
        Ok((gone, held(tx, mailbox_id)?))
    });
    assert_eq!(found.await?, (2, (vec![2, 4], 2, 20)));
    Ok(())
}

#[tokio::test]
async fn with_no_message_left_the_oldest_handshake_goes() -> Tested {
    let (_dir, store, mailbox_id) = mailbox().await?;
    let found = store.write(move |tx| {
        let items = [
            (ItemKind::Welcome, 10),
            (ItemKind::Message, 10),
            (ItemKind::Commit, 10),
            (ItemKind::Commit, 10),
        ];
        queue_kinds(tx, mailbox_id, &items)?;
        // The message first, then the welcome, the oldest of the rest.
        let gone = make_room_tx(tx, mailbox_id, 4, (4, 40), (2, i64::MAX))?;
        Ok((gone, held(tx, mailbox_id)?))
    });
    assert_eq!(found.await?, (2, (vec![3, 4], 2, 20)));
    Ok(())
}

#[tokio::test]
async fn a_flood_of_commits_gives_up_its_own_first() -> Tested {
    let (_dir, store, mailbox_id) = mailbox().await?;
    let found = store.write(move |tx| {
        let quiet = enqueue_tx(tx, mailbox_id, ItemKind::Commit, Some("quiet"), &[0; 10], 0)?;
        for _ in 0..3 {
            enqueue_tx(tx, mailbox_id, ItemKind::Commit, Some("loud"), &[0; 20], 0)?;
        }
        // 70 bytes held, 40 allowed: the loud group's two oldest go, and the
        // quiet group's older commit stays.
        let gone = make_room_tx(tx, mailbox_id, 4, (4, 70), (i64::MAX, 40))?;
        Ok((quiet, gone, held(tx, mailbox_id)?))
    });
    assert_eq!(found.await?, (1, 2, (vec![1, 4], 2, 30)));
    Ok(())
}

#[tokio::test]
async fn a_request_gives_way_before_a_message() -> Tested {
    let (_dir, store, mailbox_id) = mailbox().await?;
    let found = store.write(move |tx| {
        let items = [
            (ItemKind::Message, 10),
            (ItemKind::Commit, 10),
            (ItemKind::Request, 10),
            (ItemKind::Message, 10),
        ];
        queue_kinds(tx, mailbox_id, &items)?;
        // One must go: the request, though the message is older.
        let gone = make_room_tx(tx, mailbox_id, 4, (4, 40), (3, i64::MAX))?;
        Ok((gone, held(tx, mailbox_id)?))
    });
    assert_eq!(found.await?, (1, (vec![1, 2, 4], 3, 30)));
    Ok(())
}

#[tokio::test]
async fn the_counts_follow_acks_and_expiry() -> Tested {
    let (_dir, store, mailbox_id) = mailbox().await?;
    store
        .write(move |tx| queue(tx, mailbox_id, &[10, 20, 30]))
        .await?;
    assert_eq!(store.ack(mailbox_id, 1).await?, 1);
    let after_ack = store.write(move |tx| held(tx, mailbox_id)).await?;
    assert_eq!(after_ack, (vec![2, 3], 2, 50));
    assert_eq!(store.expire(1).await?, 2);
    let after_expiry = store.write(move |tx| held(tx, mailbox_id)).await?;
    assert_eq!(after_expiry, (vec![], 0, 0));
    Ok(())
}

#[tokio::test]
async fn the_hundred_and_first_request_pushes_out_the_oldest() -> Tested {
    let (_dir, store, mailbox_id) = mailbox().await?;
    let found = store.write(move |tx| {
        let mut items = vec![(ItemKind::Message, 7)];
        items.extend([(ItemKind::Request, 512); 101]);
        queue_kinds(tx, mailbox_id, &items)?;
        held(tx, mailbox_id)
    });
    let (seqs, items, bytes) = found.await?;
    // The message, then requests 3 to 102: request 2 went.
    let mut expected = vec![1];
    expected.extend(3..=102);
    assert_eq!(seqs, expected);
    assert_eq!((items, bytes), (101, 7 + 100 * 512));
    Ok(())
}

#[tokio::test]
async fn requests_are_read_through_their_own_index() -> Tested {
    let (_dir, store, _) = mailbox().await?;
    let plans = store.write(|tx| {
        let mut plans = Vec::new();
        for sql in [room::OLDEST_REQUESTS, room::REQUESTS_OVER] {
            let mut statement = tx.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
            let rows = statement.query_map(params![1, 1], |row| row.get::<_, String>(3))?;
            plans.push(rows.collect::<rusqlite::Result<Vec<_>>>()?.join("; "));
        }
        Ok(plans)
    });
    for plan in plans.await? {
        assert!(plan.contains("mailbox_requests"), "{plan}");
    }
    Ok(())
}
