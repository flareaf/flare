//! The owner's monitor and what it judges (docs/guidelines/keys.md K5, K6;
//! decision 42): a binding or tombstone of a handle that its owner did not
//! make is seen, even one with the owner's own commitment out of the
//! account's own acts; the owner's own changes, an earlier holder's and the
//! migration's raise nothing.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::StatusCode;
use flare_server::keylog::leaf::{self, Kind, Leaf};
use flare_server::keylog::log::SETTLE_SECS;
use flare_server::store::handles::HOLD_SECS;
use support::TestCell;
use support::client::TestClient;
use support::keylog::{
    append, bytes, get, key, opening_for, remove_handle, reopen_cell, server_tombstone,
    take_handle, verify_lookup,
};
use support::monitor::{Monitor, Report, Seen, kinds_at, take, watching};

/// What `client`'s monitor finds at its handle's slot, judged from `from`
/// against the account's own `acts` there.
async fn report(
    cell: &TestCell,
    monitor: &mut Monitor,
    leaves: &mut Vec<Seen>,
    (client, handle, slot, from): (&TestClient, &str, [u8; 32], u64),
    acts: &[Kind],
) -> Report {
    cell.advance(SETTLE_SECS);
    leaves.extend(monitor.catch_up(cell).await.unwrap());
    let opened = (opening_for(client, handle), key(client));
    Monitor::report(leaves, (slot, from), opened, acts)
}

#[tokio::test]
async fn a_rogue_binding_is_seen_by_the_owners_monitor() {
    let cell = TestCell::start().await;
    let sam = TestClient::new_account(&cell).await;
    let (mut monitor, mut leaves) = watching(&cell).await;
    let from = monitor.size;
    let slot = take(&cell, &monitor, &sam, "sam").await;
    let rogue = append(&cell, Leaf::binding(slot, [0x66; 32], [0x77; 32])).await;
    let watch = (&sam, "sam", slot, from);
    let found = report(&cell, &mut monitor, &mut leaves, watch, &[Kind::Binding]).await;
    assert_eq!(found.foreign, vec![rogue]);
    // A lookup by anyone else shows the rogue key, and verifies: what
    // catches it is the owner's monitor.
    let record = get(&cell, "/v1/handles/sam").await.json();
    assert_eq!(bytes::<32>(&record["identity_key"]), [0x77; 32]);
    assert!(verify_lookup(
        &record,
        "sam",
        &monitor.cell_key,
        &monitor.vrf_key
    ));
    let tombstone = append(&cell, Leaf::tombstone(slot, [0x67; 32], key(&sam))).await;
    let found = report(&cell, &mut monitor, &mut leaves, watch, &[Kind::Binding]).await;
    assert_eq!(found.foreign, vec![rogue, tombstone]);
}

#[tokio::test]
async fn an_owners_own_changes_raise_no_alarm() {
    let cell = TestCell::start().await;
    let sam = TestClient::new_account(&cell).await;
    let (mut monitor, mut leaves) = watching(&cell).await;
    let from = monitor.size;
    let slot = take(&cell, &monitor, &sam, "sam").await;
    take(&cell, &monitor, &sam, "sam_two").await;
    cell.advance(HOLD_SECS);
    take(&cell, &monitor, &sam, "sam").await;
    // A binding, its tombstone and the binding again: the account's acts.
    let acts = [Kind::Binding, Kind::Tombstone, Kind::Binding];
    let watch = (&sam, "sam", slot, from);
    let found = report(&cell, &mut monitor, &mut leaves, watch, &acts).await;
    assert_eq!(found, Report::default());
    assert_eq!(kinds_at(&leaves, slot), acts);
}

#[tokio::test]
async fn a_tombstone_frees_the_handle_and_names_nothing() {
    let cell = TestCell::start().await;
    let sam = TestClient::new_account(&cell).await;
    let (mut monitor, mut leaves) = watching(&cell).await;
    let from = monitor.size;
    let slot = take(&cell, &monitor, &sam, "sam").await;
    assert_eq!(
        remove_handle(&cell, &sam, "sam").await.status,
        StatusCode::NO_CONTENT
    );
    let acts = [Kind::Binding, Kind::Tombstone];
    let watch = (&sam, "sam", slot, from);
    let found = report(&cell, &mut monitor, &mut leaves, watch, &acts).await;
    assert_eq!(found, Report::default());
    assert_eq!(
        get(&cell, "/v1/handles/sam").await.status,
        StatusCode::NOT_FOUND
    );
    let (_, last_slot, last) = leaves.last().unwrap();
    let last = last.as_ref().unwrap();
    assert_eq!((last.kind, *last_slot), (Kind::Tombstone, slot));
    let own = leaf::tombstone_commitment(&opening_for(&sam, "sam"), &key(&sam));
    assert_eq!(last.commitment, own);
    // The server's own tombstone is told apart.
    let freed = append(&cell, server_tombstone(slot)).await;
    let found = report(&cell, &mut monitor, &mut leaves, watch, &acts).await;
    assert_eq!(
        (found.foreign, found.server_tombstones),
        (vec![], vec![freed])
    );
}

#[tokio::test]
async fn a_tombstone_with_the_owners_commitment_it_did_not_ask_for_is_the_server_freeing() {
    let cell = TestCell::start().await;
    let sam = TestClient::new_account(&cell).await;
    let (mut monitor, mut leaves) = watching(&cell).await;
    let from = monitor.size;
    let slot = take(&cell, &monitor, &sam, "sam").await;
    // The opening and the key are no secret: every lookup returns both.
    let forged = Leaf::tombstone(slot, opening_for(&sam, "sam"), key(&sam));
    let freed = append(&cell, forged).await;
    let watch = (&sam, "sam", slot, from);
    let found = report(&cell, &mut monitor, &mut leaves, watch, &[Kind::Binding]).await;
    assert_eq!(
        (found.foreign, found.server_tombstones),
        (vec![], vec![freed])
    );
}

#[tokio::test]
async fn a_binding_with_the_owners_commitment_after_it_freed_the_handle_is_foreign() {
    let cell = TestCell::start().await;
    let sam = TestClient::new_account(&cell).await;
    let (mut monitor, mut leaves) = watching(&cell).await;
    let from = monitor.size;
    let slot = take(&cell, &monitor, &sam, "sam").await;
    assert_eq!(
        remove_handle(&cell, &sam, "sam").await.status,
        StatusCode::NO_CONTENT
    );
    let forged = Leaf::binding(slot, opening_for(&sam, "sam"), key(&sam));
    let rogue = append(&cell, forged).await;
    let acts = [Kind::Binding, Kind::Tombstone];
    let watch = (&sam, "sam", slot, from);
    let found = report(&cell, &mut monitor, &mut leaves, watch, &acts).await;
    assert_eq!(found.foreign, vec![rogue]);
}

#[tokio::test]
async fn a_new_holder_of_a_freed_handle_raises_no_alarm() {
    let cell = TestCell::start().await;
    let (first, second) = (
        TestClient::new_account(&cell).await,
        TestClient::new_account(&cell).await,
    );
    assert_eq!(
        take_handle(&cell, &first, "sam").await.status,
        StatusCode::OK
    );
    assert_eq!(
        remove_handle(&cell, &first, "sam").await.status,
        StatusCode::NO_CONTENT
    );
    cell.advance(HOLD_SECS);
    let (mut monitor, mut leaves) = watching(&cell).await;
    let from = monitor.size;
    let slot = take(&cell, &monitor, &second, "sam").await;
    let watch = (&second, "sam", slot, from);
    let found = report(&cell, &mut monitor, &mut leaves, watch, &[Kind::Binding]).await;
    assert_eq!(found, Report::default());
    let opened = (opening_for(&second, "sam"), key(&second));
    let earlier = Monitor::report(&leaves, (slot, 0), opened, &[Kind::Binding]);
    assert_eq!(
        earlier.foreign.len(),
        2,
        "the first holder's two leaves, below from"
    );
    let rogue = append(&cell, Leaf::binding(slot, [0x66; 32], [0x77; 32])).await;
    let found = report(&cell, &mut monitor, &mut leaves, watch, &[Kind::Binding]).await;
    assert_eq!(found.foreign, vec![rogue]);
}

#[tokio::test]
async fn a_migrations_binding_raises_no_alarm_after_a_retake() {
    let mut cell = TestCell::start().await;
    let sam = TestClient::new_account(&cell).await;
    assert_eq!(take_handle(&cell, &sam, "sam").await.status, StatusCode::OK);
    reopen_cell(&mut cell, true);
    // No take of its own: the device keeps the head's size as `from`, finds
    // a binding it cannot open, and takes its handle again.
    let (mut monitor, mut leaves) = watching(&cell).await;
    let from = monitor.size;
    let record = get(&cell, "/v1/handles/sam").await.json();
    assert_ne!(
        bytes::<32>(&record["log_proof"]["opening"]),
        opening_for(&sam, "sam")
    );
    let slot = take(&cell, &monitor, &sam, "sam").await;
    let watch = (&sam, "sam", slot, from);
    let found = report(&cell, &mut monitor, &mut leaves, watch, &[Kind::Binding]).await;
    assert_eq!(found, Report::default());
    let rogue = append(&cell, Leaf::binding(slot, [0x66; 32], [0x77; 32])).await;
    let found = report(&cell, &mut monitor, &mut leaves, watch, &[Kind::Binding]).await;
    assert_eq!(found.foreign, vec![rogue]);
}
