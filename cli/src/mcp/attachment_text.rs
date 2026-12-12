//! `attachment_get`'s text: read once by core, kept for paging in this
//! host's one slot until a deadline fixed when it was read, and every later
//! window let out only after core checks the agent may still read the same
//! file. A window starts only at 0, a page start, or an offset a window of
//! this attachment reported; it never splits a grapheme nor outgrows
//! `max_bytes` (ARCHITECTURE.md §6; docs/guidelines/agents.md A1, A4, A12;
//! docs/guidelines/text.md T2, T3).

use std::ops::RangeInclusive;
use std::sync::Arc;

use flare_core::agents::host::{HostError, HostTextState, HostWindowError};
use serde_json::json;

use super::host::Host;
use super::result::ResultPage;
use super::text_slot::TextKey;
use super::wrap;

/// A window holds 4 KiB to 256 KiB of text.
pub(super) const WINDOW: RangeInclusive<usize> = 4096..=262_144;
const DEFAULT_WINDOW: usize = 65_536;

pub(super) fn default_window() -> usize {
    DEFAULT_WINDOW
}

/// Where the window starts, in UTF-8 bytes of the text, and its largest
/// size.
pub(super) struct Window {
    pub(super) offset: usize,
    pub(super) max: usize,
}

pub(super) async fn read(key: TextKey, window: Window, host: &Host) -> ResultPage {
    let core = &host.core;
    let (chat, message, index) = (&key.0, &key.1, key.2);
    let (read, fresh) = match host.text.get(&key) {
        Some(kept) => match core
            .host_attachment_current(chat, message, index, &kept.stamp)
            .await
        {
            Ok(()) => (kept, false),
            Err(error) => {
                host.forget_text();
                return ResultPage::error(error);
            }
        },
        None => match core.host_attachment_text(chat, message, index).await {
            Ok(read) => (Arc::new(read), true),
            Err(error) => {
                host.forget_text();
                return ResultPage::error(error);
            }
        },
    };
    let offset = window.offset;
    let allowed = offset == 0
        || read.text.page_starts.iter().any(|(_, at)| *at == offset)
        || host.text.issued(&key, offset);
    let projected = if allowed {
        wrap::attachment_text((chat, message), &read, offset, window.max)
    } else {
        Err(HostWindowError::Offset)
    };
    let issued = projected.as_ref().ok().and_then(|(_, next)| *next);
    if let Some(next) = issued {
        host.text.issue(&key, next);
    }
    // Only a fresh read starts the retention clock; a hit never extends it.
    if fresh && read.text.state == HostTextState::Text {
        host.text.keep(key, read);
    }
    match projected {
        Ok((value, _)) => ResultPage::ok(value, "ok"),
        Err(HostWindowError::Offset) => ResultPage::invalid_params(),
        // The grapheme at the offset alone needs a larger window: never
        // split, never sent past `max_bytes`.
        Err(HostWindowError::TooLarge { needed }) => {
            ResultPage::error(HostError::TooLarge { max: None })
                .with_error_field("needed_bytes", json!(needed))
        }
    }
}
