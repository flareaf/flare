//! A block larger than a page, cut into pages: at a space, else a
//! character, copying only each page's slice and reading the clock between
//! cuts (docs/guidelines/text.md T4–T7; docs/guidelines/envelopes.md
//! E1–E3; docs/guidelines/delivery.md D11–D13).
//!
//! A cut inside a word marks the pages on both sides of it, so neither half
//! of the word is read as an address written in the text (page.rs).

use super::{Feeder, Para, RUN_CAP, Shape, Span};
use crate::document::PAGE_MAX_BYTES;

impl Feeder {
    /// A block larger than a page, cut into pieces that each fill one. Only
    /// what goes onto a page is copied, and the clock is read between
    /// cuts. A cut inside a word marks both pages, so neither half of the
    /// word is read as an address (page.rs).
    pub(super) fn split(&mut self, para: Para) {
        let mut first = true;
        let mut piece: Vec<Span> = Vec::new();
        let (mut bytes, mut runs) = (0usize, 0usize);
        let mut head = false;
        let mut spans = para.spans.iter();
        let mut current = spans.next();
        let mut at = 0usize;
        while let Some(span) = current {
            if self.truncated || self.expire() {
                return;
            }
            let rest = &span.text[at..];
            if rest.is_empty() {
                (current, at) = (spans.next(), 0);
                continue;
            }
            let room = PAGE_MAX_BYTES - bytes;
            if runs + 1 > RUN_CAP || (rest.len() > room && !piece.is_empty() && room < 64) {
                let tail = inside_word(&piece, rest);
                self.piece(
                    &para.shape,
                    std::mem::take(&mut piece),
                    &mut first,
                    (head, tail),
                );
                (head, bytes, runs) = (tail, 0, 0);
                continue;
            }
            let take = if rest.len() > room {
                cut_at(rest, room)
            } else {
                rest.len()
            };
            piece.push(Span {
                text: rest[..take].to_owned(),
                strong: span.strong,
                emphasis: span.emphasis,
                code: span.code,
                link: span.link.clone(),
                marker: span.marker,
            });
            at += take;
            if take < rest.len() {
                let tail = inside_word(&piece, &span.text[at..]);
                self.piece(
                    &para.shape,
                    std::mem::take(&mut piece),
                    &mut first,
                    (head, tail),
                );
                (head, bytes, runs) = (tail, 0, 0);
                continue;
            }
            bytes += take;
            runs += 1;
            (current, at) = (spans.next(), 0);
        }
        if !piece.is_empty() {
            self.piece(&para.shape, piece, &mut first, (head, false));
        }
    }

    /// Places one piece of a cut block on a page of its own; `cut` says
    /// whether a word continues from the page before and onto the next.
    fn piece(&mut self, shape: &Shape, spans: Vec<Span>, first: &mut bool, cut: (bool, bool)) {
        let shape = match shape {
            Shape::Code => Shape::Code,
            shape if *first => shape.clone(),
            _ => Shape::Paragraph,
        };
        self.new_page();
        if !self.truncated {
            self.place(Para { shape, spans }, *first);
            (self.page.cut_head, self.page.cut_tail) = cut;
        }
        *first = false;
    }
}

/// The last space at or before `room`, else the last character boundary;
/// never zero.
fn cut_at(text: &str, room: usize) -> usize {
    let mut end = room.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let space = text[..end]
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map(|(at, c)| at + c.len_utf8());
    match space {
        Some(after) if after > end / 2 => after,
        _ if end > 0 => end,
        _ => text.chars().next().map_or(text.len(), char::len_utf8),
    }
}

/// Whether a cut between `piece` and `next` falls inside a word.
fn inside_word(piece: &[Span], next: &str) -> bool {
    let before = piece
        .iter()
        .rev()
        .find_map(|span| span.text.chars().next_back());
    let after = next.chars().next();
    matches!((before, after), (Some(a), Some(b)) if !a.is_whitespace() && !b.is_whitespace())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::time::Duration;

    use super::super::{Fed, Feeder, Para, Shape, Span};
    use crate::document::docx::Deadline;

    thread_local! {
        static READS: Cell<u64> = const { Cell::new(0) };
    }

    /// A clock one second later at every read.
    fn ticking() -> Duration {
        Duration::from_secs(READS.with(|reads| {
            reads.set(reads.get() + 1);
            reads.get()
        }))
    }

    #[test]
    fn a_cut_block_stops_at_the_deadline() {
        let mut feeder = Feeder::until(Deadline::On {
            now: ticking,
            at: ticking() + Duration::from_secs(3),
        });
        feeder.push(Fed::Para(Para {
            shape: Shape::Paragraph,
            spans: vec![Span {
                text: "ab ".repeat(333_000),
                ..Span::default()
            }],
        }));
        // Three cuts read the clock before the deadline; the fourth ends it.
        assert!(!feeder.wants());
        let (pages, _, truncated) = feeder.finish();
        assert!(!truncated);
        assert!(pages.len() <= 4, "{} pages", pages.len());
    }
}
