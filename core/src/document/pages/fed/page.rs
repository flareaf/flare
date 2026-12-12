//! One page as it is built: its text, blocks and runs within the page's
//! bounds, then its links checked once it is whole (docs/guidelines/text.md
//! T4–T7; docs/guidelines/envelopes.md E1–E3; docs/guidelines/delivery.md
//! D11–D13).
//!
//! A hyperlink the document names is a link only when its whole target is
//! a T4 web address; an address written in the text is found by the same
//! scanner as a person's literal text. A word a page cut split is no
//! address on either page: its fragment at the page's start or end is
//! never scanned as one, so the action's recheck, which pages the same
//! way, finds no link there either. At most 20 a page, in text order;
//! code and a generated list marker are never a link.

use super::{FedLink, FedPage, RUN_CAP, Span};
use crate::document::PAGE_MAX_BYTES;
use crate::outcome::{TextBlock, TextRun};
use crate::text::format::MAX_BLOCKS;
use crate::text::links::{MAX_LINKS, Syntax, scan_links, web_address};

/// A page as it is built; its links name the page's named hyperlinks by
/// UTF-16 range and target, in the order they were written.
#[derive(Default)]
pub(super) struct Building {
    pub(super) text: String,
    pub(super) units: u32,
    pub(super) blocks: Vec<TextBlock>,
    pub(super) runs: usize,
    links: Vec<(u32, u32, String)>,
    /// The page starts inside a word a cut split.
    pub(super) cut_head: bool,
    /// The page ends inside a word a cut split.
    pub(super) cut_tail: bool,
    /// The generated list markers' UTF-16 ranges: never scanned.
    markers: Vec<(u32, u32)>,
}

impl Building {
    pub(super) fn empty(&self) -> bool {
        self.blocks.is_empty()
    }

    pub(super) fn sep(&self) -> &'static str {
        if self.text.is_empty() { "" } else { "\n\n" }
    }

    pub(super) fn fits(&self, sep: &str, bytes: usize, runs: usize, blocks: usize) -> bool {
        self.text.len() + sep.len() + bytes <= PAGE_MAX_BYTES
            && self.runs + runs <= RUN_CAP
            && self.blocks.len() + blocks <= MAX_BLOCKS
    }

    pub(super) fn push(&mut self, text: &str) {
        self.text.push_str(text);
        self.units += text.encode_utf16().count() as u32;
    }

    /// Appends `spans`, merging neighbours alike, as runs of the page.
    pub(super) fn runs(&mut self, spans: &[Span]) -> Vec<TextRun> {
        let mut out: Vec<TextRun> = Vec::new();
        for span in spans.iter().filter(|span| !span.text.is_empty()) {
            let start = self.units;
            self.push(&span.text);
            if span.marker {
                self.markers.push((start, self.units));
            }
            let link = span.link.as_ref().map(|to| {
                match self.links.last_mut() {
                    Some(last) if last.1 == start && *last.2 == **to => last.1 = self.units,
                    _ => self.links.push((start, self.units, to.to_string())),
                }
                self.links.len() as u32 - 1
            });
            if let Some(last) = out.last_mut().filter(|last| {
                last.end == start
                    && (last.strong, last.emphasis, last.code, last.link)
                        == (span.strong, span.emphasis, span.code, link)
            }) {
                last.end = self.units;
                continue;
            }
            out.push(TextRun {
                start,
                end: self.units,
                strong: span.strong,
                emphasis: span.emphasis,
                code: span.code,
                link,
            });
        }
        self.runs += out.len();
        out
    }

    /// The finished page: its named hyperlinks and the addresses written
    /// in its text outside code, at most 20 in text order, each placed in
    /// the runs it covers.
    pub(super) fn finish(mut self) -> FedPage {
        let mut code: Vec<(u32, u32)> = Vec::new();
        for block in &self.blocks {
            if let TextBlock::Code { start, end, .. } = block {
                code.push((*start, *end));
            }
        }
        each_runs(&mut self.blocks, |runs| {
            code.extend(
                runs.iter()
                    .filter(|run| run.code)
                    .map(|run| (run.start, run.end)),
            );
        });
        let overlaps = |start: u32, end: u32, ranges: &[(u32, u32)]| {
            ranges.iter().any(|&(from, to)| start < to && from < end)
        };
        // (start, end, destination, host, the named link's old index)
        let mut all: Vec<(u32, u32, String, String, Option<usize>)> = Vec::new();
        for (at, (start, end, to)) in self.links.iter().enumerate() {
            if let Some((_, host)) = web_address(to) {
                all.push((*start, *end, to.clone(), host, Some(at)));
            }
        }
        let named: Vec<(u32, u32)> = all.iter().map(|link| (link.0, link.1)).collect();
        for found in scan_links(&self.text, Syntax::Literal) {
            let (start, end) = (found.utf16.start, found.utf16.end);
            // A fragment of a cut word: no whitespace between it and the
            // cut at the page's start or end.
            let head =
                self.cut_head && !self.text[..found.bytes.start].contains(char::is_whitespace);
            let tail = self.cut_tail && !self.text[found.bytes.end..].contains(char::is_whitespace);
            if head
                || tail
                || overlaps(start, end, &named)
                || overlaps(start, end, &code)
                || overlaps(start, end, &self.markers)
            {
                continue;
            }
            all.push((start, end, found.destination.to_owned(), found.host, None));
        }
        all.sort_by_key(|link| link.0);
        all.truncate(MAX_LINKS);
        let mut renamed = vec![None; self.links.len()];
        let mut written = Vec::new();
        for (index, link) in all.iter().enumerate() {
            match link.4 {
                Some(old) => renamed[old] = Some(index as u32),
                None => written.push((link.0, link.1, index as u32)),
            }
        }
        each_runs(&mut self.blocks, |runs| relink(runs, &renamed, &written));
        FedPage {
            text: self.text,
            blocks: self.blocks,
            links: all
                .into_iter()
                .map(|(start, end, destination, host, _)| FedLink {
                    start,
                    end,
                    destination,
                    host,
                })
                .collect(),
        }
    }
}

/// Every run list of `blocks`: paragraphs, headings, quotes, list items,
/// table cells and alt text.
fn each_runs(blocks: &mut [TextBlock], mut each: impl FnMut(&mut Vec<TextRun>)) {
    for block in blocks {
        match block {
            TextBlock::Paragraph { runs }
            | TextBlock::Heading { runs, .. }
            | TextBlock::Quote { runs } => each(runs),
            TextBlock::List { items, .. } => items.iter_mut().for_each(|item| each(&mut item.runs)),
            TextBlock::Table { rows, .. } => rows
                .iter_mut()
                .flat_map(|row| row.cells.iter_mut())
                .for_each(|cell| each(&mut cell.runs)),
            TextBlock::Image {
                alt: Some(runs), ..
            } => each(runs),
            TextBlock::Code { .. } | TextBlock::Image { .. } | TextBlock::Omitted { .. } => {}
        }
    }
}

/// Renumbers named links and cuts runs at the addresses found in text.
fn relink(runs: &mut Vec<TextRun>, renamed: &[Option<u32>], written: &[(u32, u32, u32)]) {
    let mut out = Vec::with_capacity(runs.len());
    for mut run in runs.drain(..) {
        run.link = run
            .link
            .and_then(|old| renamed.get(old as usize).copied().flatten());
        let mut at = run.start;
        for &(start, end, index) in written
            .iter()
            .filter(|(start, end, _)| *start < run.end && run.start < *end)
        {
            let (from, to) = (start.max(run.start), end.min(run.end));
            if from > at {
                out.push(TextRun {
                    start: at,
                    end: from,
                    ..run.clone()
                });
            }
            out.push(TextRun {
                start: from,
                end: to,
                link: Some(index),
                ..run.clone()
            });
            at = to;
        }
        if at < run.end {
            out.push(TextRun { start: at, ..run });
        }
    }
    *runs = out;
}
