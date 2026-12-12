//! Local checkpoint and watch persistence, including reopen and linking (K6, E2).

use super::*;
use crate::codec::b64url;
use crate::store::{Store, account};

fn checkpoint(size: u64, tag: u8) -> Checkpoint {
    let vrf_key = [8; 32];
    Checkpoint {
        cell_key: [9; 32],
        vrf_key,
        kept: Kept {
            size,
            frontier: vec![[tag; 32]; size.count_ones() as usize],
            head: LogHead {
                size,
                root: b64url(&[tag; 32]),
                as_of: "2026-12-05T00:00:00Z".into(),
                signature: b64url(&[0; 64]),
                consistency: Vec::new(),
                vrf_key: b64url(&vrf_key),
            },
        },
        checked_at: 100 + size,
    }
}

#[test]
fn a_checkpoint_cannot_regress_fork_or_replace_pinned_keys() -> Result<(), StoreError> {
    let dir = tempfile::tempdir().map_err(|_| StoreError::Db)?;
    let disk = dir.path().join("checkpoint.db");
    let mut store = Store::open(&disk, &[3; 32])?;
    let first = checkpoint(1, 1);
    let advanced = checkpoint(2, 2);
    store.tx(|tx| put(tx, None, &first))?;
    store.tx(|tx| put(tx, Some(&first), &advanced))?;

    assert!(store.tx(|tx| put(tx, Some(&advanced), &first)).is_err());
    assert!(
        store
            .tx(|tx| put(tx, Some(&advanced), &checkpoint(2, 3)))
            .is_err()
    );
    assert!(
        store
            .tx(|tx| put(tx, Some(&first), &checkpoint(4, 4)))
            .is_err()
    );
    assert!(store.tx(|tx| put(tx, None, &checkpoint(4, 4))).is_err());
    let mut changed_directory = checkpoint(4, 4);
    changed_directory.cell_key = [99; 32];
    assert!(
        store
            .tx(|tx| put(tx, Some(&advanced), &changed_directory))
            .is_err()
    );
    let mut changed_vrf = checkpoint(4, 4);
    changed_vrf.vrf_key = [88; 32];
    changed_vrf.kept.head.vrf_key = b64url(&changed_vrf.vrf_key);
    assert!(
        store
            .tx(|tx| put(tx, Some(&advanced), &changed_vrf))
            .is_err()
    );
    let mut invalid = checkpoint(4, 4);
    invalid.kept.frontier.clear();
    assert!(store.tx(|tx| put(tx, Some(&advanced), &invalid)).is_err());
    let mut older_cadence = advanced.clone();
    older_cadence.checked_at = 0;
    store.tx(|tx| put(tx, Some(&advanced), &older_cadence))?;

    drop(store);
    let store = Store::open(&disk, &[3; 32])?;
    let saved = get(store.conn())?.ok_or(StoreError::Db)?;
    assert_eq!(saved.kept.head.root, advanced.kept.head.root);
    assert_eq!(saved.kept.frontier, advanced.kept.frontier);
    assert_eq!(saved.checked_at, advanced.checked_at);
    assert_eq!(
        (saved.cell_key, saved.vrf_key),
        (first.cell_key, first.vrf_key)
    );
    Ok(())
}

fn watch(handle: &str, slot: u8, from: u64) -> Watch {
    Watch {
        handle: handle.into(),
        slot: [slot; 32],
        from,
    }
}

fn progress(size: u64, consumed: u64) -> WatchProgress {
    WatchProgress {
        size,
        consumed,
        replay: false,
    }
}

#[test]
fn cutover_keeps_the_first_baseline_and_resumes_ordered_progress() -> Result<(), StoreError> {
    let dir = tempfile::tempdir().map_err(|_| StoreError::Db)?;
    let disk = dir.path().join("incumbent.db");
    let mut store = Store::open(&disk, &[3; 32])?;
    account::insert(store.conn(), "Ana", "cell.test", 0)?;
    let first = checkpoint(2, 2);
    let head = checkpoint(12, 12);
    let ana = watch("ana", 1, 2);
    let next = watch("ana2", 2, 12);
    let fresh = handle_state(store.conn())?;
    store.tx(|tx| {
        put(tx, None, &first)?;
        record_take(tx, &fresh, &ana, 3)?;
        Ok(())
    })?;
    let has_ana = handle_state(store.conn())?;
    store.tx(|tx| {
        put(tx, Some(&first), &head)?;
        put_watch_progress(tx, &ana, &progress(2, 0), &progress(12, 1), &[])?;
        record_take(tx, &has_ana, &next, 13)?;
        Ok(())
    })?;
    assert!(store.tx(|tx| record_free(tx, &has_ana, 14)).is_err());
    let switched = handle_state(store.conn())?;
    assert_eq!(switched.active.as_deref(), Some("ana2"));
    assert_eq!(
        switched
            .acts
            .iter()
            .map(|act| (act.handle.as_str(), act.kind))
            .collect::<Vec<_>>(),
        [
            ("ana", ActKind::Take),
            ("ana", ActKind::Free),
            ("ana2", ActKind::Take)
        ]
    );
    let mut frames = act_page(store.conn(), 0, 3)?;
    drop(store);

    let mut store = Store::open(&disk, &[3; 32])?;
    assert_eq!(watch_progress(store.conn(), &ana)?, progress(12, 1));
    assert_eq!(handle_state(store.conn())?, switched);
    assert!(watch_progress(store.conn(), &watch("ana", 1, 12)).is_err());
    store.tx(|tx| record_take(tx, &switched, &watch("ana", 1, 12), 14))?;
    assert_eq!(handle_state(store.conn())?.watches[0], ana);

    let mut linked = Store::open(&dir.path().join("linked.db"), &[4; 32])?;
    account::insert(linked.conn(), "Ana", "cell.test", 1)?;
    linked.tx(|tx| {
        put(tx, None, &head)?;
        // The live third act can precede the new device's first seed page.
        let last = frames.pop().ok_or(StoreError::Db)?;
        assert!(!ingest_acts(tx, vec![last])?);
        assert!(ingest_acts(tx, frames.clone())?);
        Ok(())
    })?;
    assert_eq!(watch_progress(linked.conn(), &ana)?, progress(2, 0));
    frames[0].from = 12;
    assert!(!linked.tx(|tx| ingest_acts(tx, frames))?);
    assert_eq!(handle_state(linked.conn())?, switched);
    assert_eq!(watch_progress(linked.conn(), &ana)?, progress(2, 0));
    Ok(())
}

#[test]
fn an_imported_act_replays_only_its_slot_and_keeps_global_evidence() -> Result<(), StoreError> {
    let dir = tempfile::tempdir().map_err(|_| StoreError::Db)?;
    let disk = dir.path().join("replay.db");
    let mut store = Store::open(&disk, &[3; 32])?;
    account::insert(store.conn(), "Ana", "cell.test", 0)?;
    let ana = watch("ana", 1, 2);
    let first = checkpoint(2, 2);
    let head = checkpoint(8, 8);
    let no_handle = handle_state(store.conn())?;
    store.tx(|tx| {
        put(tx, None, &first)?;
        record_take(tx, &no_handle, &ana, 3)?;
        put(tx, Some(&first), &head)
    })?;
    let freed = Observation {
        index: 4,
        kind: ObservationKind::ServerFreed,
    };
    let foreign = Observation {
        index: 6,
        kind: ObservationKind::Foreign,
    };
    store.tx(|tx| {
        assert_eq!(
            put_watch_progress(
                tx,
                &ana,
                &progress(2, 0),
                &progress(8, 1),
                &[freed, foreign]
            )?,
            [freed, foreign]
        );
        assert!(put_vrf_observation(tx, 7)?);
        Ok(())
    })?;
    assert!(store.tx(|tx| ingest_acts(
        tx,
        vec![crate::content::HandleActFrame {
            seq: 2,
            handle: ana.handle.clone(),
            kind: crate::content::HandleActKind::Free,
            slot: ana.slot,
            from: ana.from,
            at: 4,
        }]
    ))?);
    drop(store);

    let mut store = Store::open(&disk, &[3; 32])?;
    let replay = watch_progress(store.conn(), &ana)?;
    assert_eq!(
        replay,
        WatchProgress {
            replay: true,
            ..progress(8, 1)
        }
    );
    assert!(
        store
            .tx(|tx| put_watch_progress(tx, &ana, &progress(8, 1), &progress(8, 2), &[]))
            .is_err()
    );
    store.tx(|tx| {
        assert!(put_watch_progress(tx, &ana, &replay, &progress(8, 2), &[foreign])?.is_empty());
        assert!(!put_vrf_observation(tx, 7)?);
        Ok(())
    })?;
    assert_eq!(watch_progress(store.conn(), &ana)?, progress(8, 2));
    let outstanding = store.conn().query_row(
        "SELECT max(leaf_index), count(*) FROM handle_observations WHERE handle = 'ana'",
        [],
        |row| Ok((read_uint(row, 0)?, read_uint(row, 1)?)),
    )?;
    assert_eq!(outstanding, (6, 1));
    Ok(())
}
