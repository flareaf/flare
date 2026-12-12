//! A fed table placed on pages: cut between rows, its header rows repeated
//! at the top of each page it continues on, a row too large for a page and
//! a table wider than 64 columns drawn as paragraphs (docs/guidelines/
//! text.md T7; docs/guidelines/envelopes.md E1–E3; docs/guidelines/
//! delivery.md D11–D13). The clock is read at every row.

use super::{Cell, Feeder, MAX_TABLE_COLUMNS, Para, RUN_CAP, Shape, Span, Table, cost};
use crate::document::PAGE_MAX_BYTES;
use crate::outcome::{TableCell, TableRow, TextBlock};

pub(super) fn row_cost(row: &[Cell]) -> (usize, usize) {
    row.iter()
        .fold((row.len().saturating_sub(1), 0), |(bytes, runs), cell| {
            let (b, r) = cost(&cell.spans);
            (bytes + b, runs + r)
        })
}

/// A row as one paragraph, its cells apart by a tab.
pub(super) fn row_para(row: Vec<Cell>) -> Para {
    let mut spans = Vec::new();
    for (at, cell) in row.into_iter().enumerate() {
        if at > 0 {
            spans.push(Span {
                text: "\t".to_owned(),
                ..Span::default()
            });
        }
        spans.extend(cell.spans);
    }
    Para {
        shape: Shape::Paragraph,
        spans,
    }
}

impl Feeder {
    pub(super) fn table(&mut self, table: Table) {
        let columns = table
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|cell| 1 + usize::from(cell.span))
                    .sum::<usize>()
            })
            .max()
            .unwrap_or(0);
        if columns == 0 || columns > MAX_TABLE_COLUMNS {
            for row in table.rows {
                if self.truncated || self.expire() {
                    return;
                }
                self.para(row_para(row));
            }
            return;
        }
        // At least one body row follows the head; a head too large to
        // repeat is no head.
        let mut header = (table.header)
            .min(table.rows.len().saturating_sub(1))
            .min(usize::from(u8::MAX));
        let mut head_cost = table.rows[..header]
            .iter()
            .map(|row| row_cost(row))
            .fold((header.saturating_sub(1), 0), |(b, r), (rb, rr)| {
                (b + rb, r + rr)
            });
        if head_cost.0 > PAGE_MAX_BYTES / 2 || head_cost.1 > RUN_CAP / 2 {
            header = 0;
            head_cost = (0, 0);
        }
        let (head_bytes, head_runs) = head_cost;
        let head: Vec<Vec<Cell>> = table.rows[..header].to_vec();
        self.open_table = false;
        // The head is drawn at least once, even when no body row fits with it.
        let mut head_shown = false;
        for row in table.rows.into_iter().skip(header) {
            if self.truncated || self.expire() {
                return;
            }
            let (bytes, runs) = row_cost(&row);
            if self.open_table && self.page.fits("\n", bytes, runs, 0) {
                self.row(row);
                continue;
            }
            // A fresh table block: on this page if the head and this row
            // fit, else on the next, the head repeated.
            let need =
                |b: usize| head_bytes * usize::from(header > 0) + b + usize::from(header > 0);
            if !self
                .page
                .fits(self.page.sep(), need(bytes), head_runs + runs, 1)
            {
                self.new_page();
                if self.truncated {
                    return;
                }
            }
            if !self.page.fits("", need(bytes), head_runs + runs, 1) {
                if !head_shown {
                    head_shown = true;
                    for repeated in head.iter() {
                        self.para(row_para(repeated.clone()));
                    }
                }
                self.para(row_para(row));
                continue;
            }
            let sep = self.page.sep();
            self.page.push(sep);
            self.page.blocks.push(TextBlock::Table {
                header: header as u8,
                rows: Vec::new(),
            });
            head_shown = true;
            self.open_table = true;
            for repeated in head.iter() {
                self.row(repeated.clone());
            }
            self.row(row);
        }
    }

    /// Appends a row to the open table block.
    fn row(&mut self, row: Vec<Cell>) {
        let first = matches!(self.page.blocks.last(), Some(TextBlock::Table { rows, .. }) if rows.is_empty());
        if !first {
            self.page.push("\n");
        }
        let mut cells = Vec::with_capacity(row.len());
        for (at, cell) in row.into_iter().enumerate() {
            if at > 0 {
                self.page.push("\t");
            }
            cells.push(TableCell {
                runs: self.page.runs(&cell.spans),
                span: (cell.span > 0).then_some(cell.span),
            });
        }
        if let Some(TextBlock::Table { rows, .. }) = self.page.blocks.last_mut() {
            rows.push(TableRow { cells });
        }
    }
}
