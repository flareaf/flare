//! The main part's body walked block by block into the page builder, and
//! footnotes and endnotes gathered for the end (docs/guidelines/text.md T7;
//! docs/guidelines/envelopes.md E1–E3; docs/guidelines/delivery.md
//! D11–D13).
//!
//! Insertions are kept and deletions left out, content controls and custom
//! XML wrappers are read through, and an `altChunk`, a `subDoc` or an
//! equation becomes an omitted block. At most [`MAX_BLOCKS_READ`]
//! paragraphs and table rows are read, whatever the pages keep. A note's
//! reference is `[n]` in the text and the note itself a numbered item
//! after the body, in the order they are cited.

use std::collections::HashMap;

use super::numbering::Numbering;
use super::package::{Package, PartKind};
use super::runs::Frame;
use super::styles::{Style, Styles};
use super::xml::{Ns, Tag, Xml};
use super::zip::{Count, Zip};
use super::{Budget, DocxError, MAX_MAIN_PART, MAX_NOTES_PART, table};
use crate::document::pages::fed::{Fed, Feeder, Para, Shape, Span};
use crate::outcome::Omitted;

/// At most this many paragraphs and table rows are read.
pub const MAX_BLOCKS_READ: usize = 1 << 18;
/// At most this many spans are read, every paragraph's together.
pub const MAX_SPANS_READ: usize = 1 << 19;
/// At most this many notes are kept, and as many citations.
const MAX_NOTES: usize = 8192;

/// What the walk saw that the reader says.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Flags {
    pub tracked: bool,
    pub comments: bool,
    pub omitted: bool,
}

/// Where walked blocks go: the page builder, or a note being gathered.
pub(super) trait Sink {
    fn put(&mut self, fed: Fed);
    fn wants(&self) -> bool {
        true
    }
}

impl Sink for Feeder {
    fn put(&mut self, fed: Fed) {
        self.push(fed);
    }

    fn wants(&self) -> bool {
        Feeder::wants(self)
    }
}

impl Sink for Vec<Fed> {
    fn put(&mut self, fed: Fed) {
        self.push(fed);
    }
}

pub(super) struct Walker<'w, 'a> {
    pub zip: &'w mut Zip<'a>,
    pub package: &'w Package,
    pub styles: &'w Styles,
    pub numbering: Numbering,
    pub budget: &'a Budget,
    pub flags: Flags,
    /// The pictures shown, by part name.
    pub images: Vec<String>,
    /// Relationships apply: the body's own, not a note's.
    pub related: bool,
    /// The runs being read are in a table cell, where pictures are not
    /// drawn, so none is looked up.
    pub in_cell: bool,
    /// Open fields, innermost last.
    pub fields: Vec<Frame>,
    /// The paragraph style the runs being read inherit.
    pub para: Style,
    notes: HashMap<(bool, String), Vec<Span>>,
    cited: Vec<(bool, String)>,
    blocks: usize,
    spans: usize,
}

impl<'w, 'a> Walker<'w, 'a> {
    pub fn new(
        zip: &'w mut Zip<'a>,
        package: &'w Package,
        styles: &'w Styles,
        numbering: Numbering,
        budget: &'a Budget,
    ) -> Self {
        Self {
            zip,
            package,
            styles,
            numbering,
            budget,
            flags: Flags::default(),
            images: Vec::new(),
            related: true,
            in_cell: false,
            fields: Vec::new(),
            para: Style::default(),
            notes: HashMap::new(),
            cited: Vec::new(),
            blocks: 0,
            spans: 0,
        }
    }

    /// One more paragraph or row read.
    pub fn count(&mut self) -> Result<(), DocxError> {
        self.blocks += 1;
        if self.blocks > MAX_BLOCKS_READ {
            return Err(DocxError::TooLarge);
        }
        Ok(())
    }

    /// The flags and the pictures shown.
    pub fn finish(self) -> (Flags, Vec<String>) {
        (self.flags, self.images)
    }

    /// Footnotes and endnotes, each as one run of spans, by kind and id.
    pub fn notes(&mut self) -> Result<(), DocxError> {
        self.related = false;
        for (kind, end) in [(PartKind::Footnotes, false), (PartKind::Endnotes, true)] {
            let Some(name) = self.package.part_of(kind).map(str::to_owned) else {
                continue;
            };
            let Some(part) = self.zip.part(&name, MAX_NOTES_PART, Count::Text)? else {
                continue;
            };
            let budget = self.budget;
            let mut xml = Xml::new(&part, budget)?;
            let root = xml.root()?;
            xml.children(&root, |xml, note| {
                let separator = note.w("type").is_some_and(|kind| kind != "normal");
                let Some(id) = note.w("id").map(str::to_owned).filter(|_| !separator) else {
                    return xml.skip(&note);
                };
                let mut blocks: Vec<Fed> = Vec::new();
                self.blocks(xml, &note, &mut blocks)?;
                self.fields.clear();
                if self.notes.len() < MAX_NOTES {
                    self.notes.insert((end, id), flatten(blocks));
                }
                Ok(())
            })?;
            xml.end()?;
        }
        self.related = true;
        Ok(())
    }

    /// The main part's body, into `sink`.
    pub fn body(&mut self, sink: &mut dyn Sink) -> Result<(), DocxError> {
        let name = self.package.main.clone();
        let part = self
            .zip
            .part(&name, MAX_MAIN_PART, Count::Text)?
            .ok_or(DocxError::Malformed)?;
        let budget = self.budget;
        let mut xml = Xml::new(&part, budget)?;
        let root = xml.root()?;
        if !root.is(Ns::W, "document") {
            return Err(DocxError::Malformed);
        }
        xml.children(&root, |xml, tag| {
            if tag.is(Ns::W, "body") {
                return self.blocks(xml, &tag, sink);
            }
            xml.skip(&tag)
        })?;
        xml.end()
    }

    /// A reference to a note: `[n]` in the text, the note kept for the end.
    pub fn cite(&mut self, end: bool, id: Option<&str>) -> Option<String> {
        let key = (end, id?.to_owned());
        if !self.notes.contains_key(&key) || self.cited.len() == MAX_NOTES {
            return None;
        }
        self.cited.push(key);
        Some(format!("[{}]", self.cited.len()))
    }

    /// The notes cited, after the body, numbered as cited, until the pages
    /// are full.
    pub fn cited(&mut self, sink: &mut dyn Sink) -> Result<(), DocxError> {
        if self.cited.is_empty() || !sink.wants() {
            return Ok(());
        }
        sink.put(Fed::Para(Para {
            shape: Shape::Heading(2),
            spans: vec![Span {
                text: "Notes".to_owned(),
                ..Span::default()
            }],
        }));
        for (at, key) in self.cited.iter().enumerate() {
            if !sink.wants() {
                break;
            }
            self.budget.check()?;
            let spans = self.notes.get(key).cloned().unwrap_or_default();
            sink.put(Fed::Para(Para {
                shape: Shape::Item {
                    ordered: true,
                    depth: 0,
                    marker: Some(format!("[{}]", at + 1)),
                },
                spans,
            }));
        }
        Ok(())
    }

    /// `count` more spans read; past [`MAX_SPANS_READ`] the document is too
    /// large.
    pub fn spans(&mut self, count: usize) -> Result<(), DocxError> {
        self.spans += count;
        if self.spans > MAX_SPANS_READ {
            return Err(DocxError::TooLarge);
        }
        Ok(())
    }

    /// Block-level content of `tag`: paragraphs, tables and what wraps
    /// them.
    pub fn blocks(
        &mut self,
        xml: &mut Xml<'_>,
        tag: &Tag,
        sink: &mut dyn Sink,
    ) -> Result<(), DocxError> {
        xml.children(tag, |xml, child| {
            if !sink.wants() {
                return xml.skip(&child);
            }
            match (child.ns, child.local.as_str()) {
                (Ns::W, "p") => {
                    let (para, after) = self.paragraph(xml, &child)?;
                    if let Some(para) = para {
                        sink.put(Fed::Para(para));
                    }
                    after.into_iter().for_each(|fed| sink.put(fed));
                    Ok(())
                }
                (Ns::W, "tbl") => {
                    let read = table::read(self, xml, &child)?;
                    sink.put(Fed::Table(read));
                    Ok(())
                }
                (Ns::W, "sdt") => xml.children(&child, |xml, part| {
                    if part.is(Ns::W, "sdtContent") {
                        return self.blocks(xml, &part, sink);
                    }
                    xml.skip(&part)
                }),
                (Ns::W, "customXml") => self.blocks(xml, &child, sink),
                (Ns::W, "ins" | "moveTo") => {
                    self.flags.tracked = true;
                    self.blocks(xml, &child, sink)
                }
                (Ns::W, "del" | "moveFrom") => {
                    self.flags.tracked = true;
                    xml.skip(&child)
                }
                (Ns::W, "altChunk" | "subDoc") => {
                    self.omit_block(xml, &child, sink, Omitted::Content)
                }
                (Ns::M, "oMathPara" | "oMath") => {
                    self.omit_block(xml, &child, sink, Omitted::Equation)
                }
                (Ns::Mc, "AlternateContent") => xml.children(&child, |xml, part| {
                    if part.is(Ns::Mc, "Fallback") {
                        return self.blocks(xml, &part, sink);
                    }
                    xml.skip(&part)
                }),
                _ => xml.skip(&child),
            }
        })
    }

    fn omit_block(
        &mut self,
        xml: &mut Xml<'_>,
        tag: &Tag,
        sink: &mut dyn Sink,
        what: Omitted,
    ) -> Result<(), DocxError> {
        self.flags.omitted = true;
        sink.put(Fed::Omitted(what));
        xml.skip(tag)
    }
}

/// A note's blocks as one run of spans: paragraphs apart by a space.
fn flatten(blocks: Vec<Fed>) -> Vec<Span> {
    let mut spans: Vec<Span> = Vec::new();
    for fed in blocks {
        let Fed::Para(para) = fed else {
            continue;
        };
        if !spans.is_empty() {
            spans.push(Span {
                text: " ".to_owned(),
                ..Span::default()
            });
        }
        spans.extend(para.spans);
    }
    // The space after a note's own mark is not its words.
    if let Some(first) = spans.first_mut() {
        first.text = first.text.trim_start().to_owned();
    }
    spans
}
