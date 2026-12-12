//! What a test of the delivery API starts from (docs/guidelines/keys.md K1):
//! a cell in a temp directory with a clock the test moves, and a response
//! with its body read. Each file in `server/tests/` is its own crate and
//! uses part of this, so the rest would warn as dead code there.

#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

pub mod agent;
pub mod cells;
pub mod client;
pub mod engagement;
pub mod group;
pub mod keylog;
pub mod logs;
pub mod monitor;
pub mod peer;
pub mod port;
pub mod push_stub;
pub mod server;
pub mod stream;

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, Response, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use flare_server::config::Config;
use flare_server::ratelimit::{Class, Limiter};
use flare_server::state::{AppState, Clock, Closing};
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use time::OffsetDateTime;
use tower::ServiceExt;

/// Where a test cell's clock starts: 2026-01-01T00:00:00Z, in unix seconds.
pub const START: i64 = 1_767_225_600;

/// The limiter's table with every burst out of a test's reach: what a
/// test loops over is not what it tests, unless it asks for
/// `TestCell::start_limited`.
const RELAXED: &[(Class, u32, u32)] = &[
    (Class::AccountCreate, 100_000, 60),
    (Class::ChallengeCreate, 100_000, 36_000),
    (Class::DeviceAdd, 100_000, 6),
    (Class::DeviceRequests, 100_000, 7200),
    (Class::ContactToken, 100_000, 1800),
    (Class::ConnectRequest, 100_000, 20),
    (Class::LinkWindowOpen, 100_000, 60),
    (Class::PairingOpen, 100_000, 60),
    (Class::GroupSend, 100_000, 7200),
    (Class::GroupCommit, 100_000, 120),
    (Class::DeviceAddNetwork, 100_000, 60),
    (Class::GroupCreate, 100_000, 60),
    (Class::GroupBytes, 100_000_000, 32_768),
    (Class::HandleChange, 100_000, 1),
    (Class::ConnectRequestNetwork, 100_000, 120),
    (Class::PublicRead, 100_000, 36_000),
    (Class::PairingFind, 100_000, 60),
    (Class::BlobBytes, 100_000_000, 1024),
    (Class::UploadPiece, 100_000, 7200),
    (Class::BlobReadBytes, 100_000_000, 10 << 20),
    (Class::BlobBytesNetwork, 100_000_000, 2048),
    (Class::PeerNonces, 100_000, 3600),
    (Class::Forward, 100_000, 36_000),
    (Class::CellPairingFind, 100_000, 300),
    (Class::CellConnectRequest, 100_000, 6000),
    (Class::PeerHandoff, 100_000, 3_600_000),
    (Class::KeyLogLeaves, 100_000, 36_000),
    (Class::TurnMint, 100_000, 60),
    (Class::PushRegister, 100_000, 10),
    (Class::EngagementCreate, 100_000, 4),
    (Class::EngagementBearer, 100_000, 1800),
];

/// One cell, served in the test's own process. Its database, key and blobs
/// are in a directory that goes away with it.
pub struct TestCell {
    pub state: AppState,
    pub clock: Clock,
    pub host: String,
    router: Router,
    _dir: TempDir,
}

impl TestCell {
    pub async fn start() -> TestCell {
        TestCell::start_as("cell.test").await
    }

    pub async fn start_as(host: &str) -> TestCell {
        TestCell::start_with_settings(host, &[]).await
    }

    /// A cell with `extra` settings beside its own. A name set in both
    /// takes the value in `extra`.
    pub async fn start_with_settings(host: &str, extra: &[(&str, String)]) -> TestCell {
        TestCell::open(host, extra, true)
    }

    /// A cell with the rate limits a cell serves with.
    pub async fn start_limited() -> TestCell {
        TestCell::open("cell.test", &[], false)
    }

    /// A cell with `extra` settings beside its own, and the rate limits a
    /// cell serves with.
    pub async fn start_limited_with_settings(host: &str, extra: &[(&str, String)]) -> TestCell {
        TestCell::open(host, extra, false)
    }

    fn open(host: &str, extra: &[(&str, String)], relaxed: bool) -> TestCell {
        let dir = tempfile::tempdir().unwrap();
        let config = settings(host, &dir, extra);
        let clock = Clock::fixed(OffsetDateTime::from_unix_timestamp(START).unwrap());
        let mut state = AppState::open(config, clock.clone()).unwrap();
        if relaxed {
            // Before the router is made, so it and `state` share the one.
            state.limiter = Arc::new(Limiter::with_table(RELAXED));
        }
        let router = flare_server::app(state.clone());
        TestCell {
            state,
            clock,
            host: host.to_owned(),
            router,
            _dir: dir,
        }
    }

    /// The response with its body unread: use it for a stream.
    pub async fn call(&self, request: Request<Body>) -> Response<Body> {
        self.router.clone().oneshot(request).await.unwrap()
    }

    /// The response with its body read to the end.
    pub async fn send(&self, request: Request<Body>) -> TestResponse {
        let (parts, body) = self.call(request).await.into_parts();
        TestResponse {
            status: parts.status,
            headers: parts.headers,
            body: body.collect().await.unwrap().to_bytes(),
        }
    }

    /// A claim of key packages with a contact token, `selector@host/secret`.
    pub async fn claim(&self, token: &str) -> TestResponse {
        let request = Request::post("/v1/key-packages/claim")
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        self.send(request.body(Body::empty()).unwrap()).await
    }

    /// The cell as a start after a stop serves it: what it holds is kept,
    /// and its `closing` is a new one, not begun.
    pub fn reopen(&mut self) {
        self.state.closing = Closing::new();
        self.router = flare_server::app(self.state.clone());
    }

    /// The cell as an operator restarts it with `extra` beside its own
    /// settings: what it holds is kept, the settings are new.
    pub fn reconfigure(&mut self, extra: &[(&str, String)]) {
        self.state.config = Arc::new(settings(&self.host, &self._dir, extra));
        self.reopen();
    }

    /// The cell with `class` allowing `burst` and `per_hour`, every other
    /// class out of the test's reach.
    pub fn limit(&mut self, class: Class, burst: u32, per_hour: u32) {
        let mut table = RELAXED.to_vec();
        table.retain(|(listed, _, _)| *listed != class);
        table.push((class, burst, per_hour));
        self.state.limiter = Arc::new(Limiter::with_table(&table));
        self.router = flare_server::app(self.state.clone());
    }

    /// Moves the cell's clock forward.
    pub fn advance(&self, secs: i64) {
        self.clock.advance(time::Duration::seconds(secs));
    }
}

/// How a cell names a key package: `base64url(SHA-256(bytes))@host`.
pub fn key_package_ref(bytes: &[u8], host: &str) -> String {
    format!("{}@{host}", URL_SAFE_NO_PAD.encode(Sha256::digest(bytes)))
}

pub struct TestResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl TestResponse {
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap()
    }

    /// The key packages a claim was answered with, or the status that
    /// refused it.
    pub fn key_packages(&self) -> Result<Vec<Vec<u8>>, StatusCode> {
        if self.status != StatusCode::OK {
            return Err(self.status);
        }
        let keys = self.json();
        let packages = keys["key_packages"].as_array().unwrap().iter();
        let bytes = |text: &serde_json::Value| URL_SAFE_NO_PAD.decode(text.as_str().unwrap());
        Ok(packages.map(|text| bytes(text).unwrap()).collect())
    }
}

/// A refusal of `status` with `code` as its code.
pub fn refused(answer: &TestResponse, status: StatusCode, code: &str) {
    assert_eq!(answer.status, status, "{:?}", answer.body);
    assert_eq!(answer.json()["code"], code);
}

/// The monitor's `degraded`: `Null` when it is left out.
pub async fn degraded(cell: &TestCell) -> serde_json::Value {
    let request = Request::get("/v1/monitor").body(Body::empty()).unwrap();
    let answer = cell.send(request).await;
    assert_eq!(answer.status, StatusCode::OK);
    answer.json()["degraded"].clone()
}

/// The settings of a cell `host` whose files are in `dir`, with `extra`
/// beside them. A name set in both takes the value in `extra`.
fn settings(host: &str, dir: &TempDir, extra: &[(&str, String)]) -> Config {
    let at = |name: &str| dir.path().join(name).display().to_string();
    let own = [
        ("FLARE_CELL_HOST", host.to_owned()),
        ("FLARE_DB", at("flare.db")),
        ("FLARE_CELL_KEY", at("cell.key")),
        ("FLARE_UPLOAD_DIR", at("uploads")),
        ("FLARE_BLOBS", format!("file://{}", at("blobs"))),
        // A test about blobs must not depend on the free space of the
        // machine it runs on (one byte: the setting takes no zero); the
        // floor's own tests set one.
        ("FLARE_BLOB_MIN_FREE_BYTES", "1".to_owned()),
        // Agents are off unless the operator turns them on; most tests
        // pair one. A test of the switch sets it `off`.
        ("FLARE_AGENTS", "on".to_owned()),
    ];
    let config = Config::from_lookup(|name| {
        let found = extra.iter().chain(&own).find(|(key, _)| *key == name);
        found.map(|(_, value)| value.clone())
    });
    config.unwrap()
}
