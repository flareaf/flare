//! What a provider's answer does (docs/guidelines/push.md P3, P5;
//! docs/guidelines/observability.md O5): an answer about the target is not
//! the cell's fault, each of APNs and FCM is failing on its own, a dead
//! answer deletes only the target the wake used, the FCM access token is
//! fetched once at a time and again after a 401, and a distributor's
//! redirect is not followed. Every provider is the loopback stub.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::time::Duration;

use flare_server::push::Wake;
use serde_json::{Value, json};
use support::degraded;
use support::push_stub::{self, PushStub, device, registered, wake};

#[tokio::test]
async fn a_failing_apns_is_not_hidden_by_a_working_fcm() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, false).await;
    let (_, apns) = device(&cell, "apns", "feed").await;
    let (_, fcm) = device(&cell, "fcm", "fcm-ok").await;
    stub.answer("apns", 403, r#"{"reason":"InvalidProviderToken"}"#);
    assert_eq!(wake(&cell, apns).await, Wake::Failed);
    assert_eq!(wake(&cell, fcm).await, Wake::Sent);
    assert_eq!(degraded(&cell).await, json!(["push"]));
    stub.heal("apns");
    cell.advance(31);
    assert_eq!(wake(&cell, apns).await, Wake::Sent);
    assert_eq!(degraded(&cell).await, Value::Null);
}

#[tokio::test]
async fn an_answer_about_the_target_is_not_the_cells_fault() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, false).await;
    let token = json!({"error": {"code": 400, "status": "INVALID_ARGUMENT", "details": [
        {"@type": "type.googleapis.com/google.rpc.BadRequest",
         "fieldViolations": [{"field": "message.token"}]},
    ]}});
    let (_, dead) = device(&cell, "fcm", "x").await;
    stub.answer("fcm", 400, &token.to_string());
    assert_eq!(wake(&cell, dead).await, Wake::TargetGone);
    assert_eq!(degraded(&cell).await, Value::Null);
    // Neither dead nor the cell's: the wake fails, the target stays.
    let cases = [
        ("fcm", "kept", 400, "{}"),
        ("apns", "ab", 404, ""),
        ("apns", "cd", 400, ""),
    ];
    for (provider, target, status, body) in cases {
        let (_, mailbox_id) = device(&cell, provider, target).await;
        stub.answer(provider, status, body);
        assert_eq!(
            wake(&cell, mailbox_id).await,
            Wake::Failed,
            "{provider} {status}"
        );
        let kept = cell.state.store.push_target(mailbox_id).await.unwrap();
        assert!(kept.is_some());
        assert_eq!(degraded(&cell).await, Value::Null, "{provider} {status}");
    }
    // The cell's own: too many requests.
    let (_, busy) = device(&cell, "fcm", "busy").await;
    stub.answer("fcm", 429, "");
    assert_eq!(wake(&cell, busy).await, Wake::Failed);
    assert_eq!(degraded(&cell).await, json!(["push"]));
}

#[tokio::test]
async fn an_fcm_401_fetches_a_new_access_token() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, false).await;
    let (_, mailbox_id) = device(&cell, "fcm", "renewed").await;
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Sent);
    stub.answer("fcm", 401, "");
    cell.advance(31);
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Failed);
    assert_eq!(degraded(&cell).await, json!(["push"]));
    stub.heal("fcm");
    cell.advance(31);
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Sent);
    let bearers: Vec<_> = stub
        .seen("/v1/projects/")
        .iter()
        .map(|seen| seen.headers["authorization"].clone())
        .collect();
    assert_eq!(bearers[0], "Bearer access-1");
    assert_eq!(bearers[1], "Bearer access-1");
    assert_eq!(bearers[2], "Bearer access-2");
}

#[tokio::test]
async fn wakes_on_a_cold_token_fetch_it_once() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, false).await;
    let mut mailboxes = Vec::new();
    for n in 0..8 {
        mailboxes.push(device(&cell, "fcm", &format!("cold-{n}")).await.1);
    }
    stub.delay("token", Duration::from_millis(200));
    let mut wakes = tokio::task::JoinSet::new();
    for mailbox_id in mailboxes {
        let state = cell.state.clone();
        wakes.spawn(async move { state.push.wake(&state, mailbox_id).await });
    }
    let woken = wakes.join_all().await;
    assert!(woken.iter().all(|woken| *woken == Wake::Sent), "{woken:?}");
    assert_eq!(stub.seen("/token").len(), 1);
}

#[tokio::test]
async fn a_refused_grant_is_kept_30_seconds() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, false).await;
    let (_, first) = device(&cell, "fcm", "first").await;
    let (_, second) = device(&cell, "fcm", "second").await;
    stub.answer("token", 500, "");
    assert_eq!(wake(&cell, first).await, Wake::Failed);
    stub.heal("token");
    assert_eq!(wake(&cell, second).await, Wake::Failed);
    assert_eq!(stub.seen("/token").len(), 1);
    assert!(stub.seen("/v1/projects/").is_empty());
    cell.advance(31);
    assert_eq!(wake(&cell, second).await, Wake::Sent);
    assert_eq!(stub.seen("/token").len(), 2);
}

#[tokio::test]
async fn a_dead_answer_for_an_old_target_keeps_the_new_one() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, true).await;
    let (client, mailbox_id) = device(&cell, "unifiedpush", &stub.up("old")).await;
    stub.answer("up", 410, "");
    stub.delay("up", Duration::from_millis(300));
    let state = cell.state.clone();
    let woken = tokio::spawn(async move { state.push.wake(&state, mailbox_id).await });
    assert_eq!(stub.wait_for("/up/old", 1).await.len(), 1);
    registered(&cell, &client, "unifiedpush", &stub.up("new")).await;
    assert_eq!(woken.await.unwrap(), Wake::TargetGone);
    let kept = cell.state.store.push_target(mailbox_id).await.unwrap();
    assert!(kept.is_some(), "the target registered since was deleted");
}

#[tokio::test]
async fn a_redirect_from_a_distributor_is_not_followed() {
    let stub = PushStub::start().await;
    let elsewhere = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, true).await;
    let (_, mailbox_id) = device(&cell, "unifiedpush", &stub.up("moved")).await;
    stub.answer("up", 302, &elsewhere.up("inside"));
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Failed);
    assert_eq!(stub.seen("/up/moved").len(), 1);
    assert!(elsewhere.seen("/").is_empty());
}
