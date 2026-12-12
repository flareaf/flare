//! Read one authorized message attachment from its relay, then recheck scope
//! before releasing plaintext: inline when small, else as verified
//! ciphertext a host saves to a file (ARCHITECTURE.md §6;
//! docs/guidelines/agents.md A1, A4; docs/guidelines/delivery.md D11–D13;
//! envelopes.md E2).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime};

use tokio::sync::Notify;
use zeroize::Zeroizing;

use crate::agent_card::Role;
use crate::agents::host::{HostError, HostFile, HostRead, authorize, authorized_chat, room_card};
use crate::blob::stall::{Beat, bounded};
use crate::blob::{Auth, BlobError, BlobRef, Sink, crypto, download, padme};
use crate::codec::{b64url, new_id, sha256};
use crate::engine::{Core, Loaded};
use crate::link::address_host;
use crate::media::MAX_SEALED;
use crate::media::source::{MediaSource, MediaSourceFields};
use crate::session::{Net, Session};
use crate::store::{attachments, host_activity, host_settings};

const MAX_HOST_PLAINTEXT: u64 = 16 * 1024 * 1024;
/// A download that moves no byte for this long is interrupted (D12).
const STALL: Duration = Duration::from_secs(60);
/// An interrupted download's part is kept this long for the same call.
const KEEP_PART: Duration = Duration::from_secs(3_600);

/// The downloads running now, by the file each completes into: one at a
/// time for each attachment, and never swept. Only a call that holds its
/// turn is listed; one still waiting leaves nothing behind if cancelled.
static ACTIVE: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);
/// Rung whenever a turn ends.
static ENDED: LazyLock<Notify> = LazyLock::new(Notify::new);

/// This call's turn at one attachment's resumable part, given back when
/// dropped, by any return or a cancelled call.
struct Turn {
    path: PathBuf,
}

impl Turn {
    async fn take(path: &Path) -> HostRead<Self> {
        loop {
            // Listen before looking, so an end between the two is heard.
            let ended = ENDED.notified();
            tokio::pin!(ended);
            ended.as_mut().enable();
            if ACTIVE
                .lock()
                .map_err(|_| HostError::Unavailable)?
                .insert(path.to_owned())
            {
                return Ok(Self {
                    path: path.to_owned(),
                });
            }
            ended.await;
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if let Ok(mut active) = ACTIVE.lock() {
            active.remove(&self.path);
        }
        ENDED.notify_waiters();
    }
}

/// A received attachment's whole, verified ciphertext, deleted when dropped.
/// [`HostSealed::save`] writes its plaintext into a file the host opened.
pub struct HostSealed {
    path: PathBuf,
    pub(crate) blob: BlobRef,
}

impl HostSealed {
    /// Decrypts into `target`, checking every chunk and the length; returns
    /// the plain size. On an error the target holds no complete file.
    pub fn save(&self, target: &mut fs::File) -> HostRead<u64> {
        crypto::open_into(&self.path, target, &self.blob.key, self.blob.plain_len)
            .map_err(|_| HostError::Unavailable)?;
        Ok(self.blob.plain_len)
    }

    /// Its plaintext at any offset, each chunk authenticated as it is read;
    /// nothing is written.
    pub(crate) fn source(&self) -> MediaSource {
        MediaSource::new(MediaSourceFields {
            name: None,
            media_type: String::new(),
            plain_len: self.blob.plain_len,
            sealed_len: padme::sealed_len(self.blob.plain_len),
            path: self.path.clone(),
            key: Zeroizing::new(self.blob.key),
            stamp: String::new(),
        })
    }
}

/// Which file an attachment named when a host read it, in which room: a
/// later read releases nothing it kept unless both still hold.
pub struct HostStamp {
    group: String,
    blob: BlobRef,
}

impl HostStamp {
    /// Whether `sealed` is the very file this stamp names.
    pub(crate) fn names(&self, sealed: &HostSealed) -> bool {
        sealed.blob == self.blob
    }
}

impl Drop for HostSealed {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct Fetch {
    net: Arc<Net>,
    group: String,
    info: HostFile,
    blob: BlobRef,
}

impl Core {
    /// An attachment's facts and identity, checked as a fetch is, with no
    /// transfer: a reader that needs no bytes stops here.
    pub(crate) async fn host_attachment_info(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
    ) -> HostRead<(HostFile, HostStamp)> {
        let fetch = self
            .host_fetch(chat_id, message_id, index, MAX_SEALED)
            .await?;
        let stamp = HostStamp {
            group: fetch.group,
            blob: fetch.blob,
        };
        Ok((fetch.info, stamp))
    }

    /// Whether text read before may still leave: the agent may still read
    /// the message in that room, under the same settings, and the
    /// attachment is the same file. No network call is made.
    pub async fn host_attachment_current(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
        stamp: &HostStamp,
    ) -> HostRead<()> {
        let (guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_ref()) else {
            return Err(HostError::Unavailable);
        };
        if readable_group(session, chat_id, message_id)? != stamp.group {
            return Err(HostError::Unavailable);
        }
        let same = attachments::for_message(session.store.conn(), chat_id, message_id, index)
            .map_err(|_| HostError::Unavailable)?
            .is_some_and(|(_, current)| current == stamp.blob);
        if same {
            Ok(())
        } else {
            Err(HostError::NoAttachment)
        }
    }

    /// Fetch by local message coordinates, never by a blob address supplied by
    /// the harness. The exact agent transport holds the only bearer used.
    pub async fn host_attachment(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
    ) -> HostRead<(HostFile, Vec<u8>)> {
        let fetch = self
            .host_fetch(chat_id, message_id, index, MAX_HOST_PLAINTEXT)
            .await?;
        let auth = Auth::Agent {
            group_id: fetch.group.clone(),
        };
        let mut plain = Zeroizing::new(Vec::new());
        let sink = Sink::Bytes(&mut plain);
        let result = download::fetch(&fetch.net, &auth, &fetch.blob, sink, &|_, _| {}).await;
        let result = result.map_err(|error| blob_error(error, false));
        self.host_fetched(chat_id, message_id, index, &fetch, result)
            .await?;
        Ok((fetch.info, std::mem::take(&mut *plain)))
    }

    /// As [`Core::host_attachment`] for a file of any size a cell stores:
    /// the ciphertext lands under `blobs/agent-incoming`, its digest checked,
    /// and is never decrypted here. A stalled download is interrupted and
    /// its part kept, so the same call resumes it within the hour. Calls
    /// for one attachment take turns at its part; each gets a file of its
    /// own.
    pub async fn host_attachment_sealed(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
    ) -> HostRead<(HostFile, HostSealed)> {
        let fetch = self
            .host_fetch(chat_id, message_id, index, MAX_SEALED)
            .await?;
        let dir = self.host_incoming();
        sweep(&dir);
        fs::create_dir_all(&dir).map_err(|_| HostError::Unavailable)?;
        let mut name = format!("{chat_id}\0{message_id}\0{index}\0");
        name.push_str(&fetch.blob.blob_id);
        let path = dir.join(format!("{}.sealed", b64url(&sha256(name.as_bytes())[..18])));
        let auth = Auth::Agent {
            group_id: fetch.group.clone(),
        };
        let turn = Turn::take(&path).await?;
        let beat = Beat::new();
        let sink = Sink::Watched(&path, &beat);
        let download = download::fetch(&fetch.net, &auth, &fetch.blob, sink, &|_, _| {});
        let result = bounded(&beat, STALL, download).await;
        // The verified whole moves to a name no other call uses before the
        // turn ends; an interrupted download's part stays for the next one.
        let own = dir.join(format!("{}.sealed", new_id()));
        let result = result
            .map_err(|error| blob_error(error, true))
            .and_then(|()| fs::rename(&path, &own).map_err(|_| HostError::Unavailable));
        drop(turn);
        // Dropped on any error below, its file is removed.
        let sealed = result.map(|()| HostSealed {
            path: own,
            blob: fetch.blob.clone(),
        });
        let moved = sealed.as_ref().map(|_| ()).map_err(|error| *error);
        self.host_fetched(chat_id, message_id, index, &fetch, moved)
            .await?;
        Ok((fetch.info, sealed?))
    }

    /// Ciphertext a host downloads to save; nothing here is plaintext.
    pub(crate) fn host_incoming(&self) -> PathBuf {
        self.inner
            .settings
            .data_dir
            .join("blobs")
            .join("agent-incoming")
    }

    async fn host_fetch(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
        max: u64,
    ) -> HostRead<Fetch> {
        let (guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_ref()) else {
            return Err(HostError::Unavailable);
        };
        let group = readable_group(session, chat_id, message_id)?;
        let conn = session.store.conn();
        let entry = attachments::for_message(conn, chat_id, message_id, index)
            .map_err(|_| HostError::Unavailable)?;
        let Some((info, blob)) = entry else {
            return Err(HostError::NoAttachment);
        };
        if info.size > max || padme::sealed_len(info.size) > MAX_SEALED {
            return Err(HostError::TooLarge { max: None });
        }
        // Group blobs live at the group's home. Do not send an unrelated
        // cell an MLS member's proposed address, even as a path segment.
        let home = address_host(&group).ok_or(HostError::Unavailable)?;
        if address_host(&blob.blob_id) != Some(home) {
            return Err(HostError::NoAttachment);
        }
        Ok(Fetch {
            net: Arc::clone(&session.net),
            group,
            info,
            blob,
        })
    }

    /// The scope and the attachment are rechecked after the bytes arrive.
    async fn host_fetched(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
        fetch: &Fetch,
        result: HostRead<()>,
    ) -> HostRead<()> {
        let (guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_ref()) else {
            return Err(HostError::Unavailable);
        };
        let current_group = readable_group(session, chat_id, message_id)?;
        if !Arc::ptr_eq(&session.net, &fetch.net) || current_group != fetch.group {
            return Err(HostError::Unavailable);
        }
        result?;
        let same = attachments::for_message(session.store.conn(), chat_id, message_id, index)
            .map_err(|_| HostError::Unavailable)?
            .is_some_and(|(_, current)| current == fetch.blob);
        if same {
            Ok(())
        } else {
            Err(HostError::NoAttachment)
        }
    }
}

/// A download that only stopped is resumable when `resumable`.
fn blob_error(error: BlobError, resumable: bool) -> HostError {
    match error {
        BlobError::Gone => HostError::NoAttachment,
        BlobError::Refused { status: 403, .. } => HostError::NotAllowed,
        BlobError::Interrupted | BlobError::Unreachable | BlobError::Io if resumable => {
            HostError::Interrupted
        }
        _ => HostError::Unavailable,
    }
}

/// Parts idle for an hour, and whole files a crashed call left, go; a
/// download running now keeps its part, however old. Run before each save
/// and by the host's own upkeep, so a part outlives no hour unasked. Each
/// file is checked and removed under the lock a turn is taken under, so no
/// call can claim a part between the two.
pub(crate) fn sweep(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let whole = if path.extension().is_some_and(|ext| ext == "part") {
            path.with_extension("")
        } else {
            path.clone()
        };
        let Ok(active) = ACTIVE.lock() else {
            return;
        };
        if active.contains(&whole) {
            continue;
        }
        let old = fs::symlink_metadata(&path)
            .and_then(|meta| meta.modified())
            .is_ok_and(|at| {
                SystemTime::now()
                    .duration_since(at)
                    .is_ok_and(|age| age > KEEP_PART)
            });
        if old {
            let _ = fs::remove_file(&path);
        }
        drop(active);
    }
}

fn readable_group(session: &Session, chat_id: &str, message_id: &str) -> HostRead<String> {
    let host = authorize(session, Role::Read)?;
    let chat = authorized_chat(session, chat_id, host)?;
    if !room_card(session, &chat, host)?.allows(Role::Read) {
        return Err(HostError::NotAllowed);
    }
    let conn = session.store.conn();
    let settings =
        host_settings::get(conn, &chat.mls_group_id).map_err(|_| HostError::Unavailable)?;
    if !host_activity::message_visible(conn, chat_id, message_id)
        .map_err(|_| HostError::Unavailable)?
        || settings.mentions_only && !conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM messages WHERE chat_id = ?1 AND id = ?2 AND mentions_me)",
            (chat_id, message_id), |row| row.get::<_, bool>(0),
        ).map_err(|_| HostError::Unavailable)?
    {
        return Err(HostError::NoSuchMessage);
    }
    chat.group_id.ok_or(HostError::NoSuchChat)
}

#[cfg(test)]
mod tests;
