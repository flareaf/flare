//! Download policy local to this device (wireframes 9.8;
//! docs/guidelines/app.md F2, F6; envelopes.md E2). Only a known network
//! downloads anything by itself; a voice note follows its own choice.

use std::collections::BTreeSet;

use rusqlite::{Connection, params};

use crate::outcome::Network;
use crate::store::attachments::incoming::visible;
use crate::store::{StoreError, sql_uint};

macro_rules! update_auto {
    ($($tail:expr),+) => {
        concat!(
            "UPDATE attachments AS a SET wanted = p.wanted FROM attachment_auto_wants p
             WHERE (a.chat_id, a.message_id, a.idx) = (p.chat_id, p.message_id, p.idx)
               AND a.state IN ('remote', 'downloading') AND a.wanted < 2 AND a.wanted != p.wanted",
            $($tail),+
        )
    };
}

pub(crate) const MIGRATION: &str = concat!(
    "CREATE TABLE media_prefs (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        wifi TEXT NOT NULL DEFAULT 'photo,voice,file',
        cellular TEXT NOT NULL DEFAULT 'photo,voice',
        network TEXT NOT NULL DEFAULT 'unknown' CHECK (network IN ('wifi', 'cellular', 'unknown'))
     );
     INSERT INTO media_prefs (id) VALUES (1);
     CREATE VIEW attachment_auto_wants AS
     SELECT chat_id, message_id, idx, CASE WHEN kind = 'voice' THEN 1 ELSE
         instr(',' || CASE WHEN network = 'cellular' THEN cellular ELSE wifi END || ',',
               ',' || kind || ',') > 0 END AS wanted
     FROM (SELECT a.chat_id, a.message_id, a.idx, CASE
         WHEN lower(substr(a.media_type, 1, 6)) = 'image/' THEN 'photo'
         WHEN lower(substr(a.media_type, 1, 6)) = 'video/' THEN 'video'
         WHEN lower(substr(a.media_type, 1, 6)) = 'audio/' AND a.waveform IS NOT NULL THEN 'voice'
         ELSE 'file' END AS kind
         FROM attachments a), media_prefs WHERE media_prefs.id = 1;",
    update_auto!(";"),
);

/// Every kind, voice included, follows the choice for the reported network;
/// an unknown network fetches nothing until a tap. A picture is one of the
/// raster types the library shows as Media; SVG and any other `image/` type
/// is a file, as on the library's Files tab. Device playback choices start
/// off and never change what is fetched. The network the previous session
/// reported is forgotten.
pub(crate) const POLICY_MIGRATION: &str = concat!(
    "ALTER TABLE media_prefs ADD COLUMN autoplay_gif INTEGER NOT NULL DEFAULT 0
         CHECK (autoplay_gif IN (0, 1));
     ALTER TABLE media_prefs ADD COLUMN autoplay_video INTEGER NOT NULL DEFAULT 0
         CHECK (autoplay_video IN (0, 1));
     UPDATE media_prefs SET network = 'unknown';
     DROP VIEW attachment_auto_wants;
     CREATE VIEW attachment_auto_wants AS
     SELECT chat_id, message_id, idx, CASE network
         WHEN 'wifi' THEN instr(',' || wifi || ',', ',' || kind || ',') > 0
         WHEN 'cellular' THEN instr(',' || cellular || ',', ',' || kind || ',') > 0
         ELSE 0 END AS wanted
     FROM (SELECT a.chat_id, a.message_id, a.idx, CASE
         WHEN lower(a.media_type) IN (",
    super::raster_sql!(),
    ") THEN 'photo'
         WHEN lower(substr(a.media_type, 1, 6)) = 'video/' THEN 'video'
         WHEN lower(substr(a.media_type, 1, 6)) = 'audio/' AND a.waveform IS NOT NULL THEN 'voice'
         ELSE 'file' END AS kind
         FROM attachments a), media_prefs WHERE media_prefs.id = 1;",
    update_auto!(" AND a.auto_suppressed = 0;"),
);

pub(crate) fn current_network(conn: &Connection) -> Result<Network, StoreError> {
    Ok(conn
        .prepare_cached("SELECT network FROM media_prefs WHERE id = 1")?
        .query_row([], |row| match row.get_ref(0)? {
            rusqlite::types::ValueRef::Text(b"wifi") => Ok(Network::Wifi),
            rusqlite::types::ValueRef::Text(b"cellular") => Ok(Network::Cellular),
            rusqlite::types::ValueRef::Text(b"unknown") => Ok(Network::Unknown),
            _ => Err(rusqlite::Error::InvalidQuery),
        })?)
}

pub(crate) fn set_network(conn: &Connection, network: Network) -> Result<(), StoreError> {
    let network = match network {
        Network::Wifi => "wifi",
        Network::Cellular => "cellular",
        Network::Unknown => "unknown",
    };
    conn.prepare_cached("UPDATE media_prefs SET network = ?1 WHERE id = 1")?
        .execute([network])?;
    Ok(())
}

/// A loading session has no network report yet: automatic wants drop to
/// what an unknown network fetches (nothing) before any worker runs, and
/// no Play of an earlier session still demands a row. Explicit taps and
/// cleared copies keep their own state. Returns the messages whose rows
/// now wait for a tap, for the views to hear of.
pub(crate) fn forget_network(conn: &Connection) -> Result<Vec<(String, String)>, StoreError> {
    crate::store::attachments::demand::reset(conn)?;
    set_network(conn, Network::Unknown)?;
    refresh_wants(conn)
}

/// Apply the policy to all attachments of the just-inserted received message.
pub(crate) fn wants(conn: &Connection, chat_id: &str, message_id: &str) -> Result<(), StoreError> {
    conn.prepare_cached(update_auto!(
        " AND a.auto_suppressed = 0 AND (a.chat_id, a.message_id) = (?1, ?2)"
    ))?
    .execute(params![chat_id, message_id])?;
    Ok(())
}

/// The messages whose rows changed automatic wants. A remote row's view
/// changes too: whether it waits for a tap (`manual_download`) is its want.
pub(crate) fn refresh_wants(conn: &Connection) -> Result<Vec<(String, String)>, StoreError> {
    let mut stmt = conn.prepare_cached(update_auto!(
        " AND a.auto_suppressed = 0 AND ",
        visible!(),
        " RETURNING chat_id, message_id"
    ))?;
    let mut rows = stmt.query([sql_uint(crate::clock::unix_millis())?])?;
    let mut changed = BTreeSet::new();
    while let Some(row) = rows.next()? {
        changed.insert((row.get(0)?, row.get(1)?));
    }
    Ok(changed.into_iter().collect())
}
