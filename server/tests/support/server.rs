//! Two cells of one server that reach each other (docs/guidelines/cells.md C5, C7, C8, C9).
//!
//! A client talks to a cell in the test's process, as `TestCell` does; the
//! cells call each other over loopback sockets, because `PeerClient` is
//! `reqwest`. `c1.test` (number 0) is the directory, `c2.test` number 1.
//! Every setting is known before either cell starts, and each stops with a
//! graceful shutdown. No outbox loop runs behind a test cell: a test hands
//! off with `settle`, or with `cells::handoff::drain_once` itself.

use std::future::IntoFuture;
use std::net::SocketAddr;

use axum::body::Body;
use axum::http::{HeaderValue, Request, StatusCode, header};
use ed25519_dalek::SigningKey;
use flare_server::cells::handoff;
use http_body_util::BodyExt;
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::agent::{TestAgent, TestHost, answer, approve, credential, decide, find, packages};
use super::cells::{PeerFile, write_cell_key};
use super::client::{TestClient, b64url, random_bytes};
use super::group::{TestGroup, claimed_refs, mailbox, welcome};
use super::peer::{CellSigning, fresh, sign_cell};
use super::port::Reserved;
use super::{TestCell, TestResponse};

pub const HOSTS: [&str; 2] = ["c1.test", "c2.test"];

/// A cell being served: the task that serves it and its stop signal.
struct Served {
    task: JoinHandle<()>,
    stop: oneshot::Sender<()>,
}

/// Two cells, `cells[i]` with host `HOSTS[i]` and number `i`.
pub struct TestServer {
    pub cells: [TestCell; 2],
    keys: [SigningKey; 2],
    addrs: [SocketAddr; 2],
    served: [Option<Served>; 2],
    /// The port of each stopped cell, held for its start.
    reserved: [Option<Reserved>; 2],
    _peers: PeerFile,
    _dir: TempDir,
}

/// Ana on cell 0 and Ben on cell 1, in a group homed on cell 0.
pub struct Pair {
    pub ana: TestClient,
    pub ben: TestClient,
    /// The references Ben's welcome named.
    pub ben_refs: Vec<String>,
    pub group: TestGroup,
}

impl TestServer {
    pub async fn start_pair() -> TestServer {
        TestServer::start(false, &[]).await
    }

    /// The pair with the rate limits a cell serves with.
    pub async fn start_pair_limited() -> TestServer {
        TestServer::start(true, &[]).await
    }

    /// The pair, each cell with `extra` beside the pair's own settings.
    pub async fn start_pair_with(extra: &[(&str, String)]) -> TestServer {
        TestServer::start(false, extra).await
    }

    async fn start(limited: bool, extra: &[(&str, String)]) -> TestServer {
        let dir = tempfile::tempdir().unwrap();
        let listeners = [bind().await, bind().await];
        let addrs = listeners
            .each_ref()
            .map(|listener| listener.local_addr().unwrap());
        let urls = addrs.map(|addr| format!("http://{addr}"));
        let keys = [write_cell_key(dir.path()), write_cell_key(dir.path())];
        let entries = [
            (HOSTS[0], keys[0].1, 0, Some(urls[0].as_str())),
            (HOSTS[1], keys[1].1, 1, Some(urls[1].as_str())),
        ];
        let peers = PeerFile::write(&entries, HOSTS[0]);
        let mut cells = Vec::new();
        for (number, (path, _)) in keys.iter().enumerate() {
            let mut settings = vec![
                ("FLARE_CELL_KEY", path.display().to_string()),
                ("FLARE_PEERS", peers.setting()),
                ("FLARE_DIRECTORY", HOSTS[0].to_owned()),
                ("FLARE_CELL_NUMBER", number.to_string()),
                // Each cell's own, so a test sees that only the directory
                // makes one.
                (
                    "FLARE_VRF_KEY",
                    dir.path()
                        .join(format!("vrf-{number}.key"))
                        .display()
                        .to_string(),
                ),
            ];
            settings.extend(extra.iter().cloned());
            let cell = if limited {
                TestCell::start_limited_with_settings(HOSTS[number], &settings).await
            } else {
                TestCell::start_with_settings(HOSTS[number], &settings).await
            };
            cells.push(cell);
        }
        let [first, second] = listeners;
        let served = [
            Some(serve(&cells[0], first)),
            Some(serve(&cells[1], second)),
        ];
        let seed = |path: &std::path::Path| {
            let seed: [u8; 32] = std::fs::read(path).unwrap().try_into().unwrap();
            SigningKey::from_bytes(&seed)
        };
        TestServer {
            keys: [seed(&keys[0].0), seed(&keys[1].0)],
            cells: cells.try_into().ok().unwrap(),
            addrs,
            served,
            reserved: [None, None],
            _peers: peers,
            _dir: dir,
        }
    }

    /// Stops both cells gracefully and waits until they have.
    pub async fn stop(mut self) {
        for i in 0..2 {
            self.stop_cell(i).await;
        }
    }

    /// Stops cell `i` as a cell stops: its `closing` begins, then it stops
    /// gracefully, and its port is held, refusing every connection, until
    /// `start_cell`.
    pub async fn stop_cell(&mut self, i: usize) {
        if let Some(served) = self.served[i].take() {
            self.cells[i].state.closing.begin();
            let _ = served.stop.send(());
            served.task.await.unwrap();
            self.reserved[i] = Some(Reserved::at(self.addrs[i]).await);
        }
    }

    /// Serves cell `i` again on the port it had, with the same state and a
    /// new `closing`: nothing is opened again.
    pub async fn start_cell(&mut self, i: usize) {
        let Some(reserved) = self.reserved[i].take() else {
            return;
        };
        self.cells[i].reopen();
        self.served[i] = Some(serve(&self.cells[i], reserved.listen().await));
    }

    /// Hands off until no cell that is served delivers a row: a stopped
    /// cell's outbox stops with it.
    pub async fn settle(&self) {
        loop {
            let mut delivered = 0;
            for (cell, served) in self.cells.iter().zip(&self.served) {
                if served.is_some() {
                    delivered += handoff::drain_once(&cell.state).await.unwrap();
                }
            }
            if delivered == 0 {
                return;
            }
        }
    }

    /// What `client`'s mailbox on cell `i` holds, read without following.
    pub async fn drain_mailbox(&self, i: usize, client: &TestClient) -> Vec<Value> {
        mailbox(&self.cells[i], client).await
    }

    /// Ana on cell 0, Ben on cell 1, and a group homed on cell 0 that a
    /// commit welcomed Ben into, settled.
    pub async fn pair_in_group(&self) -> Pair {
        let ana = TestClient::new_account(&self.cells[0]).await;
        let ben = TestClient::new_account(&self.cells[1]).await;
        let mut group = TestGroup::create(&self.cells[0], &ana).await;
        let ben_refs = claimed_refs(&self.cells[1], &ben).await;
        let welcomes = vec![welcome(&ben_refs, &random_bytes(64))];
        let committed = group.commit(&self.cells[0], welcomes, &[]).await;
        assert_eq!(committed.status, StatusCode::OK, "{:?}", committed.body);
        self.settle().await;
        Pair {
            ana,
            ben,
            ben_refs,
            group,
        }
    }

    /// `request` signed with cell `i`'s key for cell `j`'s host, over a
    /// nonce of cell `j` and what its headers state, with that `Host`: a
    /// request cell `i` sends `j`.
    pub async fn sign_as(&self, i: usize, j: usize, request: Request<Body>) -> Request<Body> {
        let (mut parts, body) = request.into_parts();
        let bytes = body.collect().await.unwrap().to_bytes();
        let nonce = fresh(&self.cells[j]).await;
        let with = CellSigning {
            keyid: HOSTS[i],
            nonce: Some(&nonce),
            created: self.cells[j].clock.unix(),
        };
        let target = format!("https://{}{}", HOSTS[j], parts.uri);
        let covered = (!bytes.is_empty()).then_some(&bytes[..]);
        parts
            .headers
            .insert(header::HOST, HeaderValue::from_static(HOSTS[j]));
        let signed = (&parts.method, target.as_str());
        sign_cell(&self.keys[i], signed, covered, &with, &mut parts.headers);
        Request::from_parts(parts, Body::from(bytes))
    }

    /// Moves both cells' clocks forward: a cell signature more than 60
    /// seconds from the verifier's clock is refused.
    pub fn advance(&self, secs: i64) {
        for cell in &self.cells {
            cell.advance(secs);
        }
    }

    /// The cell a device's address names.
    pub fn home_of(&self, client: &TestClient) -> usize {
        let host = client.id().rsplit_once('@').unwrap().1;
        HOSTS.iter().position(|known| *known == host).unwrap()
    }

    /// An agent of `sponsor`'s account whose credential ends `days` ahead,
    /// paired by a host that talks to `cells[host_cell]`, with the sponsor
    /// talking to its own cell; the host reads the token with its claim.
    pub async fn pair_agent_across(
        &self,
        host_cell: usize,
        sponsor: &TestClient,
        days: i64,
    ) -> TestAgent {
        let (host, id) = self.detailed_across(host_cell, sponsor).await;
        let own = &self.cells[self.home_of(sponsor)];
        let key_packages = packages();
        let agent_key = host.agent.device_key();
        let body = approve(credential(sponsor, &agent_key, days, own, &key_packages));
        let decided = decide(own, sponsor, &id, body).await;
        assert_eq!(decided.status, StatusCode::OK, "{:?}", decided.body);
        let read = host.wait(&self.cells[host_cell], &id).await;
        assert_eq!(read.status, StatusCode::OK);
        let pairing = read.json();
        assert_eq!(pairing["state"], "approved");
        let agent_id = pairing["agent_id"].as_str().unwrap().to_owned();
        let token = pairing["delivery_token"].as_str().unwrap().to_owned();
        let client = TestClient {
            identity: sponsor.identity.clone(),
            device: host.agent.device.clone(),
            device_id: Some(agent_id.clone()),
        };
        TestAgent {
            agent_id,
            token,
            client,
            key_packages,
        }
    }

    /// A pairing opened on `cells[host_cell]`, found and answered by
    /// `sponsor` through its own cell, the host's details left on the
    /// pairing's cell: ready for a decision.
    pub async fn detailed_across(
        &self,
        host_cell: usize,
        sponsor: &TestClient,
    ) -> (TestHost, String) {
        let (on, own) = (&self.cells[host_cell], &self.cells[self.home_of(sponsor)]);
        let host = TestHost::new();
        let (id, code) = host.open(on).await;
        assert_eq!(find(own, sponsor, &code).await.status, StatusCode::OK);
        assert_eq!(answer(own, sponsor, &id).await, StatusCode::NO_CONTENT);
        let left: TestResponse = host.details(on, &id, &random_bytes(64)).await;
        assert_eq!(left.status, StatusCode::NO_CONTENT);
        (host, id)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        for served in self.served.iter_mut().filter_map(Option::take) {
            let _ = served.stop.send(());
        }
    }
}

/// Serves `cell` on `listener` the way a cell is served, with a graceful
/// shutdown on the signal.
fn serve(cell: &TestCell, listener: tokio::net::TcpListener) -> Served {
    let (stop, stopped) = oneshot::channel::<()>();
    let app = flare_server::app(cell.state.clone());
    let service = app.into_make_service_with_connect_info::<SocketAddr>();
    let served = axum::serve(listener, service)
        .with_graceful_shutdown(async move {
            let _ = stopped.await;
        })
        .into_future();
    let task = tokio::spawn(async move {
        let _ = served.await;
    });
    Served { task, stop }
}

/// A message as a member sends it, under a fresh `Idempotency-Key`.
pub fn message(group: &TestGroup, bytes: &[u8]) -> Request<Body> {
    let path = format!("/v1/groups/{}/messages", group.group_id);
    let request = Request::post(path)
        .header(header::AUTHORIZATION, format!("Bearer {}", group.bearer()))
        .header(header::CONTENT_TYPE, "message/mls")
        .header("idempotency-key", b64url(&random_bytes(12)));
    request.body(Body::from(bytes.to_vec())).unwrap()
}

/// One row of a cell's outbox, read from its database.
#[derive(Debug)]
pub struct OutboxLine {
    pub peer_host: String,
    pub attempts: i64,
    /// The row's `Idempotency-Key`.
    pub key: String,
    pub body: Value,
}

/// A read-only look at `cell`'s database: what no response carries.
pub fn db(cell: &TestCell) -> rusqlite::Connection {
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
    rusqlite::Connection::open_with_flags(&cell.state.config.db, flags).unwrap()
}

/// `cell`'s outbox rows, in order.
pub fn outbox(cell: &TestCell) -> Vec<OutboxLine> {
    let conn = db(cell);
    let mut statement = conn
        .prepare("SELECT peer_host, attempts, body, key FROM outbox ORDER BY id")
        .unwrap();
    let rows = statement.query_map([], |row| {
        let body: Vec<u8> = row.get(2)?;
        Ok(OutboxLine {
            peer_host: row.get(0)?,
            attempts: row.get(1)?,
            body: serde_json::from_slice(&body).unwrap(),
            key: row.get(3)?,
        })
    });
    rows.unwrap().map(Result::unwrap).collect()
}

/// A member row on a group's home: its cell, the device its cell
/// reported, and when its cell reported it left and its agent revoked.
pub type MemberRow = (Option<String>, Option<String>, Option<i64>, Option<i64>);

/// The member row of `member_ref` in `group_id` on `cell`.
pub fn member_row(cell: &TestCell, group_id: &str, member_ref: &str) -> Option<MemberRow> {
    let sql = "SELECT cell_host, device_id, left_at, agent_revoked_at FROM group_members \
               WHERE group_id = ?1 AND member_ref = ?2";
    let row = db(cell).query_row(sql, [group_id, member_ref], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    });
    rusqlite::OptionalExtension::optional(row).unwrap()
}

/// The references a cell holds for `group_id` in `handed_members`.
pub fn handed(cell: &TestCell, group_id: &str) -> Vec<String> {
    let conn = db(cell);
    let sql = "SELECT member_ref FROM handed_members WHERE group_id = ?1 ORDER BY member_ref";
    let mut statement = conn.prepare(sql).unwrap();
    let rows = statement.query_map([group_id], |row| row.get(0)).unwrap();
    rows.map(Result::unwrap).collect()
}

async fn bind() -> tokio::net::TcpListener {
    tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap()
}
