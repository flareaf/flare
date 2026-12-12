//! One paragraph: its style, list marker and runs, read as spans of
//! cleaned text with strong, emphasis, code and checked links
//! (docs/guidelines/text.md T2, T4, T7; docs/guidelines/envelopes.md
//! E1–E3; docs/guidelines/delivery.md D11–D13).
//!
//! Fields are never evaluated: an instruction is passed over and only the
//! result its author's application cached is read, at most
//! [`MAX_FIELD_DEPTH`] fields deep, simple and complex alike. A hyperlink
//! is a link only when the package checked its whole external target
//! (`package.rs`); anything else, an internal anchor included, is its label
//! as plain text, and every span of one link shares its one target. A
//! paragraph keeps at most [`MAX_PARA_SPANS`] spans; past them its words
//! join the last. Text is cleaned by T2's rules, its ends kept, and when
//! cleaning a span alone differs from cleaning the paragraph's whole words
//! the paragraph is plain text cleaned whole, so no word T2 or T4 rejects as
//! written becomes a link by being split across runs.

use std::rc::Rc;

use super::DocxError;
use super::body::Walker;
use super::images;
use super::styles::{Style, para_props, run_props};
use super::xml::{Ns, Tag, Xml};
use crate::document::pages::fed::{Fed, Para, Shape, Span};
use crate::outcome::Omitted;
use crate::text::clean_piece;

/// Fields nest at most this deep.
pub const MAX_FIELD_DEPTH: usize = 16;
/// A paragraph keeps at most this many spans while it is read.
pub const MAX_PARA_SPANS: usize = 4096;

/// How a run's words are drawn.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Look {
    strong: bool,
    emphasis: bool,
    code: bool,
}

/// One open field, innermost last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Frame {
    /// A `w:fldSimple`: its children are its result.
    Simple,
    /// A complex field: its result shows once `separate` came.
    Complex { showing: bool },
}

/// A paragraph's words and the blocks drawn after it (pictures, omitted).
#[derive(Default)]
pub(super) struct Content {
    pub spans: Vec<Span>,
    pub after: Vec<Fed>,
    /// The last span is the overflow past [`MAX_PARA_SPANS`]: plain words,
    /// no style and no link, which everything after it joins.
    overflow: bool,
}

impl Content {
    fn text(&mut self, text: &str, look: Look, link: Option<&Rc<str>>) {
        if text.is_empty() {
            return;
        }
        if let Some(last) = self.spans.last_mut().filter(|last| {
            self.overflow
                || ((last.strong, last.emphasis, last.code)
                    == (look.strong, look.emphasis, look.code)
                    && last.link.as_ref() == link)
        }) {
            last.text.push_str(text);
            return;
        }
        // The last place is the overflow's: plain, never a link.
        self.overflow = self.spans.len() + 1 == MAX_PARA_SPANS;
        let look = if self.overflow { Look::default() } else { look };
        self.spans.push(Span {
            text: text.to_owned(),
            strong: look.strong,
            emphasis: look.emphasis,
            code: look.code,
            link: link.filter(|_| !self.overflow).cloned(),
            marker: false,
        });
    }
}

impl Walker<'_, '_> {
    fn showing(&self) -> bool {
        self.fields.iter().all(|frame| match frame {
            Frame::Simple => true,
            Frame::Complex { showing } => *showing,
        })
    }

    fn open_field(&mut self, frame: Frame) -> Result<(), DocxError> {
        if self.fields.len() == MAX_FIELD_DEPTH {
            return Err(DocxError::Malformed);
        }
        self.fields.push(frame);
        Ok(())
    }

    /// A paragraph: `None` when it holds no words.
    pub fn paragraph(
        &mut self,
        xml: &mut Xml<'_>,
        tag: &Tag,
    ) -> Result<(Option<Para>, Vec<Fed>), DocxError> {
        self.count()?;
        let mut direct = Style::default();
        let mut named = None;
        self.para = self.styles.para(None);
        let mut content = Content::default();
        xml.children(tag, |xml, child| {
            if child.is(Ns::W, "pPr") {
                named = para_props(xml, &child, &mut direct)?;
                self.para = self.styles.para(named.as_deref());
                return Ok(());
            }
            self.inline(xml, child, &mut content, None)
        })?;
        let style = self.styles.para(named.as_deref());
        let num = direct.num.or(style.num);
        let item = match num {
            Some((id, level)) => self
                .numbering
                .next(self.styles, id, level)?
                .map(|item| (item, level)),
            None => None,
        };
        self.spans(content.spans.len())?;
        let mut spans = cleaned(content.spans);
        if spans.iter().all(|span| span.text.trim().is_empty()) {
            return Ok((None, content.after));
        }
        let shape = match (direct.heading.or(style.heading), item) {
            (Some(level), item) => {
                if let Some(marker) = item.and_then(|(item, _)| item.marker) {
                    spans.insert(
                        0,
                        Span {
                            text: format!("{marker} "),
                            marker: true,
                            ..Span::default()
                        },
                    );
                }
                Shape::Heading(level)
            }
            (None, Some((item, depth))) => Shape::Item {
                ordered: item.ordered,
                depth,
                marker: item.marker,
            },
            (None, None) if style.quote => Shape::Quote,
            (None, None) if style.code => Shape::Code,
            (None, None) => Shape::Paragraph,
        };
        Ok((Some(Para { shape, spans }), content.after))
    }

    /// Paragraph-level content: runs and what wraps them.
    fn inline(
        &mut self,
        xml: &mut Xml<'_>,
        child: Tag,
        out: &mut Content,
        link: Option<&Rc<str>>,
    ) -> Result<(), DocxError> {
        match (child.ns, child.local.as_str()) {
            (Ns::W, "r") => self.run(xml, &child, out, link),
            (Ns::W, "hyperlink") => {
                let target = child
                    .attr(Ns::R, "id")
                    .filter(|_| self.related)
                    .and_then(|id| self.package.link(id));
                let link = target.as_ref().or(link);
                xml.children(&child, |xml, part| self.inline(xml, part, out, link))
            }
            (Ns::W, "fldSimple") => {
                self.open_field(Frame::Simple)?;
                xml.children(&child, |xml, part| self.inline(xml, part, out, link))?;
                // A complex field opened inside and left open closes wrong.
                match self.fields.pop() {
                    Some(Frame::Simple) => Ok(()),
                    _ => Err(DocxError::Malformed),
                }
            }
            (Ns::W, "smartTag" | "customXml" | "bdo" | "dir") => {
                xml.children(&child, |xml, part| self.inline(xml, part, out, link))
            }
            (Ns::W, "ins" | "moveTo") => {
                self.flags.tracked = true;
                xml.children(&child, |xml, part| self.inline(xml, part, out, link))
            }
            (Ns::W, "del" | "moveFrom") => {
                self.flags.tracked = true;
                xml.skip(&child)
            }
            (Ns::W, "sdt") => xml.children(&child, |xml, part| {
                if part.is(Ns::W, "sdtContent") {
                    return xml.children(&part, |xml, inner| self.inline(xml, inner, out, link));
                }
                xml.skip(&part)
            }),
            (Ns::W, "ruby") => xml.children(&child, |xml, part| {
                if part.is(Ns::W, "rubyBase") {
                    return xml.children(&part, |xml, inner| self.inline(xml, inner, out, link));
                }
                xml.skip(&part)
            }),
            (Ns::W, "commentRangeStart" | "commentRangeEnd") => {
                self.flags.comments = true;
                xml.skip(&child)
            }
            (Ns::W, "subDoc") => self.omit(xml, &child, out, Omitted::Content),
            (Ns::M, "oMath" | "oMathPara") => self.omit(xml, &child, out, Omitted::Equation),
            (Ns::Mc, "AlternateContent") => xml.children(&child, |xml, part| {
                if part.is(Ns::Mc, "Fallback") {
                    return xml.children(&part, |xml, inner| self.inline(xml, inner, out, link));
                }
                xml.skip(&part)
            }),
            _ => xml.skip(&child),
        }
    }

    fn omit(
        &mut self,
        xml: &mut Xml<'_>,
        tag: &Tag,
        out: &mut Content,
        what: Omitted,
    ) -> Result<(), DocxError> {
        self.flags.omitted = true;
        out.after.push(Fed::Omitted(what));
        xml.skip(tag)
    }

    /// A run: its properties first, then its text, breaks, symbols, field
    /// marks, note references and drawings.
    fn run(
        &mut self,
        xml: &mut Xml<'_>,
        tag: &Tag,
        out: &mut Content,
        link: Option<&Rc<str>>,
    ) -> Result<(), DocxError> {
        let mut look = self.look(&Style::default(), None);
        xml.children(tag, |xml, child| {
            if child.is(Ns::W, "rPr") {
                let mut direct = Style::default();
                let named = run_props(xml, &child, &mut direct)?;
                look = self.look(&direct, named.as_deref());
                return Ok(());
            }
            self.run_child(xml, child, out, look, link)
        })
    }

    /// Bold and italic from the run, its character style, the paragraph's
    /// style and the document's defaults, nearest first.
    fn look(&self, direct: &Style, named: Option<&str>) -> Look {
        let style = self.styles.run(named);
        let defaults = self.styles.defaults();
        Look {
            strong: [
                direct.strong,
                style.strong,
                self.para.strong,
                defaults.strong,
            ]
            .into_iter()
            .flatten()
            .next()
            .unwrap_or(false),
            emphasis: [
                direct.emphasis,
                style.emphasis,
                self.para.emphasis,
                defaults.emphasis,
            ]
            .into_iter()
            .flatten()
            .next()
            .unwrap_or(false),
            code: style.code,
        }
    }

    fn run_child(
        &mut self,
        xml: &mut Xml<'_>,
        child: Tag,
        out: &mut Content,
        look: Look,
        link: Option<&Rc<str>>,
    ) -> Result<(), DocxError> {
        let showing = self.showing();
        let text: Option<String> = match (child.ns, child.local.as_str()) {
            (Ns::W, "t") => {
                let text = xml.text(&child)?;
                return {
                    if showing {
                        out.text(&text, look, link);
                    }
                    Ok(())
                };
            }
            (Ns::W, "tab" | "ptab") => Some("\t".to_owned()),
            (Ns::W, "br" | "cr") => Some("\n".to_owned()),
            (Ns::W, "noBreakHyphen") => Some("\u{2011}".to_owned()),
            (Ns::W, "sym") => child
                .w("char")
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .filter(|code| !(0xE000..=0xF8FF).contains(code))
                .and_then(char::from_u32)
                .map(String::from),
            (Ns::W, "fldChar") => {
                let kind = child.w("fldCharType");
                if kind == Some("begin") {
                    self.open_field(Frame::Complex { showing: false })?;
                }
                match (kind, self.fields.last_mut()) {
                    (Some("separate"), Some(Frame::Complex { showing })) => *showing = true,
                    (Some("end"), Some(Frame::Complex { .. })) => {
                        self.fields.pop();
                    }
                    // A separate or end that closes a simple field, or
                    // nothing at all, is a mismatched frame.
                    (Some("separate" | "end"), _) => return Err(DocxError::Malformed),
                    _ => {}
                }
                None
            }
            (Ns::W, "footnoteReference") => self.cite(false, child.w("id")),
            (Ns::W, "endnoteReference") => self.cite(true, child.w("id")),
            (Ns::W, "commentReference") => {
                self.flags.comments = true;
                None
            }
            (Ns::W, "drawing") if showing => return images::drawing(self, xml, &child, out),
            (Ns::W, "pict") if showing => return images::pict(self, xml, &child, out),
            (Ns::W, "object" | "control") => {
                return self.omit(xml, &child, out, Omitted::Object);
            }
            (Ns::Mc, "AlternateContent") => {
                return xml.children(&child, |xml, part| {
                    if part.is(Ns::Mc, "Fallback") {
                        return xml.children(&part, |xml, inner| {
                            self.run_child(xml, inner, out, look, link)
                        });
                    }
                    xml.skip(&part)
                });
            }
            _ => None,
        };
        if showing && let Some(text) = text {
            out.text(&text, look, link);
        }
        xml.skip(&child)
    }
}

/// The spans cleaned by T2 one by one, unless the paragraph's whole words
/// clean differently: then one plain span of the whole, cleaned whole.
fn cleaned(spans: Vec<Span>) -> Vec<Span> {
    let whole: String = spans.iter().map(|span| span.text.as_str()).collect();
    let whole = clean_piece(&whole);
    let pieces: Vec<Span> = spans
        .into_iter()
        .map(|span| Span {
            text: clean_piece(&span.text),
            ..span
        })
        .filter(|span| !span.text.is_empty())
        .collect();
    let mut joined = pieces.iter().map(|span| span.text.as_str());
    let same = whole.len() == pieces.iter().map(|span| span.text.len()).sum::<usize>()
        && joined.try_fold(whole.as_str(), |rest, piece| rest.strip_prefix(piece)) == Some("");
    if same || whole.is_empty() {
        return pieces;
    }
    vec![Span {
        text: whole,
        ..Span::default()
    }]
}
