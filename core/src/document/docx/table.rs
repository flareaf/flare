//! A DOCX table read into rows of cells: column spans, vertically merged
//! cells left empty after their first, header rows counted from the top,
//! and a table nested in a cell flattened into it as tab-separated lines
//! (docs/guidelines/text.md T7; docs/guidelines/envelopes.md E1–E3;
//! docs/guidelines/delivery.md D11–D13).
//!
//! A row has at most [`MAX_ROW_CELLS`] cells and a grid at most as many
//! columns; past that the document is too large. Where it is drawn as a
//! table or as paragraphs is the page builder's choice (64 columns).
//!
//! A nested table is written once, in document order, into the cell that
//! holds it, deeper tables apart by spaces; the clock is read at every
//! row. A picture in a cell is never looked up: the cell says only that
//! something was left out.

use super::DocxError;
use super::body::Walker;
use super::xml::{Ns, Tag, Xml};
use crate::document::pages::fed::{Cell, Span, Table};

/// A row has at most this many cells, and a grid as many columns.
pub const MAX_ROW_CELLS: usize = 1024;

pub(super) fn read(
    walker: &mut Walker<'_, '_>,
    xml: &mut Xml<'_>,
    tag: &Tag,
) -> Result<Table, DocxError> {
    let mut table = Table::default();
    let mut heading = true;
    xml.children(tag, |xml, child| {
        if child.is(Ns::W, "tblGrid") {
            let mut columns = 0;
            return xml.children(&child, |xml, column| {
                columns += 1;
                if columns > MAX_ROW_CELLS {
                    return Err(DocxError::TooLarge);
                }
                xml.skip(&column)
            });
        }
        if child.is(Ns::W, "tr") {
            walker.count()?;
            walker.budget.check()?;
            let (row, header) = row(walker, xml, &child)?;
            if header && heading {
                table.header += 1;
            } else {
                heading = false;
            }
            table.rows.push(row);
            return Ok(());
        }
        xml.skip(&child)
    })?;
    Ok(table)
}

fn row(
    walker: &mut Walker<'_, '_>,
    xml: &mut Xml<'_>,
    tag: &Tag,
) -> Result<(Vec<Cell>, bool), DocxError> {
    let mut cells = Vec::new();
    let mut header = false;
    xml.children(tag, |xml, child| {
        if child.is(Ns::W, "trPr") {
            return xml.children(&child, |xml, prop| {
                if prop.is(Ns::W, "tblHeader") {
                    header = prop.on();
                }
                xml.skip(&prop)
            });
        }
        if child.is(Ns::W, "tc") {
            if cells.len() == MAX_ROW_CELLS {
                return Err(DocxError::TooLarge);
            }
            cells.push(cell(walker, xml, &child)?);
            return Ok(());
        }
        xml.skip(&child)
    })?;
    Ok((cells, header))
}

fn cell(walker: &mut Walker<'_, '_>, xml: &mut Xml<'_>, tag: &Tag) -> Result<Cell, DocxError> {
    let mut out = Cell::default();
    out.span = cell_into(walker, xml, tag, &mut out.spans, Dest::Cell)?;
    Ok(out)
}

/// Where a cell's words go: an outer table's own cell, lines apart by a
/// line feed, or flat inside a nested table, everything apart by a space.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dest {
    Cell,
    Flat,
}

impl Dest {
    fn line(self) -> &'static str {
        match self {
            Dest::Cell => "\n",
            Dest::Flat => " ",
        }
    }
}

/// A cell's words appended to `spans`; the columns it covers past the
/// first. A vertically merged cell after its first is left empty.
fn cell_into(
    walker: &mut Walker<'_, '_>,
    xml: &mut Xml<'_>,
    tag: &Tag,
    spans: &mut Vec<Span>,
    into: Dest,
) -> Result<u8, DocxError> {
    let start = spans.len();
    let mut span = 0u8;
    let mut continued = false;
    let was = std::mem::replace(&mut walker.in_cell, true);
    let read = xml.children(tag, |xml, child| {
        if child.is(Ns::W, "tcPr") {
            return xml.children(&child, |xml, prop| {
                if prop.is(Ns::W, "gridSpan") {
                    let columns = prop
                        .w("val")
                        .and_then(|n| n.parse::<u32>().ok())
                        .unwrap_or(1);
                    span = u8::try_from(columns.saturating_sub(1)).unwrap_or(u8::MAX);
                } else if prop.is(Ns::W, "vMerge") {
                    continued = prop.w("val").is_none_or(|val| val == "continue");
                }
                xml.skip(&prop)
            });
        }
        content(walker, xml, child, spans, into, start)
    });
    walker.in_cell = was;
    read?;
    if continued {
        spans.truncate(start);
    }
    Ok(span)
}

/// A cell's paragraphs, apart by a line once the cell (from `start`) has
/// words; a list item keeps its marker as text, never scanned for an
/// address, and a picture or object in a cell is not drawn.
fn content(
    walker: &mut Walker<'_, '_>,
    xml: &mut Xml<'_>,
    child: Tag,
    spans: &mut Vec<Span>,
    into: Dest,
    start: usize,
) -> Result<(), DocxError> {
    match (child.ns, child.local.as_str()) {
        (Ns::W, "p") => {
            let (para, after) = walker.paragraph(xml, &child)?;
            walker.flags.omitted |= !after.is_empty();
            if let Some(para) = para {
                if spans.len() > start {
                    spans.push(plain(into.line()));
                }
                if let crate::document::pages::fed::Shape::Item {
                    marker: Some(marker),
                    ..
                } = &para.shape
                {
                    spans.push(Span {
                        text: format!("{marker} "),
                        marker: true,
                        ..Span::default()
                    });
                }
                for mut span in para.spans {
                    if into == Dest::Flat && span.text.contains(['\n', '\t']) {
                        span.text = span.text.replace(['\n', '\t'], " ");
                    }
                    spans.push(span);
                }
            }
            Ok(())
        }
        (Ns::W, "tbl") => flatten(walker, xml, &child, spans, into, start),
        (Ns::W, "sdt") => xml.children(&child, |xml, part| {
            if part.is(Ns::W, "sdtContent") {
                return xml.children(&part, |xml, inner| {
                    content(walker, xml, inner, spans, into, start)
                });
            }
            xml.skip(&part)
        }),
        (Ns::W, "customXml" | "ins" | "moveTo") => {
            walker.flags.tracked |= child.local != "customXml";
            xml.children(&child, |xml, inner| {
                content(walker, xml, inner, spans, into, start)
            })
        }
        (Ns::W, "del" | "moveFrom") => {
            walker.flags.tracked = true;
            xml.skip(&child)
        }
        _ => xml.skip(&child),
    }
}

/// A table nested in a cell, written straight into it after the cell's
/// words from `start`: in an outer table's cell, its rows on lines and its
/// cells apart by a tab; deeper, all apart by a space. Each word is copied
/// once, however deep.
fn flatten(
    walker: &mut Walker<'_, '_>,
    xml: &mut Xml<'_>,
    tag: &Tag,
    spans: &mut Vec<Span>,
    into: Dest,
    start: usize,
) -> Result<(), DocxError> {
    let between = match into {
        Dest::Cell => "\t",
        Dest::Flat => " ",
    };
    xml.children(tag, |xml, row| {
        if !row.is(Ns::W, "tr") {
            return xml.skip(&row);
        }
        walker.count()?;
        walker.budget.check()?;
        if spans.len() > start {
            spans.push(plain(into.line()));
        }
        let mut cells = 0usize;
        xml.children(&row, |xml, cell| {
            if !cell.is(Ns::W, "tc") {
                return xml.skip(&cell);
            }
            if cells == MAX_ROW_CELLS {
                return Err(DocxError::TooLarge);
            }
            if cells > 0 {
                spans.push(plain(between));
            }
            cells += 1;
            cell_into(walker, xml, &cell, spans, Dest::Flat).map(drop)
        })
    })
}

fn plain(text: &str) -> Span {
    Span {
        text: text.to_owned(),
        ..Span::default()
    }
}
