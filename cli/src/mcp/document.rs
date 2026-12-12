//! `document_send`: markdown a harness wrote, inline or as one file inside
//! the operator's `--files` root, sent as a person's composer sends it:
//! format v1 text when it fits one message, else a long form held whole
//! for the sponsor (ARCHITECTURE.md §6; docs/guidelines/agents.md A1, A11,
//! A12; docs/guidelines/envelopes.md E10; docs/guidelines/text.md T2,
//! T6).

use std::io::Read;

use flare_core::agents::host::{HostDocumentSend, HostError, HostSend};
use flare_core::document::LONG_FORM_MAX_BYTES;
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::files::Refused;
use super::host::Host;
use super::result::{ResultPage, send_result};
use super::tools::optional;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DocumentSend {
    conversation_id: String,
    #[serde(default, deserialize_with = "optional")]
    text: Option<String>,
    #[serde(default, deserialize_with = "optional")]
    path: Option<String>,
    #[serde(default, deserialize_with = "optional")]
    reply_to: Option<String>,
}

/// Exactly one of `text` and `path`, neither empty.
pub(super) fn parse(args: Value) -> Option<DocumentSend> {
    let send: DocumentSend = serde_json::from_value(args).ok()?;
    let source = match (&send.text, &send.path) {
        (Some(text), None) => !text.is_empty(),
        (None, Some(path)) => !path.is_empty(),
        _ => false,
    };
    (source
        && !send.conversation_id.is_empty()
        && send.reply_to.as_ref().is_none_or(|id| !id.is_empty()))
    .then_some(send)
}

pub(super) async fn send(a: DocumentSend, host: &Host) -> ResultPage {
    let markdown = match (a.text, a.path) {
        (Some(text), None) => Zeroizing::new(text),
        (None, Some(path)) => match from_path(&a.conversation_id, path, host).await {
            Ok(markdown) => markdown,
            Err(refused) => return refused,
        },
        _ => return ResultPage::invalid_params(),
    };
    let sent = host
        .core
        .host_document_send(
            &a.conversation_id,
            &markdown,
            a.reply_to.as_deref(),
            host.consumer(),
        )
        .await;
    match sent {
        HostDocumentSend::Text(send) => sent_as(send, "text"),
        HostDocumentSend::LongForm(send) => sent_as(send, "long_form"),
        HostDocumentSend::Empty => ResultPage::invalid_params(),
        HostDocumentSend::TooLong => ResultPage::error(HostError::TooLarge {
            max: Some(LONG_FORM_MAX_BYTES as u64),
        }),
        HostDocumentSend::NoExcerpt => ResultPage::ok(json!({"state":"refused"}), "refused"),
    }
}

fn sent_as(send: HostSend, route: &'static str) -> ResultPage {
    send_result(send, "message_id").with_field("sent_as", json!(route))
}

/// The named file as UTF-8, read once: no root, no host paths; then the
/// conversation and the role, so a refusal never depends on what the
/// filesystem holds. A cell without media still takes short text.
async fn from_path(chat: &str, path: String, host: &Host) -> Result<Zeroizing<String>, ResultPage> {
    let Some(files) = host.files() else {
        return Err(ResultPage::refusal("files_off"));
    };
    if let Err(refused) = host.core.host_document_preflight(chat).await {
        return Err(send_result(refused, "message_id"));
    }
    let read = tokio::task::spawn_blocking(move || -> Result<Named, Refused> {
        let source = files.open_source(&path)?;
        if source.size > LONG_FORM_MAX_BYTES as u64 {
            return Ok(Named::TooLarge);
        }
        let mut bytes = Zeroizing::new(Vec::with_capacity(source.size as usize));
        source
            .file
            .take(LONG_FORM_MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Refused)?;
        // A file that changed size since it was opened is refused.
        if bytes.len() as u64 != source.size {
            return Err(Refused);
        }
        Ok(match String::from_utf8(std::mem::take(&mut *bytes)) {
            Ok(text) => Named::Text(Zeroizing::new(text)),
            Err(error) => {
                let _ = Zeroizing::new(error.into_bytes());
                Named::NotUtf8
            }
        })
    })
    .await;
    match read {
        Ok(Ok(Named::Text(text))) => Ok(text),
        Ok(Ok(Named::TooLarge)) => Err(ResultPage::error(HostError::TooLarge {
            max: Some(LONG_FORM_MAX_BYTES as u64),
        })),
        Ok(Ok(Named::NotUtf8)) => Err(ResultPage::invalid_params()),
        Ok(Err(Refused)) => Err(ResultPage::refusal("file_refused")),
        Err(_) => Err(ResultPage::error(HostError::Unavailable)),
    }
}

/// What reading a named document came to.
enum Named {
    Text(Zeroizing<String>),
    TooLarge,
    NotUtf8,
}
