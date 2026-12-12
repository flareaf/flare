//! A delivery group as a test drives it (docs/guidelines/delivery.md D15,
//! D16, D17): its token and epoch as a member holds them, a commit that is
//! not signed and carries the token, and a welcome built from key packages
//! that were claimed.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::client::{TestClient, b64url, post_json, random_bytes};
use super::stream::{next_line, stream};
use super::{TestCell, TestResponse, key_package_ref};

/// A group as one of its members knows it.
#[derive(Clone)]
pub struct TestGroup {
    pub group_id: String,
    /// The delivery token of the current epoch.
    pub token: [u8; 32],
    pub epoch: u64,
}

fn new_token() -> [u8; 32] {
    random_bytes(32).try_into().unwrap()
}

/// What the server is given of a token: its SHA-256.
pub fn token_hash(token: &[u8; 32]) -> String {
    b64url(&Sha256::digest(token))
}

impl TestGroup {
    /// A new group on `cell`, with `creator`'s device as its only member.
    pub async fn create(cell: &TestCell, creator: &TestClient) -> TestGroup {
        let token = new_token();
        let member_ref = key_package_ref(&random_bytes(64), &cell.host);
        let body = json!({"delivery_token_hash": token_hash(&token), "member_ref": member_ref});
        let response = creator
            .signed(cell, Method::POST, "/v1/groups", Some(body))
            .await;
        assert_eq!(response.status, StatusCode::CREATED);
        let group = response.json();
        assert_eq!(group["epoch"], 0);
        TestGroup {
            group_id: group["group_id"].as_str().unwrap().to_owned(),
            token,
            epoch: 0,
        }
    }

    pub fn bearer(&self) -> String {
        b64url(&self.token)
    }

    /// A commit as a member sends it: not signed, with the group's token
    /// and an `Idempotency-Key`.
    pub fn commit_request(&self, key: &str, body: &Value) -> Request<Body> {
        let path = format!("/v1/groups/{}/commits", self.group_id);
        let mut request = post_json(&path, body);
        let bearer = format!("Bearer {}", self.bearer());
        let headers = request.headers_mut();
        headers.insert(header::AUTHORIZATION, bearer.parse().unwrap());
        headers.insert("idempotency-key", key.parse().unwrap());
        request
    }

    /// The body of a commit that ends this group's epoch, with random
    /// commit bytes, and the token of the epoch it begins.
    pub fn commit_body(&self, welcomes: Vec<Value>, removed: &[String]) -> (Value, [u8; 32]) {
        let next = new_token();
        let body = json!({
            "epoch": self.epoch,
            "commit": b64url(&random_bytes(48)),
            "welcomes": welcomes,
            "removed": removed,
            "next_delivery_token_hash": token_hash(&next),
        });
        (body, next)
    }

    /// Sends a commit under a fresh key. A 200 moves this group on to the
    /// next token and epoch.
    pub async fn commit(
        &mut self,
        cell: &TestCell,
        welcomes: Vec<Value>,
        removed: &[String],
    ) -> TestResponse {
        let (body, next) = self.commit_body(welcomes, removed);
        let key = b64url(&random_bytes(16));
        let response = cell.send(self.commit_request(&key, &body)).await;
        if response.status == StatusCode::OK {
            self.token = next;
            self.epoch += 1;
        }
        response
    }

    /// Commits every device of `members` in, with one welcome for all.
    pub async fn add(&mut self, cell: &TestCell, members: &[&TestClient]) -> TestResponse {
        let mut refs = Vec::new();
        for member in members {
            refs.extend(claimed_refs(cell, member).await);
        }
        let welcomes = vec![welcome(&refs, &random_bytes(64))];
        self.commit(cell, welcomes, &[]).await
    }

    pub async fn remove(&mut self, cell: &TestCell, member_refs: &[String]) -> TestResponse {
        self.commit(cell, Vec::new(), member_refs).await
    }
}

/// References a welcome may name for `member`'s account: `member` publishes
/// one more key package, and a claim then hands out one per device of the
/// account that has one waiting.
pub async fn claimed_refs(cell: &TestCell, member: &TestClient) -> Vec<String> {
    member.publish_key_packages(cell, 1).await;
    let token = member.invite(cell).await;
    let packages = cell.claim(&token).await.key_packages().unwrap();
    let reference = |bytes: &Vec<u8>| key_package_ref(bytes, &cell.host);
    packages.iter().map(reference).collect()
}

/// One welcome of a commit's body.
pub fn welcome(refs: &[String], bytes: &[u8]) -> Value {
    json!({"key_package_refs": refs, "welcome": b64url(bytes)})
}

/// What `client`'s mailbox holds: the lines of a drain, without its `end`.
pub async fn mailbox(cell: &TestCell, client: &TestClient) -> Vec<Value> {
    let mut body = stream(cell, client, "?follow=false").await;
    let mut lines = Vec::new();
    loop {
        let line = next_line(&mut body).await;
        if line["type"] == "end" {
            return lines;
        }
        lines.push(line);
    }
}

/// The kind of each item in `lines`.
pub fn kinds(lines: &[Value]) -> Vec<&str> {
    let kinds = lines.iter().map(|line| line["kind"].as_str());
    kinds.map(Option::unwrap).collect()
}
