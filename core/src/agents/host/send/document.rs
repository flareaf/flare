//! An agent's long form, on the path a person's composer takes: the same
//! cut decides text or long form, and a long form is its excerpt as a v1
//! caption over the cleaned source as one `text/markdown` file, held whole
//! for the sponsor's review like any file an agent sends
//! (ARCHITECTURE.md §6; docs/guidelines/agents.md A1, A12;
//! docs/guidelines/envelopes.md E10; docs/guidelines/text.md T2, T5, T6).

use super::super::{HostFileInput, HostSend, HostSource};
use super::queue::Route;
use crate::agent_card::Role;
use crate::content::DocumentMeta;
use crate::document::MARKDOWN;
use crate::document::long_form::{Refusal, prepare};
use crate::engine::Core;
use crate::text::format::TextFormat;

/// What sending a document came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostDocumentSend {
    /// It fits one message: sent as format v1 text.
    Text(HostSend),
    /// Sent as a long form: an excerpt over its whole source.
    LongForm(HostSend),
    /// Nothing but whitespace or hidden characters.
    Empty,
    /// Over the long-form limit once cleaned, or more pages than a reader
    /// opens.
    TooLong,
    /// No opening fits the excerpt without cutting a word or a code span.
    NoExcerpt,
}

impl Core {
    /// Before opening a host path, prove at least one document route can
    /// send. Both routes need SendFiles; without media, only text remains
    /// and therefore Send is also required. The eventual send rechecks.
    pub async fn host_document_preflight(&self, chat: &str) -> Result<(), HostSend> {
        match self.host_file_preflight(chat, None).await {
            Err(HostSend::NoMedia) => self
                .with_session(|session| {
                    Ok(super::queue::target(session, chat, Role::Send).map(|_| ()))
                })
                .await
                .map_err(|_| HostSend::Failed(super::super::HostError::Unavailable))?
                .map_err(HostSend::Failed),
            other => other,
        }
    }

    /// Sends `markdown` into `chat` as a person's composer would: as format
    /// v1 text when it fits one message once cleaned, else as a long form,
    /// whose excerpt, name and file are the ones `long_form::prepare` gives
    /// any sender. Either way the live room must grant send_files, and the
    /// text route send too, checked under the lock that queues or holds it;
    /// text needs no media. `consumer` hears how a held document ends.
    pub async fn host_document_send(
        &self,
        chat: &str,
        markdown: &str,
        reply_to: Option<&str>,
        consumer: &str,
    ) -> HostDocumentSend {
        let form = match prepare(markdown) {
            Ok(form) => form,
            Err(Refusal::NotLong) => {
                let route = Route {
                    also: Some(Role::SendFiles),
                    consumer: Some(consumer),
                };
                let format = Some(TextFormat::V1);
                return HostDocumentSend::Text(
                    self.host_text(chat, markdown, reply_to, format, &route)
                        .await,
                );
            }
            Err(Refusal::Empty) => return HostDocumentSend::Empty,
            Err(Refusal::TooLong { .. }) => return HostDocumentSend::TooLong,
            Err(Refusal::NoExcerpt) => return HostDocumentSend::NoExcerpt,
        };
        let input = HostFileInput {
            source: HostSource::Bytes(form.source.into_bytes()),
            name: form.name,
            media_type: MARKDOWN.to_owned(),
            caption: Some(form.excerpt),
            text_format: Some(TextFormat::V1),
            document: Some(DocumentMeta {
                long_form: true,
                ..DocumentMeta::default()
            }),
            consumer: consumer.to_owned(),
            reply_to: reply_to.map(str::to_owned),
        };
        HostDocumentSend::LongForm(self.host_file_send(chat, input).await)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use crate::agents::held_preview::FileDraft;
    use crate::document::MARKDOWN;
    use crate::document::long_form::prepare;

    #[test]
    fn a_long_title_keeps_its_markdown_name_when_staged() {
        let mut text = format!("# {}\n\n", "Quarterly plan ".repeat(6));
        text.push_str(&"A line of the plan.\n".repeat(600));
        let form = prepare(&text).unwrap();
        assert!(form.name.ends_with(".md") && form.name.chars().count() > 64);
        let size = form.source.len() as u64;
        let staged = FileDraft::new(&form.name, MARKDOWN, size, Some(&form.excerpt)).unwrap();
        assert_eq!(staged.name, form.name);
        assert_eq!(staged.caption.as_deref(), Some(form.excerpt.as_str()));
    }
}
