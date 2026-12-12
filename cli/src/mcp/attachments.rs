//! `attachment_get` and `attachment_send`: text in windows by default,
//! inline base64 within the frame on request, or a host file of any size
//! the cell stores, named inside the operator's root. The sender's file
//! name never chooses a path, and no path, name, size or text reaches a log
//! line (ARCHITECTURE.md §6; docs/guidelines/agents.md A1, A11, A12;
//! docs/guidelines/app.md F4).

use std::fs::File;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use flare_core::agents::host::{HostError, HostFileInput, HostRead, HostSource};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};

use super::attachment_text::{self, Window};
use super::files::{Refused, Target};
use super::host::Host;
use super::result::{ResultPage, send_result};
use super::tools::optional;
use super::wrap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentGet {
    conversation_id: String,
    message_id: String,
    index: u32,
    #[serde(default, deserialize_with = "optional")]
    save_to: Option<String>,
    /// The bytes inline, as base64, instead of the text.
    #[serde(default)]
    bytes: bool,
    #[serde(default)]
    offset: usize,
    #[serde(default = "attachment_text::default_window")]
    max_bytes: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentSend {
    conversation_id: String,
    #[serde(default, deserialize_with = "optional")]
    name: Option<String>,
    media_type: String,
    #[serde(default, deserialize_with = "attachment_bytes")]
    data: Option<Vec<u8>>,
    #[serde(default, deserialize_with = "optional")]
    path: Option<String>,
    #[serde(default, deserialize_with = "optional")]
    caption: Option<String>,
}

/// `bytes` and `save_to` exclude each other; a window is 4 to 256 KiB.
pub(super) fn parse_get(args: Value) -> Option<AttachmentGet> {
    let get: AttachmentGet = serde_json::from_value(args).ok()?;
    let exclusive = get.save_to.is_none() || !get.bytes;
    (!get.conversation_id.is_empty()
        && !get.message_id.is_empty()
        && get.save_to.as_ref().is_none_or(|path| !path.is_empty())
        && exclusive
        && attachment_text::WINDOW.contains(&get.max_bytes))
    .then_some(get)
}

/// Exactly one of `data` and `path`; `name` is required with `data`.
pub(super) fn parse_send(args: Value) -> Option<AttachmentSend> {
    let send: AttachmentSend = serde_json::from_value(args).ok()?;
    let source = match (&send.data, &send.path) {
        (Some(data), None) => !data.is_empty() && send.name.is_some(),
        (None, Some(path)) => !path.is_empty(),
        _ => false,
    };
    (source
        && !send.conversation_id.is_empty()
        && !send.media_type.is_empty()
        && send.name.as_ref().is_none_or(|name| !name.is_empty()))
    .then_some(send)
}

pub(super) async fn get(mut a: AttachmentGet, host: &Host) -> ResultPage {
    let core = &host.core;
    let Some(save_to) = a.save_to.take() else {
        if !a.bytes {
            let window = Window {
                offset: a.offset,
                max: a.max_bytes,
            };
            let key = (a.conversation_id, a.message_id, a.index);
            return attachment_text::read(key, window, host).await;
        }
        // Who sent it and what it is, checked first; no text is extracted.
        let header = match header(&a, host).await {
            Ok(header) => header,
            Err(error) => return ResultPage::error(error),
        };
        let read = core
            .host_attachment(&a.conversation_id, &a.message_id, a.index)
            .await;
        return page(read.map(|(_, bytes)| {
            let mut out = header;
            out.insert("data".into(), Value::String(STANDARD.encode(bytes)));
            Value::Object(out)
        }));
    };
    let Some(files) = host.files() else {
        return ResultPage::refusal("files_off");
    };
    // The attachment and the agent's right to read it come first, so the
    // destination is never touched for a file it may not have; core checks
    // both again once the download is in.
    let header = match header(&a, host).await {
        Ok(header) => header,
        Err(error) => return ResultPage::error(error),
    };
    let fetched = core
        .host_attachment_sealed(&a.conversation_id, &a.message_id, a.index)
        .await;
    let sealed = match fetched {
        Ok((_, sealed)) => sealed,
        Err(error) => return ResultPage::error(error),
    };
    let target = match blocking(move || files.create_target(&save_to)).await {
        Ok(Ok(target)) => target,
        Ok(Err(Refused)) => return ResultPage::refusal("file_refused"),
        Err(_) => return ResultPage::error(HostError::Unavailable),
    };
    page(
        save(target, move |file| sealed.save(file))
            .await
            .map(|(path, size)| {
                let mut out = header;
                out.insert("saved".into(), json!({"path":path,"size":size}));
                Value::Object(out)
            }),
    )
}

/// The attribution a byte read or a save carries: the message, its author
/// and the file's wrapped facts.
async fn header(a: &AttachmentGet, host: &Host) -> HostRead<Map<String, Value>> {
    let (info, author) = host
        .core
        .host_attachment_header(&a.conversation_id, &a.message_id, a.index)
        .await?;
    let at = (a.conversation_id.as_str(), a.message_id.as_str());
    Ok(wrap::attachment_header(at, &author, &info))
}

/// Writes the request's scratch file off the async thread, then, only if
/// the request is still wanted, links it to its name on another blocking
/// turn: a cancelled call never publishes, and its scratch file goes with
/// the worker's result. A name that appeared meanwhile is `file_refused`,
/// as it is before the transfer.
async fn save(
    mut target: Target,
    write: impl FnOnce(&mut File) -> HostRead<u64> + Send + 'static,
) -> HostRead<(String, u64)> {
    let (target, size) = blocking(move || {
        let size = write(target.file())?;
        target.sync().map_err(|_| HostError::Unavailable)?;
        Ok::<_, HostError>((target, size))
    })
    .await
    .map_err(|_| HostError::Unavailable)??;
    let path = blocking(move || target.publish())
        .await
        .map_err(|_| HostError::Unavailable)?
        .map_err(|Refused| HostError::FileRefused)?;
    Ok((path, size))
}

pub(super) async fn send(a: AttachmentSend, host: &Host) -> ResultPage {
    let (source, name) = match (a.data, a.path) {
        (Some(data), None) => (HostSource::Bytes(data), a.name.unwrap_or_default()),
        (None, Some(path)) => {
            // No root, no host paths; then the target, the role and media,
            // so a refusal never depends on what the filesystem holds.
            let Some(files) = host.files() else {
                return ResultPage::refusal("files_off");
            };
            if let Err(refused) = host
                .core
                .host_file_preflight(&a.conversation_id, None)
                .await
            {
                return send_result(refused, "message_id");
            }
            let Ok(Ok(source)) = blocking(move || files.open_source(&path)).await else {
                return ResultPage::refusal("file_refused");
            };
            let name = a.name.unwrap_or(source.name);
            (HostSource::File(source.file, source.size), name)
        }
        _ => return ResultPage::refusal("file_refused"),
    };
    let input = HostFileInput {
        source,
        name,
        media_type: a.media_type,
        caption: a.caption,
        text_format: None,
        document: None,
        consumer: host.consumer().to_owned(),
        reply_to: None,
    };
    send_result(
        host.core.host_file_send(&a.conversation_id, input).await,
        "message_id",
    )
}

/// Filesystem work off the async thread.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    tokio::task::spawn_blocking(work).await
}

fn page(read: HostRead<Value>) -> ResultPage {
    match read {
        Ok(value) => ResultPage::ok(value, "ok"),
        Err(error) => ResultPage::error(error),
    }
}

fn attachment_bytes<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<u8>>, D::Error> {
    let encoded = String::deserialize(deserializer)?;
    STANDARD
        .decode(encoded)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

#[cfg(all(test, unix))]
mod tests;
