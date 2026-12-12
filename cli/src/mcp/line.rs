//! Bounded MCP stdin framing (ARCHITECTURE.md §6; docs/guidelines/app.md F4).

use std::io;

use tokio::io::{AsyncBufRead, AsyncBufReadExt};

const MAX_LINE: usize = 4 * 1024 * 1024;

pub enum Line {
    Complete,
    Overlong,
    End,
}

pub struct Lines<R> {
    input: R,
    bytes: Vec<u8>,
    oversized: bool,
    complete: bool,
}

impl<R: AsyncBufRead + Unpin> Lines<R> {
    pub fn new(input: R) -> Self {
        Self {
            input,
            bytes: Vec::new(),
            oversized: false,
            complete: false,
        }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub async fn next(&mut self) -> io::Result<Line> {
        if self.complete {
            self.bytes.clear();
            self.oversized = false;
            self.complete = false;
        }
        loop {
            // Retain incomplete progress when select! reaps a request
            // and cancels a pending fill_buf.
            let incoming = self.input.fill_buf().await?;
            if incoming.is_empty() {
                return Ok(if self.bytes.is_empty() && !self.oversized {
                    Line::End
                } else {
                    self.finish()
                });
            }
            let newline = incoming.iter().position(|&byte| byte == b'\n');
            let len = newline.unwrap_or(incoming.len());
            if !self.oversized {
                let total = self.bytes.len() + len;
                if total > MAX_LINE {
                    self.oversized = true;
                } else {
                    if total > self.bytes.capacity() {
                        let capacity = total.max(self.bytes.capacity() * 2).min(MAX_LINE);
                        self.bytes.reserve_exact(capacity - self.bytes.len());
                    }
                    self.bytes.extend_from_slice(&incoming[..len]);
                }
            }
            self.input.consume(len + usize::from(newline.is_some()));
            if newline.is_some() {
                return Ok(self.finish());
            }
        }
    }

    fn finish(&mut self) -> Line {
        self.complete = true;
        if self.oversized {
            Line::Overlong
        } else {
            Line::Complete
        }
    }
}
