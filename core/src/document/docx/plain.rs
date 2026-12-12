//! A DOCX's pages as plain text for an agent: the same words the pages
//! hold, marked the way a person writes them in a message, with each
//! page's start (docs/guidelines/text.md T2, T7; docs/guidelines/agents.md
//! A12; docs/guidelines/envelopes.md E1–E3; docs/guidelines/delivery.md
//! D11–D13).
//!
//! Headings carry `#` for their level, list items their marker and
//! indentation, quotes `> `, code a fence, tables `| a | b |` rows, a
//! picture `[image: alt]` and anything omitted `[object not shown]`.

use super::{Docx, DocxPage};
use crate::outcome::{Omitted, TextBlock, TextRun};

/// The whole document, and where each page starts in it, from page 1.
pub fn plain(docx: &Docx) -> (String, Vec<(u32, usize)>) {
    let mut out = String::new();
    let mut starts = Vec::with_capacity(docx.pages.len());
    for (number, page) in docx.pages.iter().enumerate() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        starts.push((number as u32 + 1, out.len()));
        page_text(page, &mut out);
    }
    (out, starts)
}

fn page_text(page: &DocxPage, out: &mut String) {
    let units: Vec<u16> = page.text.encode_utf16().collect();
    let words = |runs: &[TextRun]| -> String {
        runs.iter()
            .map(|run| {
                let (start, end) = (run.start as usize, run.end as usize);
                String::from_utf16_lossy(units.get(start..end).unwrap_or_default())
            })
            .collect()
    };
    let mut first = true;
    for block in &page.blocks {
        let text = match block {
            TextBlock::Paragraph { runs } => words(runs),
            TextBlock::Heading { level, runs } => {
                format!("{} {}", "#".repeat(usize::from(*level)), words(runs))
            }
            TextBlock::Quote { runs } => format!("> {}", words(runs).replace('\n', "\n> ")),
            TextBlock::List { ordered, items } => items
                .iter()
                .map(|item| {
                    let indent = "  ".repeat(usize::from(item.depth.unwrap_or(0)));
                    let marker = item
                        .marker
                        .clone()
                        .unwrap_or_else(|| if *ordered { "1.".into() } else { "-".into() });
                    format!("{indent}{marker} {}", words(&item.runs))
                })
                .collect::<Vec<_>>()
                .join("\n"),
            TextBlock::Code { start, end, .. } => {
                let code = String::from_utf16_lossy(
                    units
                        .get(*start as usize..*end as usize)
                        .unwrap_or_default(),
                );
                format!("```\n{code}\n```")
            }
            TextBlock::Table { header, rows } => {
                let mut lines = Vec::with_capacity(rows.len() + 1);
                for (at, row) in rows.iter().enumerate() {
                    let cells: Vec<String> = row
                        .cells
                        .iter()
                        .map(|cell| words(&cell.runs).replace('\n', " ").replace('|', "\\|"))
                        .collect();
                    lines.push(format!("| {} |", cells.join(" | ")));
                    if at + 1 == usize::from(*header) {
                        let rule = vec!["---"; row.cells.len()].join(" | ");
                        lines.push(format!("| {rule} |"));
                    }
                }
                lines.join("\n")
            }
            TextBlock::Image { alt, .. } => match alt {
                Some(alt) => format!("[image: {}]", words(alt)),
                None => "[image]".to_owned(),
            },
            TextBlock::Omitted { what } => format!(
                "[{} not shown]",
                match what {
                    Omitted::Object => "object",
                    Omitted::Chart => "chart",
                    Omitted::Equation => "equation",
                    Omitted::Content => "content",
                }
            ),
        };
        if !first {
            out.push_str("\n\n");
        }
        first = false;
        out.push_str(&text);
    }
}
