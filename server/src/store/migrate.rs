//! Migrations (ARCHITECTURE.md D9, D16; docs/threesix-lineage.md "Kept as
//! is"): SQL files built into the program, applied in order, each once and
//! in its own transaction. `PRAGMA user_version` counts those applied.

use rusqlite::Connection;

use super::{StoreError, StoreResult};

/// Every migration, in order. A task adds its file and one line at the end.
/// A migration that has been committed is never edited.
pub const MIGRATIONS: &[(&str, &str)] = &[
    ("0001_init", include_str!("../../migrations/0001_init.sql")),
    (
        "0002_challenges",
        include_str!("../../migrations/0002_challenges.sql"),
    ),
    (
        "0003_accounts",
        include_str!("../../migrations/0003_accounts.sql"),
    ),
    ("0004_keys", include_str!("../../migrations/0004_keys.sql")),
    (
        "0005_mailbox",
        include_str!("../../migrations/0005_mailbox.sql"),
    ),
    (
        "0006_handed_out",
        include_str!("../../migrations/0006_handed_out.sql"),
    ),
    ("0007_cell", include_str!("../../migrations/0007_cell.sql")),
    (
        "0008_mailbox_layout",
        include_str!("../../migrations/0008_mailbox_layout.sql"),
    ),
    (
        "0009_key_packages_claimed",
        include_str!("../../migrations/0009_key_packages_claimed.sql"),
    ),
    (
        "0010_groups",
        include_str!("../../migrations/0010_groups.sql"),
    ),
    (
        "0011_mailbox_held",
        include_str!("../../migrations/0011_mailbox_held.sql"),
    ),
    (
        "0012_welcome_tickets",
        include_str!("../../migrations/0012_welcome_tickets.sql"),
    ),
    (
        "0013_key_package_age",
        include_str!("../../migrations/0013_key_package_age.sql"),
    ),
    (
        "0014_log_leaves",
        include_str!("../../migrations/0014_log_leaves.sql"),
    ),
    (
        "0015_handles",
        include_str!("../../migrations/0015_handles.sql"),
    ),
    (
        "0016_link_windows",
        include_str!("../../migrations/0016_link_windows.sql"),
    ),
    (
        "0017_agents",
        include_str!("../../migrations/0017_agents.sql"),
    ),
    (
        "0018_blobs",
        include_str!("../../migrations/0018_blobs.sql"),
    ),
    (
        "0019_homes",
        include_str!("../../migrations/0019_homes.sql"),
    ),
    (
        "0020_outbox",
        include_str!("../../migrations/0020_outbox.sql"),
    ),
    (
        "0021_key_log_vrf",
        include_str!("../../migrations/0021_key_log_vrf.sql"),
    ),
    (
        "0022_blob_quota",
        include_str!("../../migrations/0022_blob_quota.sql"),
    ),
    (
        "0023_backups",
        include_str!("../../migrations/0023_backups.sql"),
    ),
    (
        "0024_push_targets",
        include_str!("../../migrations/0024_push_targets.sql"),
    ),
    (
        "0025_group_creations",
        include_str!("../../migrations/0025_group_creations.sql"),
    ),
    (
        "0026_contact_reach",
        include_str!("../../migrations/0026_contact_reach.sql"),
    ),
    (
        "0027_membership_notices",
        include_str!("../../migrations/0027_membership_notices.sql"),
    ),
    (
        "0028_account_purge",
        include_str!("../../migrations/0028_account_purge.sql"),
    ),
    (
        "0029_engagements",
        include_str!("../../migrations/0029_engagements.sql"),
    ),
    (
        "0030_drop_backups",
        include_str!("../../migrations/0030_drop_backups.sql"),
    ),
];

/// How many migrations the database has had.
pub fn version(conn: &Connection) -> StoreResult<usize> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    usize::try_from(version).map_err(|_| StoreError::Migration("the schema version is negative"))
}

/// Applies every migration the database has not had, each in one
/// transaction with its version number. Returns how many it applied.
pub fn apply(conn: &mut Connection) -> StoreResult<usize> {
    let done = version(conn)?;
    if done > MIGRATIONS.len() {
        return Err(StoreError::Migration("database is newer than this program"));
    }
    for (number, (_name, sql)) in (1i64..).zip(MIGRATIONS).skip(done) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", number)?;
        tx.commit()?;
    }
    Ok(MIGRATIONS.len() - done)
}
