//! Device-only media accounting and retention (wireframes 9.8;
//! docs/guidelines/app.md F2–F3, F6, F8; envelopes.md E2; delivery.md D11–D13).

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, params};
mod types;
pub use types::{
    ClearMedia, DownloadPrefs, MediaPrefs, MediaPrefsResult, StorageChat, StorageUsage,
};

use crate::clock::unix_millis;
use crate::engine::Core;
use crate::messages::render_one;
use crate::outcome::Event;
use crate::session::Failure;
use crate::store::attachments::incoming::visible;
use crate::store::{StoreError, chats, messages, read_uint, sql_uint};

use super::prefs;

macro_rules! conversation {
    () => {
        "c.kind != 'own' AND c.state != 'superseded' AND c.group_id IS NOT NULL
         AND (c.kind != 'agent' OR EXISTS (SELECT 1 FROM members WHERE chat_id = c.id AND kind = 'agent'))"
    };
}

pub(crate) const MIGRATION: &str = "
    ALTER TABLE media_prefs ADD COLUMN keep_days INTEGER NOT NULL DEFAULT 0
        CHECK (keep_days IN (0, 30, 365));
    ALTER TABLE media_prefs ADD COLUMN expired_at INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE attachments ADD COLUMN auto_suppressed INTEGER NOT NULL DEFAULT 0
        CHECK (auto_suppressed IN (0, 1));
    CREATE INDEX attachments_cached_by_age ON attachments (at) WHERE state = 'cached';
";

impl DownloadPrefs {
    const KINDS: [&str; 4] = ["photo", "voice", "video", "file"];

    fn decode(value: &str) -> Self {
        let has = |kind| value.split(',').any(|listed| listed == kind);
        Self {
            photo: has("photo"),
            voice: has("voice"),
            video: has("video"),
            file: has("file"),
        }
    }

    /// The comma list attachment_auto_wants matches each kind against.
    fn encode(self) -> String {
        let chosen = [self.photo, self.voice, self.video, self.file];
        let kinds: Vec<_> = Self::KINDS
            .into_iter()
            .zip(chosen)
            .filter_map(|(kind, on)| on.then_some(kind))
            .collect();
        kinds.join(",")
    }
}

impl Core {
    pub async fn storage_usage(&self) -> StorageUsage {
        if !self.media_known() {
            return StorageUsage::MediaOff;
        }
        self.with_session(|session| {
            if session.agent.is_some() {
                return Err(Failure::State);
            }
            let store = self.db_path().metadata().map_err(|_| StoreError::Db)?.len();
            Ok(usage(session.store.conn(), unix_millis(), store)?)
        })
        .await
        .unwrap_or(StorageUsage::Failed)
    }

    pub async fn clear_chat_media(&self, chat_id: &str) -> ClearMedia {
        if !self.media_known() {
            return ClearMedia::MediaOff;
        }
        let result = self
            .with_session(|session| {
                if session.agent.is_some() {
                    return Err(Failure::State);
                }
                let me = session.identity;
                let cleared = session.store.tx(|tx| {
                    if !tx
                        .prepare_cached(concat!(
                            "SELECT 1 FROM chats c WHERE c.id = ?1 AND ",
                            conversation!()
                        ))?
                        .exists([chat_id])?
                    {
                        return Ok(None);
                    }
                    let retired = retire(tx, unix_millis(), Some(chat_id), None)?;
                    withdraw_plays(self, &retired.messages);
                    Ok(Some((retired.bytes, events(tx, retired.messages, &me)?)))
                })?;
                Ok(cleared)
            })
            .await;
        match result {
            Ok(Some((bytes, events))) => {
                publish(self, events);
                ClearMedia::Cleared { bytes }
            }
            Ok(None) => ClearMedia::NotFound,
            Err(_) => ClearMedia::Failed,
        }
    }

    pub async fn media_prefs(&self) -> MediaPrefsResult {
        if !self.media_known() {
            return MediaPrefsResult::MediaOff;
        }
        self.with_session(|session| {
            if session.agent.is_some() {
                return Err(Failure::State);
            }
            let prefs = read_prefs(session.store.conn())?;
            Ok(MediaPrefsResult::Ok { prefs })
        })
        .await
        .unwrap_or(MediaPrefsResult::Failed)
    }

    pub async fn set_media_prefs(&self, prefs: MediaPrefs) -> MediaPrefsResult {
        if !self.media_known() {
            return MediaPrefsResult::MediaOff;
        }
        if !matches!(prefs.keep_days, 0 | 30 | 365) {
            return MediaPrefsResult::Invalid;
        }
        let result = self.with_session(|session| {
            if session.agent.is_some() {
                return Err(Failure::State);
            }
            let me = session.identity;
            let views = session.store.tx(|tx| {
                let before = read_prefs(tx)?;
                tx.prepare_cached(
                    "UPDATE media_prefs SET wifi = ?1, cellular = ?2, keep_days = ?3,
                     autoplay_gif = ?4, autoplay_video = ?5,
                     expired_at = CASE WHEN keep_days != ?3 THEN 0 ELSE expired_at END WHERE id = 1",
                )?.execute(params![
                    prefs.wifi.encode(),
                    prefs.cellular.encode(),
                    prefs.keep_days,
                    prefs.autoplay_gif,
                    prefs.autoplay_video
                ])?;
                // Playback choices never change which bytes are wanted.
                let mut changed = Changed::new();
                if (before.wifi, before.cellular) != (prefs.wifi, prefs.cellular) {
                    for (chat, message) in prefs::refresh_wants(tx)? {
                        changed.entry(chat).or_default().insert(message);
                    }
                }
                events(tx, changed, &me)
            })?;
            // Told before the lock goes, in commit order: a transfer these
            // wake cannot settle and publish ahead of them.
            publish(self, views);
            Ok(())
        }).await;
        match result {
            Ok(()) => {
                expire(self, unix_millis()).await;
                MediaPrefsResult::Ok { prefs }
            }
            Err(_) => MediaPrefsResult::Failed,
        }
    }
}

fn read_prefs(conn: &Connection) -> Result<MediaPrefs, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT wifi, cellular, keep_days, autoplay_gif, autoplay_video
             FROM media_prefs WHERE id = 1",
        )?
        .query_row([], |row| {
            Ok(MediaPrefs {
                wifi: DownloadPrefs::decode(&row.get::<_, String>(0)?),
                cellular: DownloadPrefs::decode(&row.get::<_, String>(1)?),
                keep_days: row.get(2)?,
                autoplay_gif: row.get(3)?,
                autoplay_video: row.get(4)?,
            })
        })?)
}

fn usage(conn: &Connection, now_ms: u64, store: u64) -> Result<StorageUsage, StoreError> {
    let mut stmt = conn.prepare_cached(concat!(
        "SELECT c.id, coalesce(c.name, p.name, c.name_from_invite), sum(a.sealed_len) AS total,
                sum(CASE WHEN lower(substr(a.media_type, 1, 6)) IN ('image/', 'video/')
                         THEN a.sealed_len ELSE 0 END)
         FROM attachments a JOIN chats c ON c.id = a.chat_id
         LEFT JOIN contacts p ON p.identity = c.peer_identity AND p.removed = 0
         WHERE a.state = 'cached' AND a.local_path IS NOT NULL AND ",
        conversation!(),
        " AND ",
        visible!(),
        " GROUP BY c.id ORDER BY total DESC, c.id",
    ))?;
    let mut rows = stmt.query([sql_uint(now_ms)?])?;
    let (mut total, mut visual, mut other) = (store, 0_u64, store);
    let mut chats = Vec::new();
    while let Some(row) = rows.next()? {
        let bytes = read_uint(row, 2)?;
        let visuals = read_uint(row, 3)?;
        let remainder = bytes.checked_sub(visuals).ok_or(StoreError::Db)?;
        total = total.checked_add(bytes).ok_or(StoreError::Db)?;
        visual = visual.checked_add(visuals).ok_or(StoreError::Db)?;
        other = other.checked_add(remainder).ok_or(StoreError::Db)?;
        chats.push(StorageChat {
            chat_id: row.get(0)?,
            name: row.get(1)?,
            total: bytes,
            visual: visuals,
            other: remainder,
        });
    }
    Ok(StorageUsage::Ok {
        total,
        visual,
        other,
        store,
        chats,
    })
}

const HOUR_MS: u64 = 3_600_000;
const DAY_MS: u64 = 24 * HOUR_MS;
const RETIRE_PAGE: i64 = 64;

type Changed = BTreeMap<String, BTreeSet<String>>;

#[derive(Default)]
struct Retired {
    bytes: u64,
    messages: Changed,
}

fn keep_cutoff(now_ms: u64, last_ms: u64, keep_days: u16) -> Option<u64> {
    if keep_days == 0 || now_ms.saturating_sub(last_ms) < HOUR_MS {
        return None;
    }
    now_ms.checked_sub(u64::from(keep_days) * DAY_MS)
}

// The existing GC trigger queues both kinds of retired files. The cache
// worker aborts a stale download and excludes its lease from GC until joined.
fn retire(
    conn: &Connection,
    now_ms: u64,
    chat_id: Option<&str>,
    cutoff: Option<u64>,
) -> Result<Retired, StoreError> {
    let now = sql_uint(now_ms)?;
    let cutoff = cutoff.map(sql_uint).transpose()?;
    // Pages walk forward by rowid: each row is retired once, so the loop
    // ends however the update leaves the filter's columns.
    macro_rules! candidates {
        ($filter:literal) => {
            concat!(
                "SELECT a.rowid, a.chat_id, a.message_id,
                        CASE WHEN a.state = 'cached' AND a.local_path IS NOT NULL THEN a.sealed_len ELSE 0 END
                 FROM attachments a JOIN chats c ON c.id = a.chat_id
                 WHERE (a.blob_id IS NOT NULL OR a.state = 'cached') AND a.rowid > ?5 AND ",
                conversation!(), " AND ", visible!(), " AND ", $filter,
                " ORDER BY a.rowid LIMIT ?4",
            )
        };
    }
    let mut select = conn.prepare_cached(if chat_id.is_some() {
        candidates!(
            "a.chat_id = ?2 AND a.state IN ('remote', 'cached', 'downloading')
                     AND (a.auto_suppressed = 0 OR a.wanted != 0 OR a.play_demand != 0
                          OR a.local_path IS NOT NULL)"
        )
    } else {
        candidates!("a.at < ?3 AND a.state = 'cached'")
    })?;
    let mut update = conn.prepare_cached(
        "UPDATE attachments SET state = CASE WHEN blob_id IS NULL THEN 'gone' ELSE 'remote' END,
             auto_suppressed = 1, wanted = 0, play_demand = 0,
             transfer_id = NULL, local_path = NULL WHERE rowid = ?1",
    )?;
    let mut retired = Retired::default();
    let mut page = Vec::new();
    let mut after = 0i64;
    loop {
        let mut rows = select.query(params![now, chat_id, cutoff, RETIRE_PAGE, after])?;
        while let Some(row) = rows.next()? {
            let rowid: i64 = row.get(0)?;
            let chat: String = row.get(1)?;
            let message: String = row.get(2)?;
            retired.messages.entry(chat).or_default().insert(message);
            retired.bytes = retired
                .bytes
                .checked_add(read_uint(row, 3)?)
                .ok_or(StoreError::Db)?;
            page.push(rowid);
        }
        drop(rows);
        if page.is_empty() {
            return Ok(retired);
        }
        for rowid in page.drain(..) {
            update.execute([rowid])?;
            after = rowid;
        }
    }
}

/// A Play of a retired row neither continues nor leases it again: its
/// attempt closes under the session lock that retires the copy, and the
/// row's Play demand went with the copy (docs/guidelines/app.md F8).
fn withdraw_plays(core: &Core, retired: &Changed) {
    #[cfg(feature = "progressive-video")]
    core.inner.playback.withdraw(|chat, message| {
        retired
            .get(chat)
            .is_some_and(|messages| messages.contains(message))
    });
    #[cfg(not(feature = "progressive-video"))]
    let _ = (core, retired);
}

fn events(conn: &Connection, changed: Changed, me: &[u8; 32]) -> Result<Vec<Event>, StoreError> {
    changed
        .into_iter()
        .map(|(chat_id, ids)| {
            let chat = chats::by_id(conn, &chat_id)?.ok_or(StoreError::Db)?;
            let messages = ids
                .into_iter()
                .map(|id| {
                    let stored = messages::get(conn, &chat_id, &id)?.ok_or(StoreError::Db)?;
                    render_one(conn, &chat, me, &stored)
                })
                .collect::<Result<_, _>>()?;
            Ok(Event::MessagesChanged { chat_id, messages })
        })
        .collect()
}

fn publish(core: &Core, events: Vec<Event>) {
    for event in events {
        core.emit(event);
    }
    core.inner.cache_settled.notify_waiters();
    core.inner.cache_wake.notify_one();
    core.inner.media_wake.notify_one();
}

pub(crate) async fn expire(core: &Core, now_ms: u64) {
    if !core.media_known() {
        return;
    }
    let result = core
        .with_session(|session| {
            if session.agent.is_some() {
                return Ok(Vec::new());
            }
            let me = session.identity;
            Ok(session.store.tx(|tx| {
                let (keep, last) = tx
                    .prepare_cached("SELECT keep_days, expired_at FROM media_prefs WHERE id = 1")?
                    .query_row([], |row| Ok((row.get(0)?, read_uint(row, 1)?)))?;
                let Some(cutoff) = keep_cutoff(now_ms, last, keep) else {
                    return Ok(Vec::new());
                };
                let retired = retire(tx, now_ms, None, Some(cutoff))?;
                withdraw_plays(core, &retired.messages);
                tx.prepare_cached("UPDATE media_prefs SET expired_at = ?1 WHERE id = 1")?
                    .execute([sql_uint(now_ms)?])?;
                events(tx, retired.messages, &me)
            })?)
        })
        .await;
    if let Ok(events) = result
        && !events.is_empty()
    {
        publish(core, events);
    }
}

#[cfg(test)]
mod tests;
