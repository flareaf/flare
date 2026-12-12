//! Engagement invites as a test drives them (docs/guidelines/keys.md K13;
//! docs/guidelines/envelopes.md E7, E9): a seat a member opens, its bundle,
//! and the link's bearer.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::agent::rfc3339;
use super::client::{TestClient, b64url, random_bytes};
use super::group::TestGroup;
use super::{TestCell, TestResponse};

/// An open seat as the link carries it.
pub struct Seat {
    pub selector: String,
    /// The cell that holds the invite.
    pub host: String,
    pub secret: String,
}

impl Seat {
    pub fn bearer(&self) -> String {
        format!("Bearer {}@{}/{}", self.selector, self.host, self.secret)
    }
}

pub fn new_engagement(group: &TestGroup, secret: &str, ends: i64) -> Value {
    json!({
        "group_id": group.group_id,
        "secret_hash": b64url(&Sha256::digest(secret.as_bytes())),
        "expires_at": rfc3339(ends),
    })
}

pub async fn open_seat(cell: &TestCell, member: &TestClient, group: &TestGroup, ends: i64) -> Seat {
    let secret = b64url(&random_bytes(32));
    let body = new_engagement(group, &secret, ends);
    let opened = member.signed(cell, Method::POST, "/v1/engagements", Some(body));
    let opened = opened.await;
    assert_eq!(opened.status, StatusCode::CREATED, "{:?}", opened.body);
    let selector = opened.json()["selector"].as_str().unwrap().to_owned();
    Seat {
        selector,
        host: cell.host.clone(),
        secret,
    }
}

pub async fn put_bundle(
    cell: &TestCell,
    member: &TestClient,
    seat: &Seat,
    epoch: u64,
    bundle: &[u8],
) -> TestResponse {
    let path = format!("/v1/engagements/{}/bundle", seat.selector);
    let body = json!({"epoch": epoch, "bundle": b64url(bundle)});
    member.signed(cell, Method::PUT, &path, Some(body)).await
}

pub fn by_bearer(cell: &TestCell, method: Method, path: &str, bearer: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, &cell.host)
        .header(header::AUTHORIZATION, bearer)
        .body(Body::empty())
        .unwrap()
}

pub async fn fetch(cell: &TestCell, seat: &Seat) -> TestResponse {
    let path = format!("/v1/engagements/{}", seat.selector);
    cell.send(by_bearer(cell, Method::GET, &path, &seat.bearer()))
        .await
}

pub async fn decline(cell: &TestCell, seat: &Seat) -> TestResponse {
    let path = format!("/v1/engagements/{}/decline", seat.selector);
    cell.send(by_bearer(cell, Method::POST, &path, &seat.bearer()))
        .await
}

/// The body of a join at `epoch` for a device of `cell_host`, and the
/// delivery token of the epoch it begins.
pub fn join_body(epoch: u64, cell_host: &str) -> (Value, [u8; 32]) {
    let token: [u8; 32] = random_bytes(32).try_into().unwrap();
    let member_ref = super::key_package_ref(&random_bytes(64), cell_host);
    let body = json!({
        "epoch": epoch,
        "commit": b64url(&random_bytes(120)),
        "member_ref": member_ref,
        "delivery_token_hash": super::group::token_hash(&token),
    });
    (body, token)
}

/// A join signed by `joiner`'s device for its own `cell`, sent there with
/// the link's token.
pub async fn join(cell: &TestCell, joiner: &TestClient, seat: &Seat, body: &Value) -> TestResponse {
    let nonce = joiner.nonce(cell).await;
    let with = super::client::Signing {
        keyid: joiner.id(),
        nonce: &nonce,
        created: cell.clock.unix(),
    };
    let path = format!("/v1/engagements/{}/join", seat.selector);
    let bytes = serde_json::to_vec(body).unwrap();
    let mut request = joiner.request(cell, Method::POST, &path, Some(&bytes), &with);
    let bearer = seat.bearer().parse().unwrap();
    request.headers_mut().insert(header::AUTHORIZATION, bearer);
    cell.send(request).await
}
