//! Arrival-ordered request retention and one-time ask hints
//! (ARCHITECTURE.md D4; docs/guidelines/delivery.md D10).

use super::*;

fn database() -> Result<Connection, StoreError> {
    let conn = Connection::open_in_memory()?;
    conn.execute_batch(MIGRATION)?;
    Ok(conn)
}

fn request(key: u8) -> RequestRow {
    RequestRow {
        id: format!("request-{key}"),
        identity: [key; 32],
        handle: format!("handle_{key}"),
        token: format!("selector-{key}@cell.test/secret"),
        at: 50,
    }
}

#[test]
fn the_newest_hundred_are_kept_even_with_equal_timestamps() -> Result<(), StoreError> {
    let mut conn = database()?;
    let tx = conn.transaction()?;
    for key in 0..100 {
        assert!(put(&tx, &request(key))?);
    }

    let replay = RequestRow {
        id: "replay".into(),
        at: 51,
        ..request(1)
    };
    assert!(!put(&tx, &replay)?);
    let replacement = RequestRow {
        id: "replacement".into(),
        token: "new-selector@cell.test/secret".into(),
        at: 49,
        ..request(0)
    };
    assert!(put(&tx, &replacement)?);
    assert!(put(&tx, &request(100))?);
    tx.commit()?;

    let mut expected = vec![request(100), replacement];
    expected.extend((2..100).rev().map(request));
    let expected: Vec<_> = expected
        .into_iter()
        .map(|row| RequestSummary {
            id: row.id,
            handle: row.handle,
            at: row.at,
        })
        .collect();
    assert_eq!(list(&conn)?, expected);
    assert_eq!(get(&conn, "request-0")?, None);
    assert_eq!(get(&conn, "request-1")?, None);
    Ok(())
}

#[test]
fn requests_replace_only_their_own_key_and_can_be_deleted() -> Result<(), StoreError> {
    let mut conn = database()?;
    let tx = conn.transaction()?;
    let first = request(1);
    let second = request(2);
    assert!(put(&tx, &first)?);
    assert!(put(&tx, &second)?);

    for key in [1, 3] {
        let collision = RequestRow {
            id: second.id.clone(),
            token: "other-selector@cell.test/secret".into(),
            ..request(key)
        };
        assert!(put(&tx, &collision).is_err());
    }
    assert_eq!(get(&tx, &first.id)?.as_ref(), Some(&first));
    assert_eq!(get(&tx, &second.id)?.as_ref(), Some(&second));

    let replacement = RequestRow {
        id: "replacement".into(),
        handle: "new_handle".into(),
        ..request(1)
    };
    assert!(put(&tx, &replacement)?);
    tx.commit()?;

    assert!(!delete(&conn, &first.id)?);
    assert_eq!(get(&conn, &replacement.id)?.as_ref(), Some(&replacement));
    assert!(delete(&conn, &replacement.id)?);
    assert!(!delete_by_identity(&conn, &first.identity)?);
    assert!(delete_by_identity(&conn, &second.identity)?);
    assert_eq!(get(&conn, &second.id)?, None);
    Ok(())
}

#[test]
fn asks_expire_after_thirty_days_and_are_consumed_once() -> Result<(), StoreError> {
    let conn = database()?;
    let day = 86_400;
    let early = [1; 32];
    let expired = [2; 32];
    let boundary = [3; 32];
    let current = [4; 32];

    ask_put(&conn, &early, "early", "selector-1", 0)?;
    asks_expire(&conn, ASK_LIFETIME - 1)?;
    assert_eq!(ask_take(&conn, &early)?.as_deref(), Some("early"));

    ask_put(&conn, &expired, "expired", "selector-2", day)?;
    ask_put(&conn, &boundary, "boundary", "selector-3", 2 * day)?;
    ask_put(&conn, &current, "old_handle", "selector-4", day)?;
    ask_put(&conn, &current, "new_handle", "selector-5", 3 * day)?;
    asks_expire(&conn, 32 * day)?;
    assert_eq!(ask_take(&conn, &expired)?, None);
    assert_eq!(ask_take(&conn, &boundary)?, None);
    assert_eq!(ask_take(&conn, &current)?.as_deref(), Some("new_handle"));
    assert_eq!(ask_take(&conn, &current)?, None);
    Ok(())
}
