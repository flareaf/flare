//! Preserve the own-group binding across migrations (ARCHITECTURE.md D5;
//! docs/guidelines/envelopes.md E2).

use rusqlite::Connection;

use super::{MIGRATIONS, migrate};
use crate::store::{StoreError, account, own};

#[test]
fn an_existing_own_binding_survives_enabling_shared_state() -> Result<(), StoreError> {
    let mut conn = Connection::open_in_memory()?;
    const OWN_GROUP_VERSION: usize = 14;
    for migration in &MIGRATIONS[..OWN_GROUP_VERSION] {
        conn.execute_batch(migration)?;
    }
    conn.pragma_update(None, "user_version", OWN_GROUP_VERSION as i64)?;
    account::insert(&conn, "Ana", "cell.test", 0)?;
    conn.execute(
        "INSERT INTO own_group(singleton, group_id) VALUES (1, 'own@cell.test')",
        [],
    )?;
    migrate(&mut conn)?;
    assert_eq!(own::delivery_id(&conn)?.as_deref(), Some("own@cell.test"));
    assert!(account::get(&conn)?.is_some_and(|account| account.device_name.is_none()));
    Ok(())
}
