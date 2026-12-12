//! Cells of one server in tests: peers files, cell keys and a peer the test serves (docs/guidelines/cells.md C5, C6).

use std::collections::HashMap;
use std::future::IntoFuture;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use ed25519_dalek::SigningKey;
use flare_server::config::Config;
use flare_server::refusal::Refusal;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::task::JoinHandle;

use super::TestCell;
use super::client::{b64url, random_bytes};

/// The host every single test cell answers to.
const OWN: &str = "cell.test";

/// A peers file in a directory of its own, as `FLARE_PEERS` names it.
pub struct PeerFile {
    pub path: PathBuf,
    _dir: TempDir,
}

impl PeerFile {
    /// Writes `entries`, each `(host, public_key, number, url)`, the one
    /// whose host is `directory` marked as the directory; a `url` of `None`
    /// is left out of the entry.
    pub fn write(entries: &[(&str, [u8; 32], u8, Option<&str>)], directory: &str) -> PeerFile {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("peers.json");
        let cells: Vec<Value> = entries
            .iter()
            .map(|(host, key, number, url)| {
                let mut entry = json!({"host": host, "public_key": b64url(key), "number": number});
                if let Some(url) = url {
                    entry["url"] = json!(url);
                }
                if *host == directory {
                    entry["directory"] = json!(true);
                }
                entry
            })
            .collect();
        std::fs::write(&path, serde_json::to_vec(&cells).unwrap()).unwrap();
        PeerFile { path, _dir: dir }
    }

    /// The path as a setting's value.
    pub fn setting(&self) -> String {
        self.path.display().to_string()
    }
}

/// A new cell key file in `dir`, its owner's alone (mode 0600: a key file
/// anyone else can read is refused), and its public key.
pub fn write_cell_key(dir: &Path) -> (PathBuf, [u8; 32]) {
    let seed: [u8; 32] = random_bytes(32).try_into().unwrap();
    let path = dir.join(format!("cell-{}.seed", b64url(&random_bytes(6))));
    std::fs::write(&path, seed).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let public = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
    (path, public)
}

/// The public key of the cell key at `path`, made there first when there
/// is none, as a cell makes it on its first start.
pub fn own_key(path: &Path) -> [u8; 32] {
    if !path.exists() {
        let seed = random_bytes(32);
        std::fs::write(path, &seed).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let seed: [u8; 32] = std::fs::read(path).unwrap().try_into().unwrap();
    SigningKey::from_bytes(&seed).verifying_key().to_bytes()
}

/// What a `StubPeer` answers a request with.
#[derive(Clone)]
pub struct Answer {
    pub status: StatusCode,
    /// A JSON body; `Null` for none.
    pub body: Value,
    /// More headers, such as a redirect's `Location`.
    pub headers: Vec<(&'static str, String)>,
    /// Whether the answer carries a new `Flare-Nonce`.
    pub nonce: bool,
    /// How long the stub waits before it answers.
    pub delay: Option<std::time::Duration>,
}

impl Answer {
    pub fn status(status: StatusCode) -> Answer {
        Answer {
            status,
            body: Value::Null,
            headers: Vec::new(),
            nonce: false,
            delay: None,
        }
    }

    /// A problem body with `refusal`'s code and detail.
    pub fn problem(status: StatusCode, refusal: Refusal) -> Answer {
        let (code, detail) = (refusal.code, refusal.detail);
        Answer {
            body: json!({"type": "about:blank", "title": "refused", "status": status.as_u16(), "code": code, "detail": detail}),
            ..Answer::status(status)
        }
    }

    /// `body` as `application/json`.
    pub fn json(status: StatusCode, body: Value) -> Answer {
        Answer {
            body,
            headers: vec![("content-type", "application/json".to_owned())],
            ..Answer::status(status)
        }
    }

    /// A hand-off's 202, its receipt naming no member: what a cell answers
    /// for a message, a commit or a notice.
    pub fn accepted() -> Answer {
        Answer::json(StatusCode::ACCEPTED, json!({"members": []}))
    }
}

/// A request a `StubPeer` was sent.
#[derive(Clone, Debug)]
pub struct Asked {
    pub method: Method,
    pub path: String,
    /// The `Host` header.
    pub host: Option<String>,
    /// The nonce its `Signature-Input` names.
    pub nonce: Option<String>,
    /// Its `Idempotency-Key`, and the status it was answered with.
    pub key: Option<String>,
    pub status: StatusCode,
}

#[derive(Default)]
struct Stub {
    answers: Mutex<HashMap<(Method, String), Answer>>,
    keyed: Mutex<HashMap<String, Answer>>,
    challenges: Mutex<usize>,
    /// How many nonces a batch holds: one unless set.
    batch: Mutex<usize>,
    asked: Mutex<Vec<Asked>>,
    /// Every nonce the stub gave, in order: challenges and answers.
    given: Mutex<Vec<String>>,
}

/// A peer cell the test plays: served on `127.0.0.1`, with the host, key
/// and number the test chose. It answers `POST /v1/cells/nonces` with a
/// batch of nonces, and any other request with the answer set for its
/// method and path, 404 when none is.
pub struct StubPeer {
    pub host: String,
    pub key: SigningKey,
    pub number: u8,
    /// Where it is served: `http://127.0.0.1:<port>`.
    pub url: String,
    stub: Arc<Stub>,
    task: JoinHandle<()>,
}

impl StubPeer {
    pub async fn start(host: &str, number: u8) -> StubPeer {
        let key = SigningKey::from_bytes(&random_bytes(32).try_into().unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        StubPeer::start_with(host, number, key, listener)
    }

    /// A stub with `key`, served on `listener`: a peer that comes back.
    pub fn start_with(
        host: &str,
        number: u8,
        key: SigningKey,
        listener: tokio::net::TcpListener,
    ) -> StubPeer {
        let stub = Arc::new(Stub::default());
        let router = Router::new().fallback(answer).with_state(Arc::clone(&stub));
        let url = format!("http://{}", listener.local_addr().unwrap());
        let served = axum::serve(listener, router).into_future();
        let task = tokio::spawn(async move {
            let _ = served.await;
        });
        StubPeer {
            host: host.to_owned(),
            key,
            number,
            url,
            stub,
            task,
        }
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    /// Its entry in a peers file.
    pub fn entry(&self) -> (&str, [u8; 32], u8, Option<&str>) {
        (&self.host, self.public_key(), self.number, Some(&self.url))
    }

    /// Answers `method` on `path` with `answer` from now on.
    pub fn answer(&self, method: Method, path: &str, answer: Answer) {
        let mut answers = self.stub.answers.lock().unwrap();
        answers.insert((method, path.to_owned()), answer);
    }

    /// Answers this `Idempotency-Key` with `answer`, before method and path.
    pub fn answer_key(&self, key: &str, answer: Answer) {
        let mut keyed = self.stub.keyed.lock().unwrap();
        keyed.insert(key.to_owned(), answer);
    }

    /// Gives `count` nonces in each batch from now on.
    pub fn batch(&self, count: usize) {
        *self.stub.batch.lock().unwrap() = count;
    }

    /// How many batches of nonces it gave.
    pub fn challenges(&self) -> usize {
        *self.stub.challenges.lock().unwrap()
    }

    /// Every other request it was sent, in order.
    pub fn asked(&self) -> Vec<Asked> {
        self.stub.asked.lock().unwrap().clone()
    }

    /// Every nonce it gave, in order.
    pub fn given(&self) -> Vec<String> {
        self.stub.given.lock().unwrap().clone()
    }
}

impl Drop for StubPeer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn nonce_of(input: &str) -> Option<String> {
    let start = input.find("nonce=\"")? + "nonce=\"".len();
    let end = input[start..].find('"')?;
    Some(input[start..start + end].to_owned())
}

async fn answer(State(stub): State<Arc<Stub>>, request: Request) -> Response {
    let nonce = || {
        let nonce = b64url(&random_bytes(32));
        stub.given.lock().unwrap().push(nonce.clone());
        nonce
    };
    // The parts alone: a borrow of the whole request held across the
    // delay would make the handler not `Send`.
    let parts = request.into_parts().0;
    let (method, path) = (parts.method.clone(), parts.uri.path().to_owned());
    if method == Method::POST && path == "/v1/cells/nonces" {
        *stub.challenges.lock().unwrap() += 1;
        let count = (*stub.batch.lock().unwrap()).max(1);
        let nonces: Vec<String> = (0..count).map(|_| nonce()).collect();
        let body = json!({"nonces": nonces, "expires_at": "2026-01-01T00:05:00Z"});
        return (StatusCode::CREATED, axum::Json(body)).into_response();
    }
    let header = |name: &str| {
        let value = parts.headers.get(name);
        value.map(|value| value.to_str().unwrap().to_owned())
    };
    let key = header("idempotency-key");
    let keyed = key
        .as_ref()
        .and_then(|key| stub.keyed.lock().unwrap().get(key).cloned());
    let found = keyed.or_else(|| {
        let answers = stub.answers.lock().unwrap();
        answers.get(&(method.clone(), path.clone())).cloned()
    });
    stub.asked.lock().unwrap().push(Asked {
        method,
        path,
        host: header("host"),
        nonce: header("signature-input").as_deref().and_then(nonce_of),
        key,
        status: found
            .as_ref()
            .map_or(StatusCode::NOT_FOUND, |found| found.status),
    });
    let Some(found) = found else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Some(delay) = found.delay {
        tokio::time::sleep(delay).await;
    }
    let mut response = Response::builder().status(found.status);
    for (name, value) in &found.headers {
        response = response.header(*name, value);
    }
    if found.nonce {
        response = response.header("flare-nonce", nonce());
    }
    let body = match &found.body {
        Value::Null => Body::empty(),
        body => {
            if !found
                .headers
                .iter()
                .any(|(name, _)| *name == "content-type")
            {
                response = response.header("content-type", "application/problem+json");
            }
            Body::from(serde_json::to_vec(body).unwrap())
        }
    };
    response.body(body).unwrap()
}

/// `cell.test`, listing itself and `entries` (each `(host, public_key,
/// number, url)`) in its peers file, with `extra` settings: its key at the
/// `FLARE_CELL_KEY` they name, or a new one, and its directory the one
/// `FLARE_DIRECTORY` names, or itself.
pub async fn cell_listing(
    entries: &[(&str, [u8; 32], u8, Option<&str>)],
    extra: &[(&str, String)],
) -> TestCell {
    cell_listing_as(entries, extra, false).await
}

/// `cell_listing`, with the rate limits a cell serves with when `limited`.
pub async fn cell_listing_as(
    entries: &[(&str, [u8; 32], u8, Option<&str>)],
    extra: &[(&str, String)],
    limited: bool,
) -> TestCell {
    let keys = tempfile::tempdir().unwrap();
    let setting = |name: &str| extra.iter().find(|(key, _)| *key == name);
    let key = setting("FLARE_CELL_KEY").map_or_else(
        || keys.path().join("cell.key"),
        |(_, path)| PathBuf::from(path),
    );
    let number = setting("FLARE_CELL_NUMBER").map_or(0, |(_, number)| number.parse().unwrap());
    let directory = setting("FLARE_DIRECTORY").map_or(OWN, |(_, host)| host.as_str());
    let mut listed = vec![(OWN, own_key(&key), number, None)];
    listed.extend_from_slice(entries);
    let file = PeerFile::write(&listed, directory);
    let mut settings = vec![
        ("FLARE_PEERS", file.setting()),
        ("FLARE_CELL_KEY", key.display().to_string()),
    ];
    settings.extend(extra.iter().cloned());
    if limited {
        TestCell::start_limited_with_settings(OWN, &settings).await
    } else {
        TestCell::start_with_settings(OWN, &settings).await
    }
}

/// The settings of a cell `cell.test` whose files are in `dir`, with
/// `extra` beside them: for a test that opens the same database twice.
pub fn cell_config(dir: &Path, extra: &[(&str, String)]) -> Config {
    let at = |name: &str| dir.join(name).display().to_string();
    let own = [
        ("FLARE_CELL_HOST", "cell.test".to_owned()),
        ("FLARE_DB", at("flare.db")),
        ("FLARE_CELL_KEY", at("cell.key")),
        ("FLARE_UPLOAD_DIR", at("uploads")),
        ("FLARE_BLOBS", format!("file://{}", at("blobs"))),
        ("FLARE_BLOB_MIN_FREE_BYTES", "1".to_owned()),
        ("FLARE_AGENTS", "on".to_owned()),
    ];
    let found = |name: &str| extra.iter().chain(&own).find(|(key, _)| *key == name);
    Config::from_lookup(|name| found(name).map(|(_, value)| value.clone())).unwrap()
}
