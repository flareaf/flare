//! A room as its host reads it: the messages since its join, the answers
//! to its asks and the sponsor's verdicts, each with its author resolved
//! (ARCHITECTURE.md §6; docs/guidelines/agents.md A1, A4, A12;
//! docs/guidelines/text.md T1–T3, T5; docs/guidelines/envelopes.md E10).

use std::collections::{HashMap, hash_map::Entry};

use rusqlite::Connection;

use super::super::{
    HostError, HostFile, HostKind, HostLongForm, HostMessage, HostRead, HostSender,
};
use super::unavailable;
use crate::contacts::member_id;
use crate::store::{
    agent_cards, attachments, chats,
    host_activity::{self, MessageFilter},
    host_settings,
};
use crate::text::{clean_name, clean_received_text};

pub(super) struct Room<'a> {
    conn: &'a Connection,
    chat_id: &'a str,
    me: [u8; 32],
    joined_after: i64,
    mentions_only: bool,
    senders: HashMap<[u8; 32], Option<HostSender>>,
}

impl<'a> Room<'a> {
    pub(super) fn new(conn: &'a Connection, chat: &'a chats::Chat, me: [u8; 32]) -> HostRead<Self> {
        let joined_after = host_activity::joined_after(conn, &chat.id).map_err(unavailable)?;
        let setting = host_settings::get(conn, &chat.mls_group_id).map_err(unavailable)?;
        Ok(Self {
            conn,
            chat_id: &chat.id,
            me,
            joined_after,
            mentions_only: setting.mentions_only,
            senders: HashMap::new(),
        })
    }

    fn sender(&mut self, key: [u8; 32]) -> HostRead<Option<HostSender>> {
        let sender = match self.senders.entry(key) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(sender(self.conn, self.chat_id, &key)?),
        };
        Ok(sender.as_ref().map(|sender| HostSender {
            member_id: sender.member_id.clone(),
            name: sender.name.clone(),
            agent: sender.agent,
            sponsor: sender.sponsor.clone(),
        }))
    }

    pub(super) fn messages(
        &mut self,
        since: i64,
        limit: Option<u32>,
        agents_answer_people_only: bool,
    ) -> HostRead<Vec<HostMessage>> {
        let messages = host_activity::messages(
            self.conn,
            self.chat_id,
            &self.me,
            self.joined_after,
            since,
            MessageFilter {
                limit,
                mentions_only: self.mentions_only,
                agents_answer_people_only,
            },
        )
        .map_err(unavailable)?;
        let mut output = Vec::with_capacity(messages.len());
        for row in messages {
            let Some(sender) = self.sender(row.sender)? else {
                continue;
            };
            let mut attachments =
                attachments::files(self.conn, self.chat_id, &row.id).map_err(unavailable)?;
            let text = clean_received_text(&row.text);
            let long_form = long_form(&mut attachments, row.text_format, &text);
            output.push(HostMessage {
                message_id: row.id,
                chat_id: self.chat_id.to_owned(),
                sender,
                sent_at: row.at,
                text: (!text.is_empty()).then_some(text),
                reply_to: row.reply_to,
                mentions_me: row.mentions_me,
                attachments,
                answer: None,
                verdict: None,
                engagement: None,
                reason: None,
                text_format: row.text_format,
                long_form,
                order: row.order,
            });
        }
        Ok(output)
    }

    pub(super) fn answers(&mut self, since: i64) -> HostRead<Vec<HostMessage>> {
        let answers =
            host_activity::answers(self.conn, self.chat_id, &self.me, self.joined_after, since)
                .map_err(unavailable)?;
        let mut output = Vec::with_capacity(answers.len());
        for row in answers {
            let Some(sender) = self
                .sender(row.sender)?
                .filter(|sender| sender.agent == row.from_agent)
            else {
                continue;
            };
            output.push(HostMessage {
                message_id: row.id,
                chat_id: self.chat_id.to_owned(),
                sender,
                sent_at: row.at,
                text: None,
                reply_to: None,
                mentions_me: false,
                attachments: Vec::new(),
                answer: Some((row.ask_id, row.option)),
                verdict: None,
                engagement: None,
                reason: None,
                text_format: None,
                long_form: None,
                order: row.seq,
            });
        }
        Ok(output)
    }

    pub(super) fn verdicts(
        &mut self,
        since: i64,
        sponsor: &[u8; 32],
    ) -> HostRead<Vec<HostMessage>> {
        let verdicts =
            host_activity::verdicts(self.conn, self.chat_id, since).map_err(unavailable)?;
        let mut output = Vec::with_capacity(verdicts.len());
        for row in verdicts {
            if row.sender != *sponsor {
                continue;
            }
            let Some(sender) = self.sender(row.sender)?.filter(|sender| !sender.agent) else {
                continue;
            };
            output.push(HostMessage {
                message_id: row.id,
                chat_id: self.chat_id.to_owned(),
                sender,
                sent_at: row.at,
                text: None,
                reply_to: None,
                mentions_me: false,
                attachments: Vec::new(),
                answer: None,
                verdict: Some((row.send_id, row.sent)),
                engagement: None,
                reason: None,
                text_format: None,
                long_form: None,
                order: row.seq,
            });
        }
        Ok(output)
    }
}

/// A long form as its sender claimed it (E10): one claimed `text/markdown`
/// file, no larger than a long form may be (T6), under a format-1 caption
/// that is not empty. A claim on any other reads as an ordinary markdown
/// file.
fn long_form(files: &mut [HostFile], format: Option<u8>, text: &str) -> Option<HostLongForm> {
    let whole = files.len() == 1 && format == Some(1) && !text.is_empty();
    let fits = |file: &HostFile| file.size <= crate::document::LONG_FORM_MAX_BYTES as u64;
    let mut found = None;
    for file in files
        .iter_mut()
        .filter(|file| file.kind == HostKind::LongForm)
    {
        if whole && fits(file) {
            found = Some(HostLongForm {
                index: file.index,
                size: file.size,
            });
        } else {
            file.kind = HostKind::Markdown;
        }
    }
    found
}

/// The author of a row: a person or agent with its name cleaned (T1); none
/// for a key the room no longer lists.
pub(in crate::agents::host) fn sender(
    conn: &Connection,
    chat_id: &str,
    key: &[u8; 32],
) -> HostRead<Option<HostSender>> {
    let Some((name, agent)) = host_activity::member(conn, chat_id, key).map_err(unavailable)?
    else {
        return Ok(None);
    };
    let mut name = name.as_deref().and_then(clean_name);
    let mut sponsor = None;
    if agent && let Some(card) = agent_cards::get(conn, key).map_err(unavailable)? {
        name = Some(card.shown_label());
        let key = card.sponsor_key().map_err(|_| HostError::Unavailable)?;
        sponsor = host_activity::member(conn, chat_id, &key)
            .map_err(unavailable)?
            .and_then(|(name, agent)| if agent { None } else { name })
            .and_then(|name| clean_name(&name));
    }
    Ok(Some(HostSender {
        member_id: member_id(key),
        name: name.unwrap_or_else(|| if agent { "Agent" } else { "Member" }.to_owned()),
        agent,
        sponsor,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::LONG_FORM_MAX_BYTES;

    fn claimed(size: u64) -> HostFile {
        HostFile {
            index: 0,
            name: "Spec.md".into(),
            media_type: "text/markdown".into(),
            size,
            kind: HostKind::LongForm,
            pages: None,
            width: None,
            height: None,
            duration_ms: None,
            description: None,
        }
    }

    #[test]
    fn a_claim_over_the_long_form_limit_is_ordinary_markdown() {
        let mut files = [claimed(LONG_FORM_MAX_BYTES as u64)];
        assert!(long_form(&mut files, Some(1), "Opening").is_some());
        assert_eq!(files[0].kind, HostKind::LongForm);
        let mut files = [claimed(LONG_FORM_MAX_BYTES as u64 + 1)];
        assert!(long_form(&mut files, Some(1), "Opening").is_none());
        assert_eq!(files[0].kind, HostKind::Markdown);
        let mut files = [claimed(10)];
        assert!(long_form(&mut files, None, "Opening").is_none());
        assert_eq!(files[0].kind, HostKind::Markdown);
    }
}
