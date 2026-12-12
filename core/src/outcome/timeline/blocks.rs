//! Formatted text as blocks of runs over a source: a message's v1 or
//! software projection, and a document page's (docs/guidelines/text.md
//! T5–T7; docs/guidelines/envelopes.md E1–E3; docs/guidelines/delivery.md
//! D11–D13).
//!
//! T5 holds for messages and long form: no tables, no images. The table,
//! image and omitted kinds and a list item's depth and marker appear only
//! on a DOCX page that core parsed on this device (T7).

use serde::Serialize;

/// A run of formatted text: a UTF-16 range of the text it was read from,
/// drawn as text with these styles, never as markup. `link` is the index of
/// a link in the same projection's links.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TextRun {
    pub start: u32,
    pub end: u32,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub strong: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub emphasis: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub code: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<u32>,
}

/// One item of a list; `number` as written for an ordered list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ListItem {
    pub number: Option<u32>,
    pub runs: Vec<TextRun>,
    /// DOCX pages only: how deep the item is nested, 0 to 8 (T7).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depth: Option<u8>,
    /// DOCX pages only: the marker the document numbers it with, as text,
    /// such as `3.(b)` or `iv.` (T7); at most 32 bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub marker: Option<String>,
}

impl ListItem {
    /// A v1 item: as written, no depth or marker.
    pub fn v1(number: Option<u32>, runs: Vec<TextRun>) -> Self {
        Self {
            number,
            runs,
            depth: None,
            marker: None,
        }
    }
}

/// One cell of a DOCX table; `span` is the columns it covers past one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TableCell {
    pub runs: Vec<TextRun>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<u8>,
}

/// One row of a DOCX table.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TableRow {
    pub cells: Vec<TableCell>,
}

/// What a DOCX page leaves out, said by the reader's own words (T7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Omitted {
    /// An OLE or ActiveX object.
    Object,
    /// A chart or SmartArt.
    Chart,
    /// An equation.
    Equation,
    /// An embedded or linked part of another document.
    Content,
}

/// A block of formatted text. A code block is the UTF-16 range of its
/// lines between the fences, drawn as written and never run, with the
/// language its opening fence names, if any: the reading device may
/// colour it, and an unknown or absent one is drawn plain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum TextBlock {
    Paragraph {
        runs: Vec<TextRun>,
    },
    Heading {
        level: u8,
        runs: Vec<TextRun>,
    },
    Quote {
        runs: Vec<TextRun>,
    },
    List {
        ordered: bool,
        items: Vec<ListItem>,
    },
    Code {
        start: u32,
        end: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        language: Option<String>,
    },
    /// DOCX pages only: rows of cells, the first `header` of them header
    /// rows, repeated at the top of a page the table continues on.
    Table {
        header: u8,
        rows: Vec<TableRow>,
    },
    /// DOCX pages only: an embedded PNG or JPEG, by its place in the
    /// document's image table, absent when it cannot be shown; its size in
    /// CSS pixels and its alt text as runs of the page.
    Image {
        #[serde(skip_serializing_if = "Option::is_none")]
        image: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        width: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        height: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        alt: Option<Vec<TextRun>>,
    },
    /// DOCX pages only: something not shown, named by the reader.
    Omitted {
        what: Omitted,
    },
}
