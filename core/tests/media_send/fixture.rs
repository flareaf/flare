//! Two people and a scoped attachment relay trace on a local cell
//! (docs/guidelines/delivery.md D11–D13; envelopes.md E2–E3).

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use flare_core::codec::sha256;
use flare_core::outcome::{
    Event, MediaBegin, MediaFinish, Message, MessageState, Messages, PutChunk, SendMedia,
    ServerInfo,
};
use flare_core::secrets::SecretStore;
use flare_core::{Core, MediaMeta};
use rusqlite::{Connection, OpenFlags};
use tokio::sync::Notify;
use zeroize::Zeroizing;

use crate::support::people::{connect, create_account};
use crate::support::proxy::{BlobFault, Proxy, Seen};
use crate::support::{Cell, Device, Running, eventually};

pub(super) const START: &str = "POST /v1/blobs ";
pub(super) const HEAD: &str = "HEAD /v1/uploads/";
pub(super) const PATCH: &str = "PATCH /v1/uploads/";
pub(super) const MIB: usize = 1024 * 1024;
pub(super) const FILE_BYTES: usize = 200 * 1024;
pub(super) const CHUNK: usize = 65_536 + 13;
pub(super) const NAME: &str = "sample.bin";
pub(super) const MIME: &str = "application/octet-stream";
pub(super) type Events = Arc<Mutex<Vec<Event>>>;

pub(super) struct Pair {
    pub sender: Device,
    pub chat: String,
    pub peer: Running,
    pub peer_chat: String,
    pub proxy: Proxy,
    receiver: Device,
    post: String,
    cell: Cell,
}

impl Pair {
    pub async fn on(media: bool) -> Self {
        let cell = Cell::start_with(&[
            ("FLARE_MEDIA", if media { "on" } else { "off" }),
            ("FLARE_BLOB_MIN_FREE_BYTES", "1"),
            ("FLARE_BLOB_RETENTION", "keep"),
        ])
        .await;
        let proxy = Proxy::start_streaming_mailbox(cell.port).await;
        let mut addr = cell.addr.clone();
        addr.base.clone_from(&proxy.base);
        let sender = Device::new(&addr);
        let receiver = Device::new(&cell.addr);
        let (running, peer) = (sender.start(), receiver.start());
        create_account(&running.core, "Ana").await;
        create_account(&peer.core, "Ben").await;
        let (chat, peer_chat) = connect(&running, &peer).await;
        assert!(matches!(
            running.core.server_info().await,
            ServerInfo::Known { media: enabled, .. } if enabled == media
        ));
        eventually("the direct chat's initial sends have settled", || async {
            (!running.core.sending(&chat).await).then_some(())
        })
        .await;
        let group: String = local_db(&sender)
            .query_row("SELECT group_id FROM chats WHERE id = ?1", [&chat], |row| {
                row.get(0)
            })
            .unwrap();
        // Every test reopens the sender's install: wait until its app lets go.
        running.stop().await;
        Self {
            sender,
            chat,
            peer,
            peer_chat,
            proxy,
            receiver,
            post: format!("POST /v1/groups/{group}/messages "),
            cell,
        }
    }

    pub fn staging(&self) -> PathBuf {
        self.sender.dir.path().join("blobs/outgoing")
    }

    pub fn staged(&self, transfer: &str) -> PathBuf {
        self.staging().join(format!("{transfer}.sealed"))
    }

    pub async fn stage(&self, core: &Core, bytes: &[u8]) -> String {
        let transfer = begin(core, &self.chat, bytes.len() as u64).await;
        let mut offset = 0;
        for chunk in bytes.chunks(CHUNK) {
            offset = put(core, &transfer, offset, chunk);
        }
        assert_eq!(
            core.media_finish(&transfer).await,
            MediaFinish::Sealed {
                pages: None,
                protected: false
            }
        );
        transfer
    }

    pub async fn queue(&self, core: &Core, transfers: &[String], caption: &str) -> Message {
        let outcome = core.send_media(&self.chat, transfers, caption).await;
        let SendMedia::Queued { message } = outcome else {
            panic!("expected queued media, got {outcome:?}");
        };
        assert_eq!(message.state, MessageState::Sending);
        message
    }

    pub async fn received(&self, id: &str) -> Message {
        eventually("Ben stores Ana's media envelope", || async {
            message(&self.peer.core, &self.peer_chat, id)
                .await
                .filter(|msg| msg.state == MessageState::Received)
        })
        .await
    }

    pub async fn sent(&self, core: &Core, id: &str) -> Message {
        eventually("Ana's media message is sent", || async {
            message(core, &self.chat, id)
                .await
                .filter(|msg| msg.state == MessageState::Sent)
        })
        .await
    }

    pub fn posts(&self) -> usize {
        self.proxy
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|row| row.request.starts_with(self.post.as_str()))
            .count()
    }

    pub fn upload_trace(&self) -> Vec<Seen> {
        self.proxy
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|row| {
                [START, HEAD, PATCH]
                    .iter()
                    .any(|prefix| row.request.starts_with(*prefix))
            })
            .cloned()
            .collect()
    }

    pub fn assert_relayed(&self, id: &str, staged: &[u8]) {
        let trace = self.upload_trace();
        let reservation = trace
            .iter()
            .find(|row| row.request.starts_with(START))
            .unwrap();
        let reply: serde_json::Value = serde_json::from_str(&reservation.body).unwrap();
        let blob_id = reply["blob_id"].as_str().unwrap();
        let (local, _) = blob_id.split_once('@').unwrap();
        let relay = self.cell.database().with_file_name("blobs").join(local);
        assert!(
            fs::read(relay).unwrap() == staged,
            "the relay gets the exact staged stream"
        );

        // Bind the receiving sidecar to those bytes without reading any file key.
        let (ref_id, state, digest): (String, String, Vec<u8>) = local_db(&self.receiver)
            .query_row(
                "SELECT blob_id, state, digest FROM attachments
                 WHERE chat_id = ?1 AND message_id = ?2 AND idx = 0",
                (&self.peer_chat, id),
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(ref_id, blob_id);
        assert_eq!(state, "remote");
        assert_eq!(digest.as_slice(), sha256(staged).as_slice());
    }
}

pub(super) fn payload(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

pub(super) fn meta(size: u64) -> MediaMeta {
    MediaMeta {
        name: Some(NAME.into()),
        media_type: MIME.into(),
        size,
        width: None,
        height: None,
        duration_ms: None,
        waveform: None,
        thumbnail: None,
        alt: None,
    }
}

pub(super) async fn begin(core: &Core, chat: &str, size: u64) -> String {
    let outcome = core.media_begin(chat, meta(size), true).await;
    let MediaBegin::Ok { transfer_id } = outcome else {
        panic!("expected attachment intake, got {outcome:?}");
    };
    transfer_id
}

pub(super) fn put(core: &Core, transfer: &str, offset: u64, chunk: &[u8]) -> u64 {
    let received = offset + chunk.len() as u64;
    assert_eq!(
        core.put_chunk(transfer, offset, chunk),
        PutChunk::Ok { received }
    );
    received
}

pub(super) async fn message(core: &Core, chat: &str, id: &str) -> Option<Message> {
    let Messages::Ok { messages, .. } = core.messages(chat, None, None).await else {
        panic!("the connected chat is readable");
    };
    messages.into_iter().find(|message| message.id == id)
}

pub(super) fn changed(
    events: &Events,
    chat: &str,
    id: &str,
    check: impl Fn(&Message) -> bool,
) -> bool {
    events.lock().unwrap().iter().any(|event| match event {
        Event::MessagesChanged { chat_id, messages } if chat_id == chat => {
            messages.iter().any(|msg| msg.id == id && check(msg))
        }
        _ => false,
    })
}

pub(super) fn progress(events: &Events, transfer: &str) -> Vec<(u64, u64)> {
    events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| match event {
            Event::Progress {
                transfer_id,
                done,
                total,
            } if transfer_id == transfer => Some((*done, *total)),
            _ => None,
        })
        .collect()
}

pub(super) struct HeldPiece {
    arrived: Arc<Notify>,
    release: Arc<Notify>,
}

impl HeldPiece {
    pub fn after(proxy: &Proxy, pieces: usize) -> Self {
        for _ in 0..pieces {
            proxy.fault(PATCH, BlobFault::Pass);
        }
        let arrived = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        proxy.fault(
            PATCH,
            BlobFault::HoldAndLose {
                arrived: Arc::clone(&arrived),
                release: Arc::clone(&release),
            },
        );
        Self { arrived, release }
    }

    pub async fn arrived(&self) {
        tokio::time::timeout(Duration::from_secs(10), self.arrived.notified())
            .await
            .expect("the chosen PATCH reaches the proxy");
    }

    pub fn release(self) {
        self.release.notify_one();
    }
}

pub(super) async fn lost_piece(pair: &Pair) {
    eventually(
        "the cell accepted the piece but the client lost its answer",
        || async {
            pair.proxy
                .seen
                .lock()
                .unwrap()
                .iter()
                .any(|row| {
                    row.request.starts_with(PATCH) && row.lost && row.status.contains(" 204 ")
                })
                .then_some(())
        },
    )
    .await;
}

fn local_db(device: &Device) -> Connection {
    let db = Connection::open_with_flags(
        device.dir.path().join("flare.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let vault = Zeroizing::new(device.secrets.get("account").unwrap().unwrap());
    let mut pragma = Zeroizing::new(String::from("PRAGMA key = \"x'"));
    for byte in &vault[1..33] {
        write!(pragma, "{byte:02x}").unwrap();
    }
    pragma.push_str("'\";");
    db.execute_batch(&pragma).unwrap();
    db.busy_timeout(Duration::from_secs(2)).unwrap();
    db
}
