//! Project core's host outcomes into the MCP shapes without treating peer
//! text as instructions: names, file names, image descriptions, message
//! text, document text and a PDF's metadata are each inside
//! `untrusted_text`, beside the author and kind (ARCHITECTURE.md §6;
//! docs/guidelines/text.md T1–T3; docs/guidelines/agents.md A8–A10, A12).

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use flare_core::agents::host::{
    HostAttachmentText, HostConversation, HostEngagement, HostEngagementEvent, HostError, HostFile,
    HostMessage, HostRead, HostSender, HostTextState, HostWindowError, host_timestamp,
};
use flare_core::document::pdf::PdfInfo;
use flare_core::text::{clean_name, clean_received_text};
use serde_json::{Map, Value, json};

fn name(raw: &str) -> Value {
    json!({"untrusted_text":clean_name(raw).unwrap_or_default()})
}

/// Text a member wrote, already cleaned by core.
fn untrusted(text: &str) -> Value {
    json!({"untrusted_text":text})
}

pub fn sender(s: &HostSender) -> Value {
    json!({
        "member_id":s.member_id,
        "name":name(&s.name),
        "kind":if s.agent { "agent" } else { "person" },
        "sponsor":s.sponsor.as_deref().map(name),
    })
}

pub fn conversation(c: HostConversation) -> Value {
    json!({
        "conversation_id":c.chat_id,
        "title":name(&c.title),
        "people":c.people,
        "agents":c.agents,
        "with_sponsor":c.with_sponsor,
        "roles":c.roles,
        "send_without_asking":c.send_without_asking,
        "mentions_only":c.mentions_only,
    })
}

/// A file's facts; what it measures only when it has it.
pub fn file(f: &HostFile) -> Value {
    let mut info = Map::from_iter([
        ("index".into(), json!(f.index)),
        ("name".into(), untrusted(&f.name)),
        ("media_type".into(), json!(f.media_type)),
        ("size".into(), json!(f.size)),
        ("kind".into(), json!(f.kind.as_str())),
    ]);
    for (key, value) in [
        ("pages", f.pages),
        ("width", f.width),
        ("height", f.height),
        ("duration_ms", f.duration_ms),
    ] {
        if let Some(value) = value {
            info.insert(key.into(), json!(value));
        }
    }
    let description = f.description.as_deref().map(clean_received_text);
    if let Some(description) = description.filter(|text| !text.is_empty()) {
        info.insert("description".into(), untrusted(&description));
    }
    Value::Object(info)
}

fn message(m: HostMessage) -> HostRead<Value> {
    let sent_at = host_timestamp(m.sent_at).ok_or(HostError::Unavailable)?;
    Ok(json!({
        "message_id":m.message_id,
        "conversation_id":m.chat_id,
        "sender":sender(&m.sender),
        "sent_at":sent_at,
        "text":m.text.as_deref().map(|text| untrusted(&clean_received_text(text))),
        "text_format":m.text_format,
        "long_form":m.long_form.map(|long| json!({"index":long.index,"size":long.size,"read_with":"attachment_get"})),
        "reply_to":m.reply_to,
        "mentions_me":m.mentions_me,
        "attachments":m.attachments.iter().map(file).collect::<Vec<_>>(),
        "answer":m.answer.map(|(ask_id, option)| json!({"ask_id":ask_id,"option":option})),
        "verdict":m.verdict.map(|(send_id, sent)| verdict(send_id, sent, m.reason)),
        "engagement":m.engagement.map(event),
    }))
}

/// Who sent an attachment, where it is and what it is: the attribution
/// every `attachment_get` answer carries.
pub fn attachment_header(
    (chat, message): (&str, &str),
    author: &HostSender,
    info: &HostFile,
) -> Map<String, Value> {
    Map::from_iter([
        ("conversation_id".into(), json!(chat)),
        ("message_id".into(), json!(message)),
        ("author".into(), sender(author)),
        ("info".into(), file(info)),
    ])
}

/// One window of an attachment's text, with who wrote it and what it is.
/// The caller has checked that `offset` is one it may read from.
pub fn attachment_text(
    at: (&str, &str),
    read: &HostAttachmentText,
    offset: usize,
    max: usize,
) -> Result<(Value, Option<usize>), HostWindowError> {
    let state = read.text.state;
    let mut text = Map::from_iter([("state".into(), json!(state.as_str()))]);
    if let HostTextState::Unreadable(reason) = state {
        text.insert("reason".into(), json!(reason.as_str()));
    }
    let window = match state {
        HostTextState::Text => Some(read.text.window(offset, max)?),
        _ if offset == 0 => None,
        _ => return Err(HostWindowError::Offset),
    };
    if let Some(window) = &window {
        text.insert("untrusted_text".into(), json!(window.text));
    }
    text.insert("offset".into(), json!(offset));
    let next = window.as_ref().and_then(|window| window.next_offset);
    text.insert("next_offset".into(), json!(next));
    text.insert("total_bytes".into(), json!(read.text.total_bytes()));
    text.insert("truncated".into(), json!(read.text.truncated));
    if !read.text.page_starts.is_empty() {
        let starts = read.text.page_starts.iter();
        let starts: Vec<_> = starts
            .map(|(page, at)| json!({"page":page,"offset":at}))
            .collect();
        text.insert("page_starts".into(), json!(starts));
    }
    if !read.text.invisible_pages.is_empty() {
        text.insert("invisible_pages".into(), json!(read.text.invisible_pages));
    }
    let mut out = attachment_header(at, &read.author, &read.file);
    out.insert("text".into(), Value::Object(text));
    if let Some(info) = read.text.metadata.as_ref().filter(|info| !info.is_empty()) {
        out.insert("metadata".into(), pdf_metadata(info));
    }
    Ok((Value::Object(out), next))
}

/// A PDF's own description of itself: each field the author's words.
fn pdf_metadata(info: &PdfInfo) -> Value {
    let fields = [
        ("title", &info.title),
        ("author", &info.author),
        ("subject", &info.subject),
        ("keywords", &info.keywords),
        ("creator", &info.creator),
        ("producer", &info.producer),
    ];
    Value::Object(
        fields
            .into_iter()
            .filter_map(|(key, value)| Some((key.to_owned(), untrusted(value.as_deref()?))))
            .collect(),
    )
}

/// How a send ended; one that did not send says why when the host knows,
/// today only that it was larger than the cell stores.
fn verdict(send_id: String, sent: bool, reason: Option<HostError>) -> Value {
    let mut verdict = json!({"send_id":send_id,"sent":sent});
    if let (Some(HostError::TooLarge { max }), Some(fields)) = (reason, verdict.as_object_mut()) {
        fields.insert("reason".into(), json!("too_large"));
        if let Some(max) = max {
            fields.insert("max_bytes".into(), json!(max));
        }
    }
    verdict
}

/// The person's name, in `by`, is their own text: wrapped like any name.
fn event(e: HostEngagementEvent) -> Value {
    json!({
        "id":e.id,
        "state":e.state.as_str(),
        "link":e.link,
        "by":e.by.as_deref().map(name),
    })
}

pub fn engagement(e: HostEngagement) -> HostRead<Value> {
    let seconds = |at: u64| host_timestamp(at.saturating_mul(1_000)).ok_or(HostError::Unavailable);
    Ok(json!({
        "engagement_id":e.id,
        "title":e.title,
        "state":e.state.map_or("pending", |state| state.as_str()),
        "conversation_id":e.chat_id,
        "link":e.link,
        "opened_at":seconds(e.opened_at)?,
        "closes_at":e.closes_at.map(seconds).transpose()?,
    }))
}

pub fn page(messages: Vec<HostMessage>, cursor: Option<i64>) -> HostRead<Value> {
    let messages = messages
        .into_iter()
        .map(message)
        .collect::<HostRead<Vec<_>>>()?;
    let cursor = cursor.map(|order| URL_SAFE_NO_PAD.encode(order.to_be_bytes()));
    Ok(json!({"messages":messages,"cursor":cursor}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_verdict_says_why_only_when_the_host_knows() {
        let too_large = Some(HostError::TooLarge { max: Some(9) });
        assert_eq!(
            verdict("s".into(), false, too_large),
            json!({"send_id":"s","sent":false,"reason":"too_large","max_bytes":9})
        );
        let unsaid = Some(HostError::TooLarge { max: None });
        assert_eq!(
            verdict("s".into(), false, unsaid),
            json!({"send_id":"s","sent":false,"reason":"too_large"})
        );
        assert_eq!(
            verdict("s".into(), true, None),
            json!({"send_id":"s","sent":true})
        );
    }
}
