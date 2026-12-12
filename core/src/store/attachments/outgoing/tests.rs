//! Attachment ownership, publication and cleanup regressions
//! (docs/guidelines/envelopes.md E2, E3; docs/guidelines/delivery.md D11–D13).

use super::*;
use crate::MediaMeta;
use crate::media::intake::Intakes;
use crate::outcome::AttachmentState;
use crate::store::{attachments, schema};

fn store() -> Result<Connection, StoreError> {
    let mut conn = Connection::open_in_memory()?;
    conn.pragma_update(None, "foreign_keys", true)?;
    schema::migrate(&mut conn)?;
    conn.execute_batch(
        "INSERT INTO chats (id, group_id, mls_group_id, created_at, updated_at, state, kind, can_post)
         VALUES ('chat', 'group', x'01', 0, 0, 'active', 'person', 1);
         INSERT INTO messages (chat_id, id, mine, text, at, state)
         VALUES ('chat', 'message', 1, '', 0, 'sending');",
    )?;
    Ok(conn)
}

fn stage(
    conn: &Connection,
    dir: &std::path::Path,
    alts: &[Option<&str>],
) -> Result<Vec<String>, StoreError> {
    let intakes = Intakes::default();
    let mut ids = Vec::new();
    for alt in alts {
        let meta = MediaMeta {
            // Two files of one message may share a name.
            name: Some("hello.txt".into()),
            media_type: if alt.is_some() {
                "image/png"
            } else {
                "text/plain"
            }
            .into(),
            size: 5,
            width: None,
            height: None,
            duration_ms: None,
            waveform: None,
            thumbnail: None,
            alt: alt.map(str::to_owned),
        };
        let id = intakes
            .begin(dir, "chat", meta, false)
            .map_err(|_| StoreError::Db)?;
        intakes
            .put_chunk(&id, 0, b"hello")
            .map_err(|_| StoreError::Db)?;
        intakes.finish(&id).map_err(|_| StoreError::Db)?;
        ids.push(id);
    }
    let items = intakes.take("chat", &ids).map_err(|_| StoreError::Db)?;
    insert(conn, "chat", "message", 0, &items, Default::default())?;
    for item in items {
        item.staged.commit();
    }
    Ok(ids)
}

#[test]
fn expired_or_replaced_upload_cannot_finish_and_deletion_queues_its_ciphertext()
-> Result<(), StoreError> {
    let conn = store()?;
    let dir = tempfile::tempdir().map_err(|_| StoreError::Db)?;
    let ids = stage(&conn, dir.path(), &[None; 4])?;
    let mut ready = due(&conn, 9, &[ids[0].as_str(), ids[3].as_str()], 2)?;
    assert_eq!(ready.iter().map(|p| p.index).collect::<Vec<_>>(), [1, 2]);
    let mut upload = ready.remove(0);
    assert!(applicable(&conn, &upload, 9)?);
    conn.execute("UPDATE chats SET can_post = 0", [])?;
    assert!(!applicable(&conn, &upload, 9)?);
    assert!(due(&conn, 9, &[], 3)?.is_empty());
    conn.execute("UPDATE chats SET can_post = 1", [])?;
    std::mem::swap(&mut upload.transfer_id, &mut ready[0].transfer_id);
    assert!(!applicable(&conn, &upload, 9)?);
    assert!(!set_sent(&conn, &upload, "wrong-owner")?);
    std::mem::swap(&mut upload.transfer_id, &mut ready[0].transfer_id);

    conn.execute("UPDATE messages SET expires_at = 10", [])?;
    assert!(applicable(&conn, &upload, 9)?);
    assert!(!applicable(&conn, &upload, 10)?);
    assert!(due(&conn, 10, &[], 3)?.is_empty());
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM messages", [])?;
    assert!(!garbage_under(&tx, dir.path(), 4)?.is_empty());
    tx.rollback()?;
    assert!(garbage_under(&conn, dir.path(), 4)?.is_empty());
    assert!(attachments::has_any(&conn, "chat", "message")?);

    conn.execute("DELETE FROM messages", [])?;
    assert!(!applicable(&conn, &upload, 9)?);
    assert!(paths(&conn)?.is_empty());
    let queued = garbage_under(&conn, dir.path(), 4)?;
    assert!(queued.contains(&(upload.transfer_id.clone(), upload.staged)));
    for id in &ids {
        assert!(queued.contains(&(id.clone(), dir.path().join(format!("{id}.sealed")))));
    }
    garbage_done(&conn, &upload.transfer_id)?;
    assert!(
        garbage_under(&conn, dir.path(), 4)?
            .iter()
            .all(|(id, _)| id != &upload.transfer_id)
    );
    Ok(())
}

#[test]
fn retry_preserves_uploaded_siblings_and_wire_waits_for_the_whole_message() -> Result<(), StoreError>
{
    let conn = store()?;
    let dir = tempfile::tempdir().map_err(|_| StoreError::Db)?;
    let ids = stage(
        &conn,
        dir.path(),
        &[Some("First beach"), Some("Second beach")],
    )?;
    let pending = due(&conn, 0, &[], 3)?;
    assert!(set_sent(&conn, &pending[0], "first")?);
    assert!(set_failed(&conn, &pending[1])?);
    assert!(wire(&conn, "chat", "message")?.is_none());
    conn.execute("UPDATE messages SET state = 'failed'", [])?;
    assert!(can_cancel(&conn, "chat", "message")?);
    assert!(!retry(&conn, "chat", "missing")?);
    assert!(retry(&conn, "chat", "message")?);
    conn.execute("UPDATE messages SET state = 'sending'", [])?;
    let resuming = due(&conn, 0, &[], 3)?;
    assert_eq!(resuming.len(), 1);
    assert_eq!(resuming[0].transfer_id, ids[1]);
    assert!(set_sent(&conn, &resuming[0], "second")?);

    let wire = wire(&conn, "chat", "message")?.ok_or(StoreError::Db)?;
    assert_eq!(
        wire.iter()
            .map(|file| file.blob_id.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert_eq!(wire[1].digest, b64url(&resuming[0].sealed.digest));
    // Each file keeps its own description at its own index.
    assert_eq!(
        wire.iter()
            .map(|file| file.alt.as_deref())
            .collect::<Vec<_>>(),
        [Some("First beach"), Some("Second beach")]
    );
    let views = attachments::views(&conn, "chat", "message")?;
    assert_eq!(views[0].alt.as_deref(), Some("First beach"));
    assert_eq!(views[1].alt.as_deref(), Some("Second beach"));
    assert_eq!(views[1].state, AttachmentState::Sent);
    assert_eq!(views[1].transfer_id.as_deref(), Some(ids[1].as_str()));
    let view = serde_json::to_value(&views[1]).map_err(|_| StoreError::Db)?;
    for private in ["key", "digest", "blobId", "localPath"] {
        assert!(view.get(private).is_none());
    }
    conn.execute(
        "INSERT INTO outbox (key, chat_id, kind, message_id, created_at)
         VALUES ('key', 'chat', 'message', 'message', 0)",
        [],
    )?;
    assert!(!can_cancel(&conn, "chat", "message")?);
    Ok(())
}

#[test]
fn a_forward_guard_stays_with_its_message_until_queue_commit() -> Result<(), StoreError> {
    let conn = store()?;
    conn.execute(
        "INSERT INTO messages (chat_id, id, mine, text, at, state)
         VALUES ('chat', 'other', 1, '', 0, 'sending')",
        [],
    )?;
    require_no_agents(&conn, "chat", "message")?;
    require_no_agents(&conn, "chat", "other")?;
    let tx = conn.unchecked_transaction()?;
    assert!(!take_no_agents(&tx, "elsewhere", "message")?);
    assert!(take_no_agents(&tx, "chat", "message")?);
    tx.rollback()?;
    assert!(take_no_agents(&conn, "chat", "message")?);
    assert!(!take_no_agents(&conn, "chat", "message")?);
    conn.execute("DELETE FROM messages WHERE id = 'other'", [])?;
    assert!(!take_no_agents(&conn, "chat", "other")?);
    Ok(())
}

/// E12: each staged copy commits to its own ciphertext, a forwarded copy
/// resealed under a fresh key included, and its wire pointer carries
/// exactly those commitments.
#[cfg(feature = "progressive-video")]
#[test]
fn outgoing_commitments_bind_the_exact_resealed_file() -> Result<(), StoreError> {
    use crate::blob::segments::commitments;
    const CHUNK: usize = 1024 * 1024;
    let dir = tempfile::tempdir().map_err(|_| StoreError::Db)?;
    let intakes = Intakes::default();
    let plain: Vec<u8> = (0..1_500_000u32).map(|at| at as u8).collect();
    let meta = MediaMeta {
        name: None,
        media_type: "video/mp4".into(),
        size: plain.len() as u64,
        width: None,
        height: None,
        duration_ms: None,
        waveform: None,
        thumbnail: None,
        alt: None,
    };
    let mut ids = Vec::new();
    for forwarded in [false, true] {
        let id = if forwarded {
            intakes.begin_copy(dir.path(), "chat", meta.clone())
        } else {
            intakes.begin(dir.path(), "chat", meta.clone(), false)
        }
        .map_err(|_| StoreError::Db)?;
        for (number, chunk) in plain.chunks(CHUNK).enumerate() {
            intakes
                .put_chunk(&id, (number * CHUNK) as u64, chunk)
                .map_err(|_| StoreError::Db)?;
        }
        intakes.finish(&id).map_err(|_| StoreError::Db)?;
        ids.push(id);
    }
    let items = intakes.take("chat", &ids).map_err(|_| StoreError::Db)?;
    let mut seen = Vec::new();
    for item in &items {
        let sealed = std::fs::read(item.staged.path()).map_err(|_| StoreError::Db)?;
        let expected = commitments(&sealed).map(|groups| groups.as_bytes().to_vec());
        assert_eq!(item.progressive.as_deref(), expected.as_deref());
        assert_eq!(expected.as_ref().map(Vec::len), Some(64));
        seen.push(expected);
    }
    assert_ne!(seen[0], seen[1]);
    let conn = store()?;
    insert(&conn, "chat", "message", 0, &items, Default::default())?;
    conn.execute(
        "UPDATE attachments SET state = 'sent', blob_id = 'blob@localhost:1'",
        [],
    )?;
    let pointers = wire(&conn, "chat", "message")?.ok_or(StoreError::Db)?;
    for (pointer, expected) in pointers.iter().zip(&seen) {
        assert_eq!(pointer.progressive_v1, expected.as_deref().map(b64url));
    }
    for item in items {
        item.staged.commit();
    }
    Ok(())
}
