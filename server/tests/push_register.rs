//! What a registration takes (docs/guidelines/push.md P3, P6;
//! ARCHITECTURE.md §6): a target no provider would take is refused, a
//! UnifiedPush target names port 443 or 1024 and up, a lookup waits for
//! none of the cell's 16 permits, and a device registers 10 at once and 10
//! an hour.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::sync::Arc;

use axum::http::{StatusCode, header};
use flare_server::push::Wake;
use flare_server::push::unifiedpush::LOOKUPS;
use flare_server::store::push::Provider;
use support::client::TestClient;
use support::push_stub::{self, PushStub, register, wake};
use support::{TestCell, refused};

fn invalid(answer: &support::TestResponse) {
    refused(
        answer,
        StatusCode::UNPROCESSABLE_ENTITY,
        "push_target_invalid",
    );
}

#[tokio::test]
async fn a_target_no_provider_takes_is_422() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, false).await;
    let client = TestClient::new_account(&cell).await;
    let apns = ["", "..", "abc", "a0g1", "ab/cd", &"a".repeat(202)];
    for target in apns {
        invalid(&register(&cell, &client, "apns", target).await);
    }
    let fcm = ["", "a b", "x/y", "x.y", &"a".repeat(4097)];
    for target in fcm {
        invalid(&register(&cell, &client, "fcm", target).await);
    }
    let up = format!("https://93.184.216.34/{}", "a".repeat(2048));
    invalid(&register(&cell, &client, "unifiedpush", &up).await);
    let taken = [
        ("apns", "a".repeat(200)),
        ("apns", "0A1b".to_owned()),
        ("fcm", "a".repeat(4096)),
        ("fcm", "dGhpcw:APA91b-_x".to_owned()),
    ];
    for (provider, target) in taken {
        let answer = register(&cell, &client, provider, &target).await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT, "{provider} {target}");
    }
}

#[tokio::test]
async fn a_unifiedpush_target_names_443_or_a_high_port() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    for port in [22, 25, 80, 1023] {
        let target = format!("https://93.184.216.34:{port}/up");
        invalid(&register(&cell, &client, "unifiedpush", &target).await);
    }
    for port in [443, 1024, 8443] {
        let target = format!("https://93.184.216.34:{port}/up");
        let answer = register(&cell, &client, "unifiedpush", &target).await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT, "{port}");
    }
}

#[tokio::test]
async fn no_lookup_permit_is_503_at_registration_and_no_wake_at_send() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, true).await;
    let client = TestClient::new_account(&cell).await;
    let named = format!("http://localhost:{}/up/named", stub.addr.port());
    let lookups = Arc::clone(cell.state.push.lookups());
    let held = lookups.try_acquire_many_owned(LOOKUPS as u32).unwrap();
    let answer = register(&cell, &client, "unifiedpush", &named).await;
    refused(
        &answer,
        StatusCode::SERVICE_UNAVAILABLE,
        "push_target_unavailable",
    );
    // An address needs no lookup.
    let answer = register(&cell, &client, "unifiedpush", &stub.up("literal")).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    let set = cell
        .state
        .store
        .push_set(client.id().to_owned(), Provider::UnifiedPush, named);
    set.await.unwrap();
    let mailbox_id = client.mailbox_id(&cell).await;
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Failed);
    assert!(stub.seen("/").is_empty());
    drop(held);
    let named = format!("http://localhost:{}/up/again", stub.addr.port());
    let answer = register(&cell, &client, "unifiedpush", &named).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn registrations_are_limited_per_device() {
    let stub = PushStub::start().await;
    let settings = stub.settings(false);
    let cell = TestCell::start_limited_with_settings("cell.test", &settings).await;
    let first = TestClient::new_account(&cell).await;
    for n in 0..10 {
        let answer = register(&cell, &first, "apns", &format!("{n:02x}")).await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT);
    }
    let over = register(&cell, &first, "apns", "ff").await;
    refused(&over, StatusCode::TOO_MANY_REQUESTS, "rate_limited");
    assert!(over.headers.contains_key(header::RETRY_AFTER));
    let second = first.add_device(&cell).await;
    let answer = register(&cell, &second, "apns", "ff").await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
}
