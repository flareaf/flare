//! The reader's commands over a cached PDF: its facts before PDF.js opens
//! it, a page's checked web links each bound to its annotation, and that
//! annotation checked again before it opens (docs/guidelines/envelopes.md
//! E2, E10; docs/guidelines/text.md T4, T6; docs/guidelines/app.md F2).
//!
//! Each reads the digest-verified cache through `media_source_in`, runs the
//! bounded reader off the session lock and off the async runtime, then
//! checks the copy's stamp again. Nothing it reads is kept.

use super::outcome::Refused;
use super::pdf::{self, PdfError, PdfFacts};
use super::{DocumentOpen, DocumentPage, Kind, LinkArea, pages};
use crate::Core;
use crate::clock::unix_millis;
use crate::media::MediaSource;
use crate::outcome::{AttachmentState, ChatLink};
use crate::session::Session;
use crate::store::attachments::incoming;
use crate::text::links::{DocumentLocus, LinkTarget, TextLink, web_address};

/// A cached PDF or DOCX held for one read.
pub(super) struct Held {
    pub(super) source: MediaSource,
    pub(super) name: Option<String>,
}

impl Core {
    /// The cached file of `kind` at this place, `None` for any other file.
    fn held_in(
        &self,
        session: &Session,
        (chat_id, message_id, index): (&str, &str, u32),
        kind: Kind,
    ) -> Result<Option<Held>, Refused> {
        if !self.media_known() {
            return Err(Refused::MediaOff);
        }
        if session.agent.is_some() {
            return Err(Refused::NotFound);
        }
        let file = incoming::get(
            session.store.conn(),
            chat_id,
            message_id,
            index,
            unix_millis(),
        )
        .map_err(|_| Refused::Failed)?
        .ok_or(Refused::NotFound)?;
        if Kind::of(&file.meta.media_type) != Some(kind) {
            return Ok(None);
        }
        match file.state {
            AttachmentState::Cached => {}
            AttachmentState::Gone => return Err(Refused::NotFound),
            _ => return Err(Refused::NotCached),
        }
        let source = self
            .media_source_in(session, chat_id, message_id, index)
            .map_err(|_| Refused::Failed)?
            .ok_or(Refused::NotCached)?;
        Ok(Some(Held {
            source,
            name: file.meta.name,
        }))
    }

    /// The file of `kind` at this place, read by `read` off the lock and
    /// still the same copy afterwards; `Ok(None)` for any other file.
    pub(super) async fn read_held<T: Send + 'static>(
        &self,
        kind: Kind,
        (chat_id, message_id, index): (&str, &str, u32),
        read: impl FnOnce(&MediaSource) -> T + Send + 'static,
    ) -> Result<Option<(T, Held)>, Refused> {
        let held = self
            .with_session(|session| Ok(self.held_in(session, (chat_id, message_id, index), kind)))
            .await
            .unwrap_or(Err(Refused::Failed))?;
        let Some(held) = held else {
            return Ok(None);
        };
        let (answer, held) = tokio::task::spawn_blocking(move || (read(&held.source), held))
            .await
            .map_err(|_| Refused::Failed)?;
        let stamp = held.source.stamp().to_owned();
        let current = self
            .with_session(|session| {
                self.media_source_current_in(session, chat_id, message_id, index, &stamp)
            })
            .await
            .unwrap_or(false);
        if !current {
            return Err(Refused::NotCached);
        }
        Ok(Some((answer, held)))
    }

    /// `document_open` for a PDF: its pages once it is known to be safe to
    /// draw; `None` for any other file.
    pub(crate) async fn pdf_open(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
    ) -> Option<DocumentOpen> {
        let read = self
            .read_held(
                Kind::Pdf,
                (chat_id, message_id, index),
                pdf::inspect::<MediaSource>,
            )
            .await;
        let (facts, held) = match read {
            Ok(Some(read)) => read,
            Ok(None) => return None,
            Err(refused) => return Some(refused.into()),
        };
        Some(match facts {
            Ok(PdfFacts {
                protected: false,
                pages,
            }) => DocumentOpen::Ok {
                kind: Kind::Pdf,
                title: held
                    .name
                    .as_deref()
                    .map(|name| {
                        let lower = name.to_ascii_lowercase();
                        match lower.strip_suffix(".pdf") {
                            Some(stem) if !stem.is_empty() => name[..stem.len()].to_owned(),
                            _ => name.to_owned(),
                        }
                    })
                    .unwrap_or_else(|| "Document".to_owned()),
                pages,
                outline: Vec::new(),
                bytes: held.source.plain_len,
                notices: Vec::new(),
            },
            Ok(_) | Err(PdfError::Encrypted) => DocumentOpen::Protected,
            Err(PdfError::Malformed) => DocumentOpen::Unreadable,
            Err(PdfError::TooLarge) => DocumentOpen::TooLarge,
            Err(PdfError::Timeout) => DocumentOpen::Timeout,
        })
    }

    /// `document_page` for a PDF: no text (PDF.js draws it) and the page's
    /// link annotations that are web addresses, each checked as text's
    /// links are and named by its annotation's place and renderer id;
    /// `None` for any other file.
    pub(crate) async fn pdf_page(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
        page: u32,
    ) -> Option<DocumentPage> {
        let read = self
            .read_held(
                Kind::Pdf,
                (chat_id, message_id, index),
                move |source| match pdf::inspect(source) {
                    Ok(facts) if facts.protected => Err(PdfError::Encrypted),
                    Ok(facts) if page >= facts.pages => Ok(None),
                    Ok(_) => pdf::page_links(source, page).map(Some),
                    Err(error) => Err(error),
                },
            )
            .await;
        let (found, held) = match read {
            Ok(Some(read)) => read,
            Ok(None) => return None,
            Err(refused) => return Some(refused.into()),
        };
        let found = match found {
            Ok(Some(found)) => found,
            Ok(None) => return Some(DocumentPage::NotFound),
            Err(PdfError::TooLarge) => return Some(DocumentPage::TooLarge),
            Err(_) => return Some(DocumentPage::Unreadable),
        };
        let revision = pages::revision(held.source.stamp(), index, page, "");
        let links = found
            .into_iter()
            .enumerate()
            .filter_map(|(occurrence, link)| {
                let (_, host) = web_address(&link.uri)?;
                Some(TextLink {
                    start: 0,
                    end: 0,
                    host,
                    area: Some(LinkArea {
                        id: link.renderer_id(),
                    }),
                    target: LinkTarget {
                        chat_id: chat_id.to_owned(),
                        message_id: message_id.to_owned(),
                        revision: revision.clone(),
                        occurrence: u32::try_from(occurrence).ok()?,
                        destination: link.uri,
                        document: Some(DocumentLocus {
                            index,
                            page,
                            annotation: Some(link.annotation),
                        }),
                    },
                })
            })
            .collect();
        Some(DocumentPage::Ok {
            text: String::new(),
            text_mode: crate::outcome::TextMode::Literal,
            blocks: Vec::new(),
            links,
        })
    }

    /// A PDF's link annotation, read again from the verified file: the
    /// same copy and page, the annotation at that place in `/Annots` still
    /// a `/URI` link to the same address, and a web address (T4, T6).
    pub(crate) async fn pdf_link(&self, target: &LinkTarget, locus: DocumentLocus) -> ChatLink {
        let page = locus.page;
        let read = self
            .read_held(
                Kind::Pdf,
                (&target.chat_id, &target.message_id, locus.index),
                move |source| pdf::page_links(source, page),
            )
            .await;
        let (found, held) = match read {
            Ok(Some(read)) => read,
            Ok(None) | Err(Refused::NotCached | Refused::NotFound | Refused::MediaOff) => {
                return ChatLink::NotFound;
            }
            Err(_) => return ChatLink::Failed,
        };
        if pages::revision(held.source.stamp(), locus.index, page, "") != target.revision {
            return ChatLink::Stale;
        }
        let Some(annotation) = locus.annotation else {
            return ChatLink::Stale;
        };
        found
            .ok()
            .and_then(|found| found.into_iter().find(|link| link.annotation == annotation))
            .map(|link| link.uri)
            .filter(|address| *address == target.destination)
            .and_then(|address| web_address(&address).map(|(url, _)| (address, url)))
            .map_or(ChatLink::Stale, |(destination, url)| ChatLink::Current {
                destination,
                open: url.as_str().to_owned(),
            })
    }
}
