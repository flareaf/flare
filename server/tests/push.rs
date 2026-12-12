//! Wakes (docs/guidelines/push.md P1 to P4): an arrival wakes a registered
//! device once, with the same constant payload whatever the message; no
//! wake while a stream is open; a dead target is deleted; the APNs and FCM
//! credentials are made and kept as the providers ask. Every provider is
//! the loopback stub.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::time::Duration;

use axum::http::{Method, StatusCode};
use flare_server::api::delivery::mailbox::ItemKind;
use flare_server::push::{Wake, apns};
use flare_server::service;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde_json::{Value, json};
use support::TestCell;
use support::client::TestClient;
use support::push_stub::{self, PushStub, Seen, device, registered, wake};
use support::stream;

async fn arrive(cell: &TestCell, mailbox_id: i64, kind: ItemKind, bytes: &[u8]) {
    let queued = service::mailbox::enqueue(&cell.state, mailbox_id, kind, None, bytes.to_vec());
    queued.await.unwrap();
}

/// The JWT a request to APNs carried, its claims checked against the
/// stub's public key.
fn apns_claims(stub: &PushStub, seen: &Seen) -> (String, Value) {
    let bearer = seen.headers["authorization"].to_str().unwrap();
    let token = bearer
        .strip_prefix("bearer ")
        .or(bearer.strip_prefix("Bearer "));
    let token = token.unwrap();
    let key = DecodingKey::from_ec_pem(stub.apns_public.as_bytes()).unwrap();
    let mut validation = Validation::new(Algorithm::ES256);
    validation.required_spec_claims.clear();
    validation.validate_exp = false;
    let decoded = jsonwebtoken::decode::<Value>(token, &key, &validation).unwrap();
    (decoded.header.kid.unwrap(), decoded.claims)
}

#[tokio::test]
async fn an_arrival_wakes_a_registered_device_once() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, false).await;
    let (_, mailbox_id) = device(&cell, "apns", "a1b2c3").await;
    arrive(&cell, mailbox_id, ItemKind::Message, b"hello").await;
    assert_eq!(stub.wait_for("/3/device/a1b2c3", 1).await.len(), 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(stub.seen("/").len(), 1);
}

#[tokio::test]
async fn payload_is_identical_for_two_different_messages() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, true).await;
    let up = stub.up("same");
    let cases = [
        ("apns", "d00d", "/3/device/"),
        ("fcm", "fcm-token", "/v1/projects/"),
    ];
    let cases = cases
        .into_iter()
        .chain([("unifiedpush", up.as_str(), "/up/")]);
    for (provider, target, prefix) in cases {
        let (_, mailbox_id) = device(&cell, provider, target).await;
        arrive(&cell, mailbox_id, ItemKind::Message, b"short").await;
        stub.wait_for(prefix, 1).await;
        cell.advance(31);
        arrive(&cell, mailbox_id, ItemKind::Welcome, &[7; 4000]).await;
        let seen = stub.wait_for(prefix, 2).await;
        assert_eq!(seen.len(), 2, "{provider}");
        assert_eq!(seen[0].body, seen[1].body, "{provider}");
        // iOS would replace an unread notification the app drew (P1).
        assert!(
            seen.iter()
                .all(|seen| !seen.headers.contains_key("apns-collapse-id"))
        );
        match provider {
            "apns" => assert_eq!(&seen[0].body[..], apns::PAYLOAD.as_bytes()),
            "fcm" => {
                let body: Value = serde_json::from_slice(&seen[0].body).unwrap();
                assert_eq!(body["message"]["android"]["collapse_key"], "wake");
                assert_eq!(body["message"]["data"], json!({"wake": "1"}));
                assert_eq!(body["message"]["token"], "fcm-token");
            }
            _ => {
                assert_eq!(&seen[0].body[..], b"wake");
                assert_eq!(seen[0].headers["ttl"], "86400");
                assert_eq!(seen[0].headers["urgency"], "high");
            }
        }
    }
}

#[tokio::test]
async fn no_wake_while_a_stream_is_open() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, false).await;
    let (client, mailbox_id) = device(&cell, "apns", "beef").await;
    let _body = stream::stream(&cell, &client, "").await;
    assert!(stream::open_turns(&cell, mailbox_id, true).await);
    assert_eq!(wake(&cell, mailbox_id).await, Wake::StreamOpen);
    arrive(&cell, mailbox_id, ItemKind::Message, b"hello").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(stub.seen("/").is_empty());
}

#[tokio::test]
async fn a_drain_is_not_an_open_stream() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, false).await;
    let (client, mailbox_id) = device(&cell, "apns", "cafe").await;
    let drain = stream::open(&cell, &client, "?follow=false").await;
    assert_eq!(drain.status(), StatusCode::OK);
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Sent);
    drop(drain);
}

#[tokio::test]
async fn no_wake_without_a_target() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, false).await;
    let client = TestClient::new_account(&cell).await;
    let mailbox_id = client.mailbox_id(&cell).await;
    assert_eq!(wake(&cell, mailbox_id).await, Wake::NoTarget);
    assert!(stub.seen("/").is_empty());
}

#[tokio::test]
async fn dead_target_is_deleted() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, true).await;
    let up = stub.up("gone");
    let reason = |reason: &str| json!({ "reason": reason }).to_string();
    let fcm = |code: &str| {
        let detail = json!({"@type": "type.googleapis.com/google.firebase.fcm.v1.FcmError", "errorCode": code});
        json!({"error": {"code": 400, "details": [detail]}}).to_string()
    };
    let violation = json!({"error": {"code": 400, "status": "INVALID_ARGUMENT", "details": [
        {"@type": "type.googleapis.com/google.firebase.fcm.v1.FcmError", "errorCode": "INVALID_ARGUMENT"},
        {"@type": "type.googleapis.com/google.rpc.BadRequest",
         "fieldViolations": [{"field": "message.token", "description": "Invalid registration token"}]},
    ]}});
    let cases = [
        ("apns", "a0", "apns", 410, String::new()),
        ("apns", "a1", "apns", 400, reason("BadDeviceToken")),
        ("apns", "a2", "apns", 400, reason("DeviceTokenNotForTopic")),
        ("apns", "a3", "apns", 400, reason("MissingDeviceToken")),
        ("fcm", "f0", "fcm", 404, String::new()),
        ("fcm", "f1", "fcm", 400, violation.to_string()),
        ("fcm", "f2", "fcm", 403, fcm("SENDER_ID_MISMATCH")),
        ("unifiedpush", up.as_str(), "up", 400, String::new()),
        ("unifiedpush", up.as_str(), "up", 404, String::new()),
        ("unifiedpush", up.as_str(), "up", 410, String::new()),
    ];
    for (provider, target, kind, status, body) in cases {
        let (_, mailbox_id) = device(&cell, provider, target).await;
        stub.answer(kind, status, &body);
        assert_eq!(
            wake(&cell, mailbox_id).await,
            Wake::TargetGone,
            "{provider} {status} {body}"
        );
        assert_eq!(wake(&cell, mailbox_id).await, Wake::NoTarget);
        stub.heal(kind);
    }
}

#[tokio::test]
async fn provider_failure_keeps_the_target() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, false).await;
    let (_, mailbox_id) = device(&cell, "apns", "f00d").await;
    stub.answer("apns", 500, "");
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Failed);
    let kept = cell.state.store.push_target(mailbox_id).await.unwrap();
    assert!(kept.is_some());
}

#[tokio::test]
async fn apns_request_carries_topic_push_type_and_a_bearer_jwt() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, false).await;
    let (_, mailbox_id) = device(&cell, "apns", "0a0b").await;
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Sent);
    let seen = stub.seen("/3/device/0a0b");
    assert_eq!(seen.len(), 1);
    let headers = &seen[0].headers;
    assert_eq!(headers["apns-topic"], push_stub::TOPIC);
    assert_eq!(headers["apns-push-type"], "alert");
    assert_eq!(headers["apns-priority"], "10");
    assert!(!headers.contains_key("apns-collapse-id"));
    let expected = br#"{"aps":{"alert":{"loc-key":"WAKE"},"mutable-content":1}}"#;
    assert_eq!(&seen[0].body[..], expected);
    assert_eq!(apns::PAYLOAD.as_bytes(), expected);
    let (kid, claims) = apns_claims(&stub, &seen[0]);
    assert_eq!(kid, push_stub::KEY_ID);
    assert_eq!(claims["iss"], push_stub::TEAM_ID);
    assert_eq!(claims["iat"], cell.clock.unix());
}

#[tokio::test]
async fn fcm_fetches_one_access_token_for_two_wakes() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, false).await;
    let (_, first) = device(&cell, "fcm", "one").await;
    let (_, second) = device(&cell, "fcm", "two").await;
    assert_eq!(wake(&cell, first).await, Wake::Sent);
    assert_eq!(wake(&cell, second).await, Wake::Sent);
    let tokens = stub.seen("/token");
    assert_eq!(tokens.len(), 1);
    let grant = std::str::from_utf8(&tokens[0].body).unwrap();
    assert!(grant.starts_with(
        "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion="
    ));
    let sends = stub.seen(&format!(
        "/v1/projects/{}/messages:send",
        push_stub::PROJECT
    ));
    assert_eq!(sends.len(), 2);
    for send in &sends {
        assert_eq!(send.headers["authorization"], "Bearer access-1");
    }
}

#[tokio::test]
async fn an_apns_403_drops_the_cached_jwt() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, false).await;
    let (_, mailbox_id) = device(&cell, "apns", "abcd").await;
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Sent);
    stub.answer("apns", 403, r#"{"reason":"ExpiredProviderToken"}"#);
    cell.advance(31);
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Failed);
    stub.heal("apns");
    cell.advance(31);
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Sent);
    let seen = stub.seen("/3/device/");
    let iat = |seen: &Seen| apns_claims(&stub, seen).1["iat"].as_i64().unwrap();
    assert_eq!(iat(&seen[0]), iat(&seen[1]), "kept until the 403");
    assert!(iat(&seen[2]) > iat(&seen[1]), "made anew after it");
}

#[tokio::test]
async fn unregister_stops_wakes() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, false).await;
    let (client, mailbox_id) = device(&cell, "apns", "dead").await;
    let path = format!("/v1/devices/{}/push", client.id());
    let gone = client.signed(&cell, Method::DELETE, &path, None).await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT);
    assert_eq!(wake(&cell, mailbox_id).await, Wake::NoTarget);
    assert!(stub.seen("/").is_empty());
}

#[tokio::test]
async fn removed_device_has_no_target() {
    let stub = PushStub::start().await;
    let cell = push_stub::start_with_push(&stub, false).await;
    let first = TestClient::new_account(&cell).await;
    let second = first.add_device(&cell).await;
    registered(&cell, &second, "apns", "5ec0").await;
    let mailbox_id = second.mailbox_id(&cell).await;
    let path = format!("/v1/devices/{}", second.id());
    let removed = first.signed(&cell, Method::DELETE, &path, None).await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT);
    let kept = cell.state.store.push_target(mailbox_id).await.unwrap();
    assert!(kept.is_none());
    assert_eq!(wake(&cell, mailbox_id).await, Wake::NoTarget);
}
