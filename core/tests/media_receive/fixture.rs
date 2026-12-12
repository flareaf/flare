//! Real cell, media intake and SQLCipher helpers for receive journeys
//! (docs/guidelines/delivery.md D11–D13; envelopes.md E2–E3; wireframes 9.3, 9.8).

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use flare_core::outcome::{
    AttachmentState, MediaBegin, MediaFinish, Message, MessageState, Messages, Network, PutChunk,
    SendMedia, ServerInfo, SetNetwork,
};
use flare_core::secrets::SecretStore;
use flare_core::{Core, MediaMeta};
use rand::{RngCore, rngs::OsRng};
use rusqlite::{Connection, OpenFlags};
use zeroize::Zeroizing;

use crate::support::people::{connect, create_account};
use crate::support::proxy::Proxy;
use crate::support::{Cell, Device, Running, eventually};

pub(super) const PHOTO_BYTES: usize = 300 * 1024;
pub(super) const PHOTO: &str = "image/jpeg";
pub(super) const FILE: &str = "application/octet-stream";
pub(super) const VIDEO: &str = "video/mp4";
pub(super) const WAVEFORM: &str = "AAECAw";

#[derive(Clone, Copy)]
pub(super) enum Trace {
    Sender,
    Receiver,
}

pub(super) struct Pair {
    pub ana: Running,
    pub ben: Running,
    pub sender: Device,
    pub receiver: Device,
    pub from: String,
    pub to: String,
    pub cell: Cell,
}

impl Pair {
    pub async fn start() -> Self {
        Self::join(cell("keep").await, None).await
    }

    pub async fn traced(retention: &str, side: Trace) -> (Self, Proxy) {
        let cell = cell(retention).await;
        let proxy = Proxy::start_streaming_mailbox(cell.port).await;
        let pair = Self::join(cell, Some((&proxy, side))).await;
        (pair, proxy)
    }

    async fn join(cell: Cell, proxy: Option<(&Proxy, Trace)>) -> Self {
        let mut sender = Device::new(&cell.addr);
        let mut receiver = Device::new(&cell.addr);
        if let Some((proxy, side)) = proxy {
            match side {
                Trace::Sender => sender.addr.base.clone_from(&proxy.base),
                Trace::Receiver => receiver.addr.base.clone_from(&proxy.base),
            }
        }
        let (ana, ben) = (sender.start(), receiver.start());
        create_account(&ana.core, "Ana").await;
        create_account(&ben.core, "Ben").await;
        let (from, to) = connect(&ana, &ben).await;
        for core in [&ana.core, &ben.core] {
            assert!(matches!(
                core.server_info().await,
                ServerInfo::Known { media: true, .. }
            ));
            // Only a known network downloads by itself; a policy case
            // switches it explicitly.
            assert_eq!(core.set_network(Network::Wifi).await, SetNetwork::Ok);
        }
        Self {
            ana,
            ben,
            sender,
            receiver,
            from,
            to,
            cell,
        }
    }

    pub async fn photo(&self) -> (String, Vec<u8>) {
        let photo = payload(PHOTO_BYTES);
        let id = self
            .send(&[Part::named("photo.jpg", PHOTO, &photo)], "")
            .await;
        (id, photo)
    }

    pub async fn send(&self, parts: &[Part<'_>], caption: &str) -> String {
        send_media(&self.ana.core, &self.from, parts, caption).await
    }
}

async fn cell(retention: &str) -> Cell {
    Cell::start_with(&[
        ("FLARE_MEDIA", "on"),
        ("FLARE_BLOB_MIN_FREE_BYTES", "1"),
        ("FLARE_BLOB_RETENTION", retention),
    ])
    .await
}

pub(super) struct Part<'a> {
    pub name: &'a str,
    pub kind: &'a str,
    pub bytes: &'a [u8],
    pub voice: bool,
    pub alt: Option<&'a str>,
}

impl<'a> Part<'a> {
    pub fn named(name: &'a str, kind: &'a str, bytes: &'a [u8]) -> Self {
        Self {
            name,
            kind,
            bytes,
            voice: false,
            alt: None,
        }
    }

    /// A picture with its author's description; names may repeat in one album.
    pub fn described(name: &'a str, kind: &'a str, bytes: &'a [u8], alt: &'a str) -> Self {
        Self {
            alt: Some(alt),
            ..Self::named(name, kind, bytes)
        }
    }
}

pub(super) fn payload(len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    OsRng.fill_bytes(&mut bytes);
    bytes
}

pub(super) async fn send_media(
    core: &Core,
    chat: &str,
    parts: &[Part<'_>],
    caption: &str,
) -> String {
    let mut transfers = Vec::with_capacity(parts.len());
    for part in parts {
        let meta = MediaMeta {
            name: Some(part.name.into()),
            media_type: part.kind.into(),
            size: part.bytes.len() as u64,
            width: None,
            height: None,
            duration_ms: part.voice.then_some(2_000),
            waveform: part.voice.then(|| WAVEFORM.into()),
            thumbnail: None,
            alt: part.alt.map(str::to_owned),
        };
        // These synthetic images/videos exercise media transport, not metadata stripping.
        let outcome = core.media_begin(chat, meta, false).await;
        let MediaBegin::Ok { transfer_id } = outcome else {
            panic!("media intake did not start: {outcome:?}");
        };
        let mut offset = 0;
        for chunk in part.bytes.chunks(256 * 1024) {
            let received = offset + chunk.len() as u64;
            assert_eq!(
                core.put_chunk(&transfer_id, offset, chunk),
                PutChunk::Ok { received }
            );
            offset = received;
        }
        assert_eq!(
            core.media_finish(&transfer_id).await,
            MediaFinish::Sealed {
                pages: None,
                protected: false
            }
        );
        transfers.push(transfer_id);
    }
    let outcome = core.send_media(chat, &transfers, caption).await;
    let SendMedia::Queued { message } = outcome else {
        panic!("media was not queued: {outcome:?}");
    };
    message.id
}

pub(super) async fn timeline(core: &Core, chat: &str) -> Vec<Message> {
    let Messages::Ok { messages, .. } = core.messages(chat, None, None).await else {
        panic!("the connected chat must be readable");
    };
    messages
}

pub(super) async fn wait_attachment(
    core: &Core,
    chat: &str,
    id: &str,
    index: usize,
    state: AttachmentState,
) -> Message {
    eventually(&format!("attachment {index} becomes {state:?}"), || async {
        timeline(core, chat).await.into_iter().find(|message| {
            message.id == id
                && message
                    .attachments
                    .get(index)
                    .is_some_and(|part| part.state == state)
        })
    })
    .await
}

pub(super) async fn wait_received(core: &Core, chat: &str, id: &str) -> Message {
    eventually("the peer receives the media envelope", || async {
        timeline(core, chat)
            .await
            .into_iter()
            .find(|message| message.id == id && message.state == MessageState::Received)
    })
    .await
}

pub(super) struct SavedRow {
    pub blob_id: String,
    pub digest: Vec<u8>,
    pub path: Option<PathBuf>,
}

pub(super) fn saved_row(device: &Device, chat: &str, id: &str, index: u32) -> SavedRow {
    local_db(device, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .query_row(
            "SELECT blob_id, digest, local_path FROM attachments
             WHERE chat_id = ?1 AND message_id = ?2 AND idx = ?3",
            (chat, id, index),
            |row| {
                Ok(SavedRow {
                    blob_id: row.get(0)?,
                    digest: row.get(1)?,
                    path: row.get::<_, Option<String>>(2)?.map(PathBuf::from),
                })
            },
        )
        .unwrap()
}

pub(super) fn local_db(device: &Device, flags: OpenFlags) -> Connection {
    let db = Connection::open_with_flags(device.dir.path().join("flare.db"), flags).unwrap();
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
