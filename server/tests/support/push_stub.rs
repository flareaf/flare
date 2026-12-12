//! A stand-in for every provider a cell calls (docs/guidelines/push.md P1
//! to P6; docs/guidelines/delivery.md D14): one loopback server that plays
//! APNs, Google's token endpoint, FCM, the relay provider (any path under
//! `/v1/turn/`) and a UnifiedPush endpoint (any path under `/up/`), records
//! every request and answers each kind with the status a test sets, after
//! the delay it sets. Its APNs key and FCM service account are made at run
//! time, mode 0600, in a directory that goes away with it: no key file is
//! ever in the repository. The RSA key is made once per test binary.
//! Beside it, the requests a test of wakes makes.

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use flare_server::push::Wake;
use http_body_util::BodyExt;
use p256::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};
use rand::rngs::OsRng;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::client::TestClient;
use super::{TestCell, TestResponse};

pub const KEY_ID: &str = "KEY0000001";
pub const TEAM_ID: &str = "TEAM000001";
pub const TOPIC: &str = "app.flare.test";
pub const PROJECT: &str = "flare-test";
pub const TURN_KEY_ID: &str = "relaykey";
pub const TURN_TOKEN: &str = "sesame";

/// One request the stub received.
#[derive(Clone, Debug)]
pub struct Seen {
    pub path: String,
    pub headers: HeaderMap,
    pub body: Bytes,
}

#[derive(Default)]
struct Shared {
    seen: Vec<Seen>,
    /// By kind (`apns`, `fcm`, `up`, `token`, `turn`): the status and body
    /// to answer.
    answers: HashMap<&'static str, (u16, String)>,
    /// By kind: how long to wait before answering.
    delays: HashMap<&'static str, Duration>,
    tokens: u32,
}

pub struct PushStub {
    pub addr: SocketAddr,
    /// The APNs key's public half, PEM.
    pub apns_public: String,
    shared: Arc<Mutex<Shared>>,
    dir: TempDir,
}

/// The relay provider's answer to a mint: Cloudflare's, a STUN entry and
/// a TURN entry.
pub fn ice_servers() -> Value {
    json!({"iceServers": [
        {"urls": ["stun:stun.cloudflare.com:3478"]},
        {
            "urls": ["turn:turn.cloudflare.com:3478?transport=udp", "turns:turn.cloudflare.com:443?transport=tcp"],
            "username": "user-1",
            "credential": "pass-1",
        },
    ]})
}

fn kind(path: &str) -> &'static str {
    if path.starts_with("/3/device/") {
        "apns"
    } else if path == "/token" {
        "token"
    } else if path.starts_with("/v1/projects/") {
        "fcm"
    } else if path.starts_with("/v1/turn/") {
        "turn"
    } else {
        "up"
    }
}

async fn answer(State(shared): State<Arc<Mutex<Shared>>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = body.collect().await.unwrap().to_bytes();
    let path = parts.uri.path().to_owned();
    let kind = kind(&path);
    let delay = {
        let mut shared = shared.lock().unwrap();
        shared.seen.push(Seen {
            path,
            headers: parts.headers,
            body,
        });
        shared.delays.get(kind).copied()
    };
    if let Some(delay) = delay {
        tokio::time::sleep(delay).await;
    }
    let mut shared = shared.lock().unwrap();
    if let Some((status, body)) = shared.answers.get(kind).cloned() {
        let status = StatusCode::from_u16(status).unwrap();
        if status.is_redirection() {
            return (status, [(header::LOCATION, body)]).into_response();
        }
        return (status, body).into_response();
    }
    match kind {
        "token" => {
            shared.tokens += 1;
            let token = format!("access-{}", shared.tokens);
            let granted =
                json!({"access_token": token, "expires_in": 3600, "token_type": "Bearer"});
            axum::Json(granted).into_response()
        }
        "turn" => (StatusCode::CREATED, axum::Json(ice_servers())).into_response(),
        _ => StatusCode::OK.into_response(),
    }
}

fn private(path: &PathBuf, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

/// The service account's RSA key, PEM: one for every stub of a binary.
static RSA_PEM: LazyLock<String> = LazyLock::new(|| {
    let rsa = rsa::RsaPrivateKey::new(&mut OsRng, 2048).unwrap();
    let pem = rsa::pkcs8::EncodePrivateKey::to_pkcs8_pem(&rsa, LineEnding::LF).unwrap();
    pem.as_str().to_owned()
});

impl PushStub {
    pub async fn start() -> PushStub {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let router = Router::new()
            .fallback(answer)
            .with_state(Arc::clone(&shared));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let dir = tempfile::tempdir().unwrap();
        let apns = p256::SecretKey::random(&mut OsRng);
        let pem = apns.to_pkcs8_pem(LineEnding::LF).unwrap();
        private(&dir.path().join("apns.p8"), pem.as_bytes());
        let apns_public = apns.public_key().to_public_key_pem(LineEnding::LF).unwrap();
        let stub = PushStub {
            addr,
            apns_public,
            shared,
            dir,
        };
        stub.write_account(&format!("http://{addr}/token"));
        stub
    }

    /// Writes the FCM service account, its grants asked of `token_uri`.
    pub fn write_account(&self, token_uri: &str) {
        let account = json!({
            "type": "service_account",
            "project_id": PROJECT,
            "client_email": "wakes@flare-test.iam.gserviceaccount.com",
            "private_key": RSA_PEM.as_str(),
            "token_uri": token_uri,
        });
        private(&self.fcm_account(), account.to_string().as_bytes());
    }

    /// The APNs key file: a test may change its mode.
    pub fn apns_key(&self) -> PathBuf {
        self.dir.path().join("apns.p8")
    }

    /// The FCM service account file: a test may change its mode.
    pub fn fcm_account(&self) -> PathBuf {
        self.dir.path().join("fcm.json")
    }

    /// The settings that point a cell's push providers at the stub.
    pub fn settings(&self, insecure_targets: bool) -> Vec<(&'static str, String)> {
        let at = |name: &str| self.dir.path().join(name).display().to_string();
        let url = format!("http://{}", self.addr);
        let mut settings = vec![
            ("FLARE_APNS_KEY", at("apns.p8")),
            ("FLARE_APNS_KEY_ID", KEY_ID.to_owned()),
            ("FLARE_APNS_TEAM_ID", TEAM_ID.to_owned()),
            ("FLARE_APNS_TOPIC", TOPIC.to_owned()),
            ("FLARE_FCM_SERVICE_ACCOUNT", at("fcm.json")),
            ("FLARE_APNS_URL", url.clone()),
            ("FLARE_FCM_URL", url),
        ];
        if insecure_targets {
            settings.push(("FLARE_PUSH_INSECURE_TARGETS", "1".to_owned()));
        }
        settings
    }

    /// A UnifiedPush endpoint on the stub.
    pub fn up(&self, name: &str) -> String {
        format!("http://{}/up/{name}", self.addr)
    }

    /// Answers every request of `kind` (`apns`, `fcm`, `up`, `token`,
    /// `turn`) with `status` and `body` from now on; a redirect carries
    /// `body` as its `Location`.
    pub fn answer(&self, kind: &'static str, status: u16, body: &str) {
        let mut shared = self.shared.lock().unwrap();
        shared.answers.insert(kind, (status, body.to_owned()));
    }

    /// Answers `kind` `delay` after it is asked, from now on.
    pub fn delay(&self, kind: &'static str, delay: Duration) {
        self.shared.lock().unwrap().delays.insert(kind, delay);
    }

    /// Answers `kind` as a provider that works.
    pub fn heal(&self, kind: &'static str) {
        self.shared.lock().unwrap().answers.remove(kind);
    }

    /// The requests whose path starts with `prefix`, oldest first.
    pub fn seen(&self, prefix: &str) -> Vec<Seen> {
        let shared = self.shared.lock().unwrap();
        let found = shared
            .seen
            .iter()
            .filter(|seen| seen.path.starts_with(prefix));
        found.cloned().collect()
    }

    /// Waits up to five seconds for `n` requests under `prefix`, and
    /// returns them all.
    pub async fn wait_for(&self, prefix: &str, n: usize) -> Vec<Seen> {
        for _ in 0..500 {
            if self.seen(prefix).len() >= n {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.seen(prefix)
    }
}

/// A cell whose push providers are the stub.
pub async fn start_with_push(stub: &PushStub, insecure_targets: bool) -> TestCell {
    TestCell::start_with_settings("cell.test", &stub.settings(insecure_targets)).await
}

/// `client` registers `device_id` for wakes through `provider`.
pub async fn register_for(
    cell: &TestCell,
    client: &TestClient,
    device_id: &str,
    provider: &str,
    target: &str,
) -> TestResponse {
    let path = format!("/v1/devices/{device_id}/push");
    let body = json!({"provider": provider, "target": target});
    client.signed(cell, Method::PUT, &path, Some(body)).await
}

/// `client` registers itself for wakes through `provider`.
pub async fn register(
    cell: &TestCell,
    client: &TestClient,
    provider: &str,
    target: &str,
) -> TestResponse {
    register_for(cell, client, client.id(), provider, target).await
}

/// `client` registers itself, and the cell takes it.
pub async fn registered(cell: &TestCell, client: &TestClient, provider: &str, target: &str) {
    let answer = register(cell, client, provider, target).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT, "{:?}", answer.body);
}

/// A new account's device registered with `provider`, and its mailbox.
pub async fn device(cell: &TestCell, provider: &str, target: &str) -> (TestClient, i64) {
    let client = TestClient::new_account(cell).await;
    registered(cell, &client, provider, target).await;
    let mailbox_id = client.mailbox_id(cell).await;
    (client, mailbox_id)
}

/// Wakes the device of `mailbox_id` now.
pub async fn wake(cell: &TestCell, mailbox_id: i64) -> Wake {
    cell.state.push.wake(&cell.state, mailbox_id).await
}

/// The settings that point a cell's relay provider at `addr`.
pub fn turn_settings(addr: SocketAddr) -> Vec<(&'static str, String)> {
    vec![
        ("FLARE_TURN_KEY_ID", TURN_KEY_ID.to_owned()),
        ("FLARE_TURN_API_TOKEN", TURN_TOKEN.to_owned()),
        ("FLARE_TURN_URL", format!("http://{addr}/")),
    ]
}
