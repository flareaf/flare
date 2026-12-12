//! The reader's commands over a cached document, and the long form's
//! check once its file is cached (docs/guidelines/envelopes.md E2, E3,
//! E10; docs/guidelines/text.md T4, T6; docs/guidelines/delivery.md
//! D11–D13; docs/guidelines/app.md F2, F6).
//!
//! A document is read only from its digest-verified cache, through
//! `media_source_in`, and its stamp is checked again after the read. The
//! bytes are held in zeroized memory for the one call and never kept: the
//! next call reads again, so expiry, erasure or a replaced copy voids it.

use rusqlite::{Connection, OptionalExtension, params};
use zeroize::Zeroizing;

use super::outcome::Refused;
use super::pages::{self, Page};
use super::{
    DocumentCopy, DocumentFind, DocumentOpen, DocumentPage, FindHit, Kind, LONG_FORM_MAX_BYTES,
    MAX_QUERY_CHARS, long_form,
};
use crate::Core;
use crate::blob::padme::sealed_len;
use crate::clock::unix_millis;
use crate::codec::b64url;
use crate::media::source::{MediaSource, MediaSourceFields};
use crate::outcome::{AttachmentState, ChatLink};
use crate::session::Session;
use crate::store::StoreError;
use crate::store::attachments::incoming::{self, File};
use crate::text::clean_text;
use crate::text::links::{DocumentLocus, LinkTarget, TextLink};

/// A document's cleaned source as one call holds it.
struct Opened {
    source: Zeroizing<String>,
    stamp: String,
    name: Option<String>,
    kind: Kind,
    bytes: u64,
}

impl Core {
    /// The document's kind, title, page count and contents.
    pub async fn document_open(&self, chat_id: &str, message_id: &str, index: u32) -> DocumentOpen {
        let (opened, pages) = match self.read_document(chat_id, message_id, index).await {
            Ok(read) => read,
            Err(Refused::Pdf) => {
                let open = self.pdf_open(chat_id, message_id, index).await;
                return open.unwrap_or(DocumentOpen::Unreadable);
            }
            Err(Refused::Docx) => return self.docx_open(chat_id, message_id, index).await,
            Err(refused) => return refused.into(),
        };
        let outline = pages::outline(&opened.source, &pages);
        let title = outline
            .first()
            .map(|entry| entry.text.clone())
            .or_else(|| {
                opened
                    .name
                    .as_deref()
                    .map(|name| name.strip_suffix(".md").unwrap_or(name).to_owned())
            })
            .unwrap_or_else(|| "Document".to_owned());
        DocumentOpen::Ok {
            kind: opened.kind,
            title,
            pages: pages.len() as u32,
            outline,
            bytes: opened.bytes,
            notices: Vec::new(),
        }
    }

    /// One page's text, blocks and checked links.
    pub async fn document_page(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
        page: u32,
    ) -> DocumentPage {
        let (opened, pages) = match self.read_document(chat_id, message_id, index).await {
            Ok(read) => read,
            Err(Refused::Pdf) => {
                let read = self.pdf_page(chat_id, message_id, index, page).await;
                return read.unwrap_or(DocumentPage::Unreadable);
            }
            Err(Refused::Docx) => return self.docx_page(chat_id, message_id, index, page).await,
            Err(refused) => return refused.into(),
        };
        let Some(chosen) = pages.get(page as usize) else {
            return DocumentPage::NotFound;
        };
        let projected = pages::project(&opened.source, chosen);
        let revision = pages::revision(&opened.stamp, index, page, projected.text);
        let locus = DocumentLocus {
            index,
            page,
            annotation: None,
        };
        let links = projected
            .links
            .into_iter()
            .map(|link| TextLink {
                start: link.utf16.start,
                end: link.utf16.end,
                host: link.host,
                target: LinkTarget {
                    chat_id: chat_id.to_owned(),
                    message_id: message_id.to_owned(),
                    revision: revision.clone(),
                    occurrence: link.index,
                    destination: link.destination.to_owned(),
                    document: Some(locus),
                },
                area: None,
            })
            .collect();
        DocumentPage::Ok {
            text: projected.text.to_owned(),
            text_mode: projected.mode,
            blocks: projected.blocks,
            links,
        }
    }

    /// Every case-folded hit of `query`, by page.
    pub async fn document_find(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
        query: &str,
    ) -> DocumentFind {
        let length = query.chars().count();
        if length == 0 || length > MAX_QUERY_CHARS || query.trim().is_empty() {
            return DocumentFind::Invalid;
        }
        let (opened, pages) = match self.read_document(chat_id, message_id, index).await {
            Ok(read) => read,
            Err(Refused::Docx) => return self.docx_find(chat_id, message_id, index, query).await,
            Err(refused) => return refused.into(),
        };
        let (hits, truncated) = super::find::find(&opened.source, &pages, query);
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

    /// The whole cleaned source for Copy all, held only until the host
    /// writes the clipboard. A source too large to open is too large here.
    pub async fn document_copy_source(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
    ) -> Result<Zeroizing<String>, DocumentCopy> {
        match self.read_document(chat_id, message_id, index).await {
            Ok((opened, _)) => Ok(opened.source),
            Err(Refused::Docx) => self.docx_copy(chat_id, message_id, index).await,
            Err(refused) => Err(refused.into()),
        }
    }

    /// The cleaned source and its pages, as every reader command takes
    /// them: past the page cap it is too large for all of them alike.
    async fn read_document(
        &self,
        chat_id: &str,
        message_id: &str,
        index: u32,
    ) -> Result<(Opened, Vec<Page>), Refused> {
        let opened = self
            .with_session(|session| Ok(self.open_in(session, chat_id, message_id, index)))
            .await
            .unwrap_or(Err(Refused::Failed))?;
        let pages = pages::paginate(&opened.source).ok_or(Refused::TooLarge)?;
        Ok((opened, pages))
    }

    fn open_in(
        &self,
        session: &Session,
        chat_id: &str,
        message_id: &str,
        index: u32,
    ) -> Result<Opened, Refused> {
        if !self.media_known() {
            return Err(Refused::MediaOff);
        }
        if session.agent.is_some() {
            return Err(Refused::NotFound);
        }
        let conn = session.store.conn();
        let file = incoming::get(conn, chat_id, message_id, index, unix_millis())
            .map_err(|_| Refused::Failed)?
            .ok_or(Refused::NotFound)?;
        let kind = match Kind::of(&file.meta.media_type) {
            Some(Kind::Markdown) => Kind::Markdown,
            Some(Kind::Pdf) => return Err(Refused::Pdf),
            Some(Kind::Docx) => return Err(Refused::Docx),
            _ => return Err(Refused::Unreadable),
        };
        if file.blob.plain_len > LONG_FORM_MAX_BYTES as u64 {
            return Err(Refused::TooLarge);
        }
        match file.state {
            AttachmentState::Cached => {}
            AttachmentState::Gone => return Err(Refused::NotFound),
            _ => return Err(Refused::NotCached),
        }
        let media = self
            .media_source_in(session, chat_id, message_id, index)
            .map_err(|_| Refused::Failed)?
            .ok_or(Refused::NotCached)?;
        let source = clean_source(&media).ok_or(Refused::Unreadable)?;
        let stamp = media.stamp().to_owned();
        if !self
            .media_source_current_in(session, chat_id, message_id, index, &stamp)
            .map_err(|_| Refused::Failed)?
        {
            return Err(Refused::NotCached);
        }
        Ok(Opened {
            source,
            stamp,
            name: file.meta.name,
            kind,
            bytes: file.blob.plain_len,
        })
    }

    /// A link read from a document's page, checked against that page as it
    /// is projected again now (T4, T6); `None` for a PDF or a DOCX, which
    /// `pdf_link` and `docx_link` check off the session lock.
    pub(crate) fn document_link_in(
        &self,
        session: &Session,
        target: &LinkTarget,
        locus: DocumentLocus,
    ) -> Option<ChatLink> {
        let opened = match self.open_in(session, &target.chat_id, &target.message_id, locus.index) {
            Ok(opened) => opened,
            Err(Refused::Pdf | Refused::Docx) => return None,
            Err(Refused::Failed) => return Some(ChatLink::Failed),
            Err(_) => return Some(ChatLink::NotFound),
        };
        let Some(page) = pages::paginate(&opened.source)
            .and_then(|pages| pages.into_iter().nth(locus.page as usize))
        else {
            return Some(ChatLink::Stale);
        };
        Some(current(&opened, locus, &page, target))
    }
}

fn current(opened: &Opened, locus: DocumentLocus, page: &Page, target: &LinkTarget) -> ChatLink {
    let projected = pages::project(&opened.source, page);
    if pages::revision(&opened.stamp, locus.index, locus.page, projected.text) != target.revision {
        return ChatLink::Stale;
    }
    projected
        .links
        .into_iter()
        .nth(target.occurrence as usize)
        .filter(|link| link.destination == target.destination)
        .map_or(ChatLink::Stale, |link| ChatLink::Current {
            destination: link.destination.to_owned(),
            open: link.open_url().to_owned(),
        })
}

/// The whole file, at most [`LONG_FORM_MAX_BYTES`], as cleaned UTF-8 with
/// words in it; `None` for anything else.
fn clean_source(media: &MediaSource) -> Option<Zeroizing<String>> {
    if media.plain_len > LONG_FORM_MAX_BYTES as u64 {
        return None;
    }
    let mut plain = Zeroizing::new(Vec::with_capacity(media.plain_len as usize));
    media.copy_plain(&mut *plain).ok()?;
    let text = std::str::from_utf8(&plain).ok()?;
    let cleaned = Zeroizing::new(clean_text(text));
    (!cleaned.is_empty()).then_some(cleaned)
}

/// Once a claimed long form's file is cached, checks its caption against
/// the source and records 2 (verified) or 0 (differs), in the transaction
/// that settled the download (E10). No renderer has seen the bytes.
pub(crate) fn verify_cached(tx: &Connection, file: &File) -> Result<(), StoreError> {
    let claimed: Option<Option<u8>> = tx
        .prepare_cached(
            "SELECT long_form FROM attachments WHERE (chat_id, message_id, idx) = (?1, ?2, ?3)",
        )?
        .query_row(params![file.chat_id, file.message_id, file.index], |row| {
            row.get(0)
        })
        .optional()?;
    if claimed != Some(Some(1)) {
        return Ok(());
    }
    let caption: Option<String> = tx
        .prepare_cached("SELECT text FROM messages WHERE (chat_id, id) = (?1, ?2)")?
        .query_row(params![file.chat_id, file.message_id], |row| row.get(0))
        .optional()?;
    let verified = match (&file.path, file.blob.digest, caption) {
        (Some(path), Some(digest), Some(caption)) => {
            let media = MediaSource::new(MediaSourceFields {
                name: file.meta.name.clone(),
                media_type: file.meta.media_type.clone(),
                plain_len: file.blob.plain_len,
                sealed_len: sealed_len(file.blob.plain_len),
                path: path.clone(),
                key: Zeroizing::new(file.blob.key),
                stamp: b64url(&digest),
            });
            clean_source(&media).is_some_and(|source| long_form::verify_excerpt(&caption, &source))
        }
        _ => false,
    };
    tx.prepare_cached(
        "UPDATE attachments SET long_form = ?4 WHERE (chat_id, message_id, idx) = (?1, ?2, ?3)",
    )?
    .execute(params![
        file.chat_id,
        file.message_id,
        file.index,
        if verified { 2 } else { 0 }
    ])?;
    Ok(())
}
