//! The reader's commands over a cached DOCX: its pages, contents and
//! notices, one page with its checked links, find, Copy all, a link read
//! again before it opens, and an embedded picture's verified bytes
//! (docs/guidelines/text.md T4, T6, T7; docs/guidelines/envelopes.md
//! E1–E3, E10; docs/guidelines/delivery.md D11–D13; docs/guidelines/app.md
//! F2).
//!
//! Each reads the digest-verified cache through `media_source_in`, parses
//! it off the session lock and off the async runtime within two seconds,
//! then checks the copy's stamp again. The parsed document is never kept
//! or written: every call parses again, so expiry, erasure or a replaced
//! copy voids the next one.

use zeroize::Zeroizing;

use super::docx::{self, Docx, DocxError, DocxImage};
use super::outcome::Refused;
use super::pdf_open::Held;
use super::{DocumentCopy, DocumentFind, DocumentOpen, DocumentPage, FindHit, Kind, pages};
use crate::Core;
use crate::media::MediaSource;
use crate::outcome::{ChatLink, TextMode};
use crate::text::links::{DocumentLocus, LinkTarget, TextLink, web_address};

/// Why a DOCX was not read: the place, or the file itself.
enum Why {
    Place(Refused),
    File(DocxError),
}

/// The file name without its Word extension, else "Document".
fn title_of(name: Option<&str>) -> String {
    let Some(name) = name else {
        return "Document".to_owned();
    };
    let lower = name.to_ascii_lowercase();
    [".docx", ".dotx", ".docm"]
        .iter()
        .find_map(|ext| lower.strip_suffix(ext))
        .filter(|stem| !stem.is_empty())
        .map_or_else(|| name.to_owned(), |stem| name[..stem.len()].to_owned())
}

impl Core {
    async fn parsed(&self, ids: (&str, &str, u32)) -> Result<(Docx, Held), Why> {
        match self
            .read_held(Kind::Docx, ids, docx::open::<MediaSource>)
            .await
        {
            Ok(Some((Ok(docx), held))) => Ok((docx, held)),
            Ok(Some((Err(error), _))) => Err(Why::File(error)),
            Ok(None) => Err(Why::Place(Refused::Unreadable)),
            Err(refused) => Err(Why::Place(refused)),
        }
    }

    /// `document_open` for a DOCX: its title, pages, contents and notices.
    pub(crate) async fn docx_open(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
    ) -> DocumentOpen {
        match self.parsed((chat_id, message_id, index)).await {
            Ok((docx, _)) if docx.pages.is_empty() => DocumentOpen::Unreadable,
            Ok((docx, held)) => DocumentOpen::Ok {
                kind: Kind::Docx,
                title: docx.title.unwrap_or_else(|| title_of(held.name.as_deref())),
                pages: docx.pages.len() as u32,
                outline: docx.outline,
                bytes: held.source.plain_len,
                notices: docx.notices,
            },
            Err(Why::Place(refused)) => refused.into(),
            Err(Why::File(DocxError::Malformed)) => DocumentOpen::Unreadable,
            Err(Why::File(DocxError::Encrypted)) => DocumentOpen::Protected,
            Err(Why::File(DocxError::TooLarge)) => DocumentOpen::TooLarge,
            Err(Why::File(DocxError::Timeout)) => DocumentOpen::Timeout,
        }
    }

    /// `document_page` for a DOCX: the page's text, blocks and links.
    pub(crate) async fn docx_page(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
        page: u32,
    ) -> DocumentPage {
        let (docx, held) = match self.parsed((chat_id, message_id, index)).await {
            Ok(read) => read,
            Err(Why::Place(refused)) => return refused.into(),
            Err(Why::File(DocxError::TooLarge)) => return DocumentPage::TooLarge,
            Err(Why::File(_)) => return DocumentPage::Unreadable,
        };
        let Some(chosen) = docx.pages.into_iter().nth(page as usize) else {
            return DocumentPage::NotFound;
        };
        let revision = pages::revision(held.source.stamp(), index, page, &chosen.text);
        let links = chosen
            .links
            .into_iter()
            .enumerate()
            .map(|(occurrence, link)| TextLink {
                start: link.start,
                end: link.end,
                host: link.host,
                target: LinkTarget {
                    chat_id: chat_id.to_owned(),
                    message_id: message_id.to_owned(),
                    revision: revision.clone(),
                    occurrence: occurrence as u32,
                    destination: link.destination,
                    document: Some(DocumentLocus {
                        index,
                        page,
                        annotation: None,
                    }),
                },
                area: None,
            })
            .collect();
        DocumentPage::Ok {
            text: chosen.text,
            text_mode: TextMode::V1,
            blocks: chosen.blocks,
            links,
        }
    }

    /// `document_find` for a DOCX, over its pages' own text.
    pub(crate) async fn docx_find(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
        query: &str,
    ) -> DocumentFind {
        let docx = match self.parsed((chat_id, message_id, index)).await {
            Ok((docx, _)) => docx,
            Err(Why::Place(refused)) => return refused.into(),
            Err(Why::File(DocxError::TooLarge)) => return DocumentFind::TooLarge,
            Err(Why::File(_)) => return DocumentFind::Unreadable,
        };
        let texts = docx.pages.iter().map(|page| page.text.as_str());
        let (hits, truncated) = super::find::find_texts(texts, query);
        DocumentFind::Ok {
            hits: hits
                .into_iter()
                .map(|hit| FindHit {
                    page: hit.page,
                    start: hit.start,
                    end: hit.end,
                })
                .collect(),
            truncated,
        }
    }

    /// Copy all for a DOCX: the pages as plain text.
    pub(crate) async fn docx_copy(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
    ) -> Result<Zeroizing<String>, DocumentCopy> {
        match self.parsed((chat_id, message_id, index)).await {
            Ok((docx, _)) => Ok(Zeroizing::new(docx::plain(&docx).0)),
            Err(Why::Place(refused)) => Err(refused.into()),
            Err(Why::File(DocxError::TooLarge)) => Err(DocumentCopy::TooLarge),
            Err(Why::File(_)) => Err(DocumentCopy::Unreadable),
        }
    }

    /// A DOCX page's link, read again from the verified file: the same copy
    /// and page, and the same address at the same place among the page's
    /// links (T4, T6, T7); `None` for any other file.
    pub(crate) async fn docx_link(
        &self,
        target: &LinkTarget,
        locus: DocumentLocus,
    ) -> Option<ChatLink> {
        let ids = (
            target.chat_id.as_str(),
            target.message_id.as_str(),
            locus.index,
        );
        let (docx, held) = match self.parsed(ids).await {
            Ok(read) => read,
            Err(Why::Place(Refused::Unreadable)) => return None,
            Err(Why::Place(Refused::Failed)) => return Some(ChatLink::Failed),
            Err(Why::Place(_)) => return Some(ChatLink::NotFound),
            Err(Why::File(_)) => return Some(ChatLink::Stale),
        };
        let Some(page) = docx.pages.get(locus.page as usize) else {
            return Some(ChatLink::Stale);
        };
        let revision = pages::revision(held.source.stamp(), locus.index, locus.page, &page.text);
        if revision != target.revision || locus.annotation.is_some() {
            return Some(ChatLink::Stale);
        }
        Some(
            page.links
                .get(target.occurrence as usize)
                .filter(|link| link.destination == target.destination)
                .and_then(|link| web_address(&link.destination).map(|(url, _)| (link, url)))
                .map_or(ChatLink::Stale, |(link, url)| ChatLink::Current {
                    destination: link.destination.clone(),
                    open: url.as_str().to_owned(),
                }),
        )
    }

    /// An embedded picture of a cached DOCX, for the reader: the part's
    /// verified bytes and its sniffed type, read from the same copy the
    /// page was; `None` when there is no such picture to show.
    pub async fn document_image(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
        image: u32,
    ) -> Option<DocxImage> {
        let read = self
            .read_held(Kind::Docx, (chat_id, message_id, index), move |source| {
                docx::image(source, image)
            })
            .await;
        match read {
            Ok(Some((Ok(Some(image)), _))) => Some(image),
            _ => None,
        }
    }
}
