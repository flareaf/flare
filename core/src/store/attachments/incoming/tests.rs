//! Cache ownership and local policy regressions (docs/guidelines/envelopes.md E2;
//! wireframes 9.3, 9.8).

use super::*;
use crate::media::prefs;
use crate::outcome::Network;
use crate::store::attachments::{self, Incoming};
use crate::store::history::rows::tests::{GROUP, id, live, store};
use crate::store::messages::State;

fn attachment(kind: &str, waveform: bool) -> Incoming {
    Incoming {
        blob: BlobRef {
            blob_id: GROUP.into(),
            digest: Some([7; 32]),
            key: [9; 32],
            plain_len: 700,
        },
        media_type: kind.into(),
        name: None,
        width: None,
        height: None,
        duration_ms: None,
        waveform: waveform.then(|| "c2FtcGxl".into()),
        thumbnail: None,
        alt: None,
        sealed_len: crate::blob::padme::sealed_len(700),
        gone: false,
        long_form: false,
        pages: None,
        cover: None,
        // A legacy row: no commitments, so task 18 plays it (E12).
        progressive: None,
    }
}

#[test]
fn only_a_known_network_fetches_and_voice_follows_its_choice() -> Result<(), StoreError> {
    let conn = store()?;
    let message = live(&conn, "local", 1, 1, State::Received)?.message.id;
    let files = [
        attachment("application/pdf", false),
        attachment("application/zip", false),
        Incoming {
            alt: Some("A photo".into()),
            ..attachment("image/png", false)
        },
        attachment("audio/ogg", true),
        attachment("video/mp4", false),
        // Not a raster picture: a file, as on the library's Files tab.
        attachment("image/svg+xml", false),
        // Audio without a waveform is a file, not a voice note.
        attachment("audio/mpeg", false),
    ];
    attachments::insert(&conn, "local", &message, 1, &files)?;
    // Downloads and forwards read the description of exactly this file.
    let described = get(&conn, "local", &message, 2, 1)?.ok_or(StoreError::Db)?;
    assert_eq!(described.meta.alt.as_deref(), Some("A photo"));
    let plain = get(&conn, "local", &message, 1, 1)?.ok_or(StoreError::Db)?;
    assert_eq!(plain.meta.alt, None);
    let indexes = |exclude: &[&str]| -> Result<Vec<u32>, StoreError> {
        Ok(due(&conn, 1, exclude, 10)?
            .into_iter()
            .map(|file| file.index)
            .collect())
    };
    let manual = || -> Result<Vec<bool>, StoreError> {
        Ok(attachments::views(&conn, "local", &message)?
            .into_iter()
            .map(|view| view.manual_download)
            .collect())
    };
    // An unknown network fetches nothing by itself, and every row says so.
    assert_eq!(prefs::current_network(&conn)?, Network::Unknown);
    assert!(indexes(&[])?.is_empty());
    assert_eq!(manual()?, [true; 7]);
    // Wi-Fi's defaults: photos, voice and files.
    prefs::set_network(&conn, Network::Wifi)?;
    prefs::refresh_wants(&conn)?;
    assert_eq!(indexes(&[])?, [0, 1, 2, 3, 5, 6]);
    conn.execute("UPDATE media_prefs SET wifi = 'photo,voice'", [])?;
    prefs::refresh_wants(&conn)?;
    assert_eq!(indexes(&[])?, [2, 3], "the SVG follows Files");
    conn.execute("UPDATE media_prefs SET wifi = 'photo,voice,file'", [])?;
    prefs::refresh_wants(&conn)?;
    let auto = get(&conn, "local", &message, 0, 1)?.ok_or(StoreError::Db)?;
    assert!(bind(&conn, &auto, "auto", Path::new("media/auto.sealed"))?);
    assert_eq!(indexes(&["auto"])?, [1, 2, 3, 5, 6]);
    assert!(want(&conn, "local", &message, 1, 1)?);
    prefs::set_network(&conn, Network::Cellular)?;
    conn.execute("UPDATE media_prefs SET cellular = 'photo'", [])?;
    assert_eq!(
        prefs::refresh_wants(&conn)?,
        [("local".into(), message.clone())]
    );
    // Voice is off on cellular here: it waits for a tap, without a spinner.
    assert_eq!(indexes(&[])?, [1, 2]);
    let views = attachments::views(&conn, "local", &message)?;
    assert_eq!(views[0].state, AttachmentState::Remote);
    assert_eq!(manual()?, [true, false, false, true, true, true, true]);
    let auto = get(&conn, "local", &message, 0, 1)?.ok_or(StoreError::Db)?;
    assert!(!applicable(&conn, &auto, 1)?);
    assert!(want(&conn, "local", &message, 0, 1)?);
    assert!(applicable(&conn, &auto, 1)?);
    assert!(set_state(&conn, &auto, AttachmentState::Remote, None)?);
    let resumed = get(&conn, "local", &message, 0, 1)?.ok_or(StoreError::Db)?;
    assert_eq!(resumed.wanted, 2);
    assert_eq!(resumed.path, auto.path);
    assert_eq!(resumed.transfer_id, auto.transfer_id);
    // A new session forgets the network; both taps survive it.
    prefs::forget_network(&conn)?;
    assert_eq!(indexes(&[])?, [0, 1]);
    Ok(())
}

/// Both worker slots are busy, so this voice note is still a queued, remote
/// row: a rule change must still announce it, or it keeps its spinner.
#[test]
fn a_queued_voice_note_announces_its_new_rule() -> Result<(), StoreError> {
    let conn = store()?;
    let busy = live(&conn, "local", 1, 1, State::Received)?.message.id;
    let queued = live(&conn, "local", 2, 2, State::Received)?.message.id;
    prefs::set_network(&conn, Network::Wifi)?;
    attachments::insert(
        &conn,
        "local",
        &busy,
        1,
        &[
            attachment("image/png", false),
            attachment("image/png", false),
        ],
    )?;
    attachments::insert(&conn, "local", &queued, 2, &[attachment("audio/ogg", true)])?;
    for (index, slot) in [(0, "one"), (1, "two")] {
        let file = get(&conn, "local", &busy, index, 1)?.ok_or(StoreError::Db)?;
        let path = format!("media/{slot}.sealed");
        assert!(bind(&conn, &file, slot, Path::new(&path))?);
    }
    assert_eq!(indexes_of(&conn, &["one", "two"])?, [(queued.clone(), 0)]);
    let waiting = &attachments::views(&conn, "local", &queued)?[0];
    assert_eq!(waiting.state, AttachmentState::Remote);
    assert!(!waiting.manual_download, "on its way: progress, not a tap");
    // Cellular without voice: the queued note now waits for a tap, and says so.
    prefs::set_network(&conn, Network::Cellular)?;
    conn.execute("UPDATE media_prefs SET cellular = 'photo'", [])?;
    let changed = prefs::refresh_wants(&conn)?;
    assert!(changed.contains(&("local".into(), queued.clone())));
    assert!(attachments::views(&conn, "local", &queued)?[0].manual_download);
    Ok(())
}

fn indexes_of(conn: &Connection, busy: &[&str]) -> Result<Vec<(String, u32)>, StoreError> {
    Ok(due(conn, 1, busy, 10)?
        .into_iter()
        .map(|file| (file.message_id, file.index))
        .collect())
}

#[test]
fn an_expired_or_replaced_cache_copy_cannot_be_served() -> Result<(), StoreError> {
    let conn = store()?;
    let message = id(1);
    live(&conn, "local", 1, 1, State::Received)?;
    prefs::set_network(&conn, Network::Wifi)?;
    attachments::insert(
        &conn,
        "local",
        &message,
        1,
        &[attachment("image/png", false)],
    )?;
    let cache = Path::new("media");
    let path = cache.join("original.sealed");
    let pending = get(&conn, "local", &message, 0, 1)?.ok_or(StoreError::Db)?;
    assert!(bind(&conn, &pending, "original", &path)?);
    let bound = get(&conn, "local", &message, 0, 1)?.ok_or(StoreError::Db)?;
    assert!(set_state(&conn, &bound, AttachmentState::Cached, Some(0))?);
    assert!(source_is_current(&conn, "local", &message, 0, &[7; 32], 1)?);
    assert!(!source_is_current(
        &conn, "local", &message, 0, &[8; 32], 1
    )?);
    assert!(!set_state(&conn, &bound, AttachmentState::Gone, Some(0))?);
    assert!(want(&conn, "local", &message, 0, 1)?);
    let queued = garbage(&conn, cache, &[], 1)?;
    assert_eq!(queued, [("original".into(), path)]);
    assert!(garbage(&conn, cache, &["original"], 1)?.is_empty());
    assert!(garbage(&conn, Path::new("staging"), &[], 1)?.is_empty());
    let pending = get(&conn, "local", &message, 0, 1)?.ok_or(StoreError::Db)?;
    assert!(pending.path.is_none());
    assert!(pending.transfer_id.is_none());
    assert!(bind(
        &conn,
        &pending,
        "replacement",
        &cache.join("replacement.sealed")
    )?);
    let bound = get(&conn, "local", &message, 0, 1)?.ok_or(StoreError::Db)?;
    conn.execute("UPDATE messages SET expires_at = 2", [])?;
    assert!(applicable(&conn, &bound, 1)?);
    assert!(!applicable(&conn, &bound, 2)?);
    assert!(!want(&conn, "local", &message, 0, 2)?);
    assert!(get(&conn, "local", &message, 0, 2)?.is_none());
    assert!(host_file(&conn, "local", &message, 0)?.is_none());
    assert!(due(&conn, 2, &[], 1)?.is_empty());
    assert!(set_state(&conn, &bound, AttachmentState::Cached, Some(0))?);
    assert!(source_is_current(&conn, "local", &message, 0, &[7; 32], 1)?);
    assert!(!source_is_current(
        &conn, "local", &message, 0, &[7; 32], 2
    )?);
    Ok(())
}
