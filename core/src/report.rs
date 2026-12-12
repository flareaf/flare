//! Report a contact (decision 37; RFC 2142 and RFC 6068; docs/guidelines/app.md
//! F2–F4, F6; docs/guidelines/envelopes.md E2–E3). No report goes to the cell.

use std::sync::Arc;

use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use rusqlite::Connection;

use crate::clock::{format_rfc3339, unix_millis};
use crate::codec::b64url;
use crate::engine::Core;
use crate::net::handles::valid_handle;
use crate::outcome::{ChatKind, ContactChange, Report, ReportDraft};
use crate::store::{StoreError, chats, contacts, messages};

const PAGE: u32 = 50;
const MAX_MESSAGES: usize = 10;
const MAX_ID_BYTES: usize = 128;
const MAX_TEXT_CHARS: usize = 500;
const MAX_URL_BYTES: usize = 8_000;
const UNRESERVED: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

impl Core {
    /// Reuse the contact block flow (reach revocation and own-group sync)
    /// before reading any report text or handing a draft to the native shell.
    pub async fn report(&self, contact_id: &str, message_ids: &[String]) -> Report {
        // A block can await the cell. Do not disclose from a replacement
        // session if account removal or a server switch wins that race.
        let Ok(net) = self
            .with_session(|session| Ok(Arc::clone(&session.net)))
            .await
        else {
            return Report::Failed;
        };
        match self.block_contact(contact_id).await {
            ContactChange::Done => {}
            ContactChange::NotFound => return Report::NotFound,
            _ => return Report::Failed,
        }
        if message_ids.len() > MAX_MESSAGES
            || message_ids
                .iter()
                .any(|id| id.is_empty() || id.len() > MAX_ID_BYTES)
        {
            return Report::Failed;
        }
        self.with_session(|session| {
            if !Arc::ptr_eq(&net, &session.net) {
                return Ok(Report::Failed);
            }
            let conn = session.store.conn();
            let account = session.account()?;
            let Some(contact) = contacts::row_by_id(conn, contact_id)? else {
                return Ok(Report::NotFound);
            };
            if session.agent.is_some() || contact.identity == session.identity || !contact.blocked {
                return Ok(Report::Failed);
            }
            let server = account.server.as_deref().unwrap_or(&account.cell_host);
            let Some(address) = abuse_address(server) else {
                return Ok(Report::UnsupportedTarget);
            };
            let binding = contacts::handles::by_identity(conn, &contact.identity)?;
            let handle = binding
                .as_ref()
                .and_then(|binding| binding.handle.as_deref())
                .filter(|handle| valid_handle(handle));
            let evidence = selected(conn, &contact, message_ids, unix_millis())?;
            Ok(Report::Ready(draft(
                address,
                handle,
                &contact.identity,
                &evidence,
            )))
        })
        .await
        .unwrap_or(Report::Failed)
    }
}

/// Accept only a bare, qualified DNS mail domain, never a URL or authority.
/// Reject known local/special-use names without looking them up.
fn abuse_address(server: &str) -> Option<String> {
    let (prefix, suffix) = server.rsplit_once('.')?;
    if server.len() > 253
        || !suffix
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        || [
            "localhost",
            "localdomain",
            "local",
            "internal",
            "intranet",
            "lan",
            "home",
            "corp",
            "onion",
            "test",
            "example",
            "invalid",
            "arpa",
            "alt",
        ]
        .iter()
        .any(|reserved| suffix.eq_ignore_ascii_case(reserved))
        || !prefix.split('.').chain([suffix]).all(dns_label)
    {
        return None;
    }
    Some(format!("abuse@{server}"))
}

fn dns_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 63
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
}

fn selected(
    conn: &Connection,
    contact: &contacts::ContactRow,
    ids: &[String],
    now: u64,
) -> Result<Vec<messages::Stored>, StoreError> {
    let Some(id) = contact.chat_id.as_deref().filter(|_| !ids.is_empty()) else {
        return Ok(Vec::new());
    };
    let Some(chat) = chats::by_id(conn, id)? else {
        return Ok(Vec::new());
    };
    if chat.kind != ChatKind::Person
        || chat.internal
        || chat.group_id.is_none()
        || chat.peer_identity.as_deref() != Some(contact.identity.as_slice())
    {
        return Ok(Vec::new());
    }
    let (mut page, _) = messages::page(conn, id, None, PAGE)?;
    page.retain(|row| eligible(row, &contact.identity, ids, now));
    if !page.is_empty() {
        let mut ask =
            conn.prepare_cached("SELECT 1 FROM asks WHERE chat_id = ?1 AND message_id = ?2")?;
        let mut index = 0;
        while index < page.len() {
            if ask.exists((id, &page[index].message.id))? {
                page.remove(index);
            } else {
                index += 1;
            }
        }
    }
    Ok(page)
}

fn eligible(row: &messages::Stored, peer: &[u8; 32], ids: &[String], now: u64) -> bool {
    let message = &row.message;
    !message.mine
        && message.sender.as_ref() == Some(peer)
        && !message.retracted
        && !message.forwarded
        && message.system.is_none()
        && !row.has_card
        && !row.has_attachments
        && message.expires_at.is_none_or(|expires| expires > now)
        && !message.text.trim().is_empty()
        && ids.contains(&message.id)
}

fn draft(
    address: String,
    handle: Option<&str>,
    peer: &[u8; 32],
    evidence: &[messages::Stored],
) -> ReportDraft {
    let subject = handle.map_or_else(
        || "Report: a Flare account".to_owned(),
        |handle| format!("Report: @{handle}"),
    );
    let mut url = format!("mailto:{address}?subject=");
    encode_into(&mut url, &subject);
    url.push_str("&body=");
    if let Some(handle) = handle {
        encode_into(&mut url, &format!("Reported account: @{handle}\r\n"));
    }
    encode_into(&mut url, &format!("Account key: {}\r\n", b64url(peer)));
    encode_into(
        &mut url,
        "Reported in the Flare app. These messages were chosen by the reporter:",
    );
    for row in evidence {
        let Some(at) = format_rfc3339(row.message.at / 1_000) else {
            continue;
        };
        let start = url.len();
        encode_into(&mut url, &format!("\r\n[{at}] "));
        // One line per message: body controls cannot impersonate a new report line.
        let text: String = row
            .message
            .text
            .chars()
            .take(MAX_TEXT_CHARS)
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        encode_into(&mut url, &text);
        if url.len() >= MAX_URL_BYTES {
            url.truncate(start);
            break;
        }
    }
    ReportDraft::new(address, url)
}

fn encode_into(url: &mut String, value: &str) {
    url.extend(utf8_percent_encode(value, UNRESERVED));
}

#[cfg(test)]
mod tests;
