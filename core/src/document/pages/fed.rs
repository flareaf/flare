//! Pages built from blocks a native parser fed, under the same bounds as a
//! markdown page: at most 8192 bytes of text, 256 blocks and 2048 runs a
//! page and 256 pages, with T4's 20 links a page (docs/guidelines/text.md
//! T4–T7; docs/guidelines/envelopes.md E1–E3; docs/guidelines/delivery.md
//! D11–D13).
//!
//! A page's text is its blocks' text joined by a blank line, a table's
//! cells by a tab and its rows by a line feed; every run is a UTF-16 range
//! of it, so find, copy and links read one string. Pages are cut between
//! blocks and a table between rows, its header rows repeated; a block
//! larger than a page is cut at a space, else a character. Past the last
//! page the rest is left out and said so.

use std::rc::Rc;

use super::super::{MAX_OUTLINE, MAX_PAGES, OUTLINE_LABEL_CHARS, OutlineEntry};
use crate::document::docx::Deadline;
use crate::outcome::{ListItem, Omitted, TextBlock, TextRun};
use crate::text::clean_label;
use crate::text::format::MAX_RUNS;
use crate::text::links::MAX_LINKS;

/// A table wider than this is drawn as paragraphs.
pub(crate) const MAX_TABLE_COLUMNS: usize = 64;
/// Runs kept free on a page for splitting at its found addresses.
const RUN_CAP: usize = MAX_RUNS - 2 * MAX_LINKS - 8;

/// Words with one set of styles; `link` is a checked web address.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Span {
    pub text: String,
    pub strong: bool,
    pub emphasis: bool,
    pub code: bool,
    pub link: Option<Rc<str>>,
    /// A list marker the reader generated: drawn, found and copied like
    /// the words, never scanned for an address written in the text.
    pub marker: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Shape {
    Paragraph,
    Heading(u8),
    Quote,
    Code,
    Item {
        ordered: bool,
        depth: u8,
        marker: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Para {
    pub shape: Shape,
    pub spans: Vec<Span>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Cell {
    pub spans: Vec<Span>,
    /// Columns covered past the first.
    pub span: u8,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Table {
    pub header: usize,
    pub rows: Vec<Vec<Cell>>,
}

/// One block as a parser feeds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Fed {
    Para(Para),
    Table(Table),
    Image {
        image: Option<u32>,
        width: Option<u32>,
        height: Option<u32>,
        alt: Option<String>,
    },
    Omitted(Omitted),
}

/// A checked web link on a page, in its UTF-16 units.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FedLink {
    pub start: u32,
    pub end: u32,
    pub destination: String,
    pub host: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FedPage {
    pub text: String,
    pub blocks: Vec<TextBlock>,
    pub links: Vec<FedLink>,
}

fn cost(spans: &[Span]) -> (usize, usize) {
    spans.iter().fold((0, 0), |(bytes, runs), span| {
        (
            bytes + span.text.len(),
            runs + usize::from(!span.text.is_empty()),
        )
    })
}

/// Builds pages from fed blocks, in order.
#[derive(Default)]
pub(crate) struct Feeder {
    pages: Vec<FedPage>,
    page: Building,
    outline: Vec<OutlineEntry>,
    truncated: bool,
    /// The last block is a table rows may still join.
    open_table: bool,
    /// When the parse must be done: a block cut into pages stops here.
    deadline: Option<Deadline>,
    expired: bool,
}

impl Feeder {
    /// A feeder whose page cuts stop at `deadline`.
    pub fn until(deadline: Deadline) -> Self {
        Self {
            deadline: Some(deadline),
            ..Self::default()
        }
    }

    /// Whether more is wanted: false once the pages are full or the time
    /// is up.
    pub fn wants(&self) -> bool {
        !self.truncated && !self.expired
    }

    fn expire(&mut self) -> bool {
        if self.deadline.is_some_and(Deadline::passed) {
            self.expired = true;
        }
        self.expired
    }

    /// The pages, the contents, and whether the rest was left out.
    pub fn finish(mut self) -> (Vec<FedPage>, Vec<OutlineEntry>, bool) {
        if !self.page.empty() && !self.truncated {
            let page = std::mem::take(&mut self.page);
            self.pages.push(page.finish());
        }
        (self.pages, self.outline, self.truncated)
    }

    fn new_page(&mut self) {
        self.open_table = false;
        if self.page.empty() {
            return;
        }
        let page = std::mem::take(&mut self.page);
        self.pages.push(page.finish());
        if self.pages.len() >= MAX_PAGES {
            self.truncated = true;
        }
    }

    pub fn push(&mut self, fed: Fed) {
        if self.truncated {
            return;
        }
        match fed {
            Fed::Para(para) => self.para(para),
            Fed::Table(table) => self.table(table),
            Fed::Image {
                image,
                width,
                height,
                alt,
            } => {
                let alt = alt.unwrap_or_default();
                let sep = if alt.is_empty() { "" } else { self.page.sep() };
                if !self.page.fits(sep, alt.len(), 1, 1) {
                    self.new_page();
                }
                if self.truncated {
                    return;
                }
                let sep = if alt.is_empty() { "" } else { self.page.sep() };
                self.page.push(sep);
                let span = Span {
                    text: alt,
                    ..Span::default()
                };
                let runs = self.page.runs(std::slice::from_ref(&span));
                self.open_table = false;
                self.page.blocks.push(TextBlock::Image {
                    image,
                    width,
                    height,
                    alt: (!runs.is_empty()).then_some(runs),
                });
            }
            Fed::Omitted(what) => {
                if !self.page.fits("", 0, 0, 1) {
                    self.new_page();
                }
                if !self.truncated {
                    self.open_table = false;
                    self.page.blocks.push(TextBlock::Omitted { what });
                }
            }
        }
    }

    fn para(&mut self, para: Para) {
        let (bytes, runs) = cost(&para.spans);
        if bytes == 0 {
            return;
        }
        let (sep, blocks) = match self.joins(&para.shape) {
            Some(sep) => (sep, 0),
            None => (self.page.sep(), 1),
        };
        if self.page.fits(sep, bytes, runs, blocks) {
            return self.place(para, true);
        }
        self.new_page();
        if self.truncated {
            return;
        }
        if self.page.fits("", bytes, runs, 1) {
            return self.place(para, true);
        }
        self.split(para);
    }

    /// The separator when `shape` continues the page's last block.
    fn joins(&self, shape: &Shape) -> Option<&'static str> {
        match (shape, self.page.blocks.last()) {
            (Shape::Code, Some(TextBlock::Code { .. })) => Some("\n"),
            (Shape::Item { ordered, .. }, Some(TextBlock::List { ordered: last, .. }))
                if ordered == last =>
            {
                Some("\n\n")
            }
            _ => None,
        }
    }

    /// Places a block that fits the page.
    fn place(&mut self, para: Para, outline: bool) {
        self.open_table = false;
        if let Some(sep) = self.joins(&para.shape) {
            self.page.push(sep);
            // A continued code block has no runs; an item has its own.
            let runs = if para.shape == Shape::Code {
                for span in &para.spans {
                    self.page.push(&span.text);
                }
                Vec::new()
            } else {
                self.page.runs(&para.spans)
            };
            match (para.shape, self.page.blocks.last_mut()) {
                (Shape::Code, Some(TextBlock::Code { end, .. })) => *end = self.page.units,
                (Shape::Item { depth, marker, .. }, Some(TextBlock::List { items, .. })) => {
                    items.push(item(runs, depth, marker))
                }
                _ => {}
            }
            return;
        }
        let sep = self.page.sep();
        self.page.push(sep);
        let start = self.page.units;
        let block = match para.shape {
            Shape::Code => {
                for span in &para.spans {
                    self.page.push(&span.text);
                }
                TextBlock::Code {
                    start,
                    end: self.page.units,
                    language: None,
                }
            }
            Shape::Heading(level) => {
                let runs = self.page.runs(&para.spans);
                let label: String = para.spans.iter().map(|span| span.text.as_str()).collect();
                if outline
                    && self.outline.len() < MAX_OUTLINE
                    && let Some(text) = clean_label(&label, OUTLINE_LABEL_CHARS)
                {
                    self.outline.push(OutlineEntry {
                        page: self.pages.len() as u32,
                        block: self.page.blocks.len() as u32,
                        level,
                        text,
                    });
                }
                TextBlock::Heading { level, runs }
            }
            Shape::Quote => TextBlock::Quote {
                runs: self.page.runs(&para.spans),
            },
            Shape::Paragraph => TextBlock::Paragraph {
                runs: self.page.runs(&para.spans),
            },
            Shape::Item {
                ordered,
                depth,
                marker,
            } => TextBlock::List {
                ordered,
                items: vec![item(self.page.runs(&para.spans), depth, marker)],
            },
        };
        self.page.blocks.push(block);
    }
}

fn item(runs: Vec<TextRun>, depth: u8, marker: Option<String>) -> ListItem {
    ListItem {
        number: None,
        runs,
        depth: Some(depth),
        marker,
    }
}

mod cut;
mod page;
mod table;

use page::Building;
