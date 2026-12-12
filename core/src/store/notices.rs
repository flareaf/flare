//! Locally rendered account notices (ARCHITECTURE.md D12; app.md F6 and
//! envelopes.md E2). Keep dismissed ids so a replay cannot resurrect them.

use rusqlite::{Connection, params};

use super::StoreError;
use crate::outcome::{Notice, NoticeKind};

pub(crate) fn insert(conn: &Connection, notice: &Notice) -> Result<bool, StoreError> {
    let at = i64::try_from(notice.at).map_err(|_| StoreError::Db)?;
    let added = conn.execute(
        "INSERT INTO notices(id, event, name, approved_on, device_id, at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(id) DO NOTHING",
        params![
            notice.id,
            notice.event.as_str(),
            notice.name,
            notice.approved_on,
            notice.device_id,
            at
        ],
    )? != 0;
    if added
        && notice.event == NoticeKind::DeviceLinked
        && let Some(id) = &notice.device_id
    {
        super::link::name_device(conn, id, &notice.name)?;
    }
    Ok(added)
}

pub(crate) fn listed(conn: &Connection) -> Result<Vec<Notice>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT id, event, name, approved_on, device_id, at FROM notices
         WHERE dismissed = 0 ORDER BY at DESC, id",
    )?;
    let mut rows = statement.query([])?;
    let mut notices = Vec::new();
    while let Some(row) = rows.next()? {
        let event: String = row.get(1)?;
        if let Some(event) = NoticeKind::parse(&event) {
            notices.push(Notice {
                id: row.get(0)?,
                event,
                name: row.get(2)?,
                approved_on: row.get(3)?,
                device_id: row.get(4)?,
                at: row.get::<_, i64>(5)? as u64,
            });
        }
    }
    Ok(notices)
}

pub(crate) fn dismiss(conn: &Connection, id: &str) -> Result<bool, StoreError> {
    Ok(conn.execute("UPDATE notices SET dismissed = 1 WHERE id = ?1", [id])? != 0)
}
