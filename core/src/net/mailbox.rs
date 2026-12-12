//! The mailbox stream as a reader sees it: NDJSON lines of `item`, `ping`,
//! `reset` and `end`, read as they arrive, with a reader that hears nothing
//! for longer than the cell's ping interval treating the connection as dead
//! (docs/guidelines/delivery.md D6, D7, D18; ARCHITECTURE.md §5).

use std::time::Duration;

use futures_util::StreamExt;
use serde::Deserialize;
use tokio::time::{Instant, timeout_at};

use super::NetError;
use crate::codec::unb64url;

/// The cell pings every 25 seconds; past this, the connection is dead.
const SILENCE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Message,
    Commit,
    Welcome,
    Request,
    /// The cell's notice that a room's engagement invite was declined or
    /// expired: plain JSON `{"selector", "state"}` (receive/seat.rs).
    Seat,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub seq: u64,
    pub kind: Kind,
    pub group_id: Option<String>,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Line {
    Item(Item),
    Ping,
    /// Items were deleted before this device read them.
    Reset,
    End,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Wire {
    Item {
        seq: u64,
        kind: Kind,
        group_id: Option<String>,
        ciphertext: String,
    },
    Ping,
    Reset,
    End,
}

fn parse(line: &[u8]) -> Result<Line, NetError> {
    let wire: Wire = serde_json::from_slice(line).map_err(|_| NetError::Unexpected)?;
    Ok(match wire {
        Wire::Item {
            seq,
            kind,
            group_id,
            ciphertext,
        } => Line::Item(Item {
            seq,
            kind,
            group_id,
            bytes: unb64url(&ciphertext).ok_or(NetError::Unexpected)?,
        }),
        Wire::Ping => Line::Ping,
        Wire::Reset => Line::Reset,
        Wire::End => Line::End,
    })
}

/// An open mailbox body, read line by line.
pub struct Stream {
    body: futures_util::stream::BoxStream<'static, reqwest::Result<bytes::Bytes>>,
    buffer: Vec<u8>,
    deadline: Instant,
}

impl Stream {
    pub fn new(response: reqwest::Response) -> Stream {
        Stream {
            body: response.bytes_stream().boxed(),
            buffer: Vec::new(),
            deadline: Instant::now() + SILENCE,
        }
    }

    /// The next line; `Ok(None)` when the body closed. A silence longer
    /// than a minute is `Unreachable`.
    pub async fn next(&mut self) -> Result<Option<Line>, NetError> {
        loop {
            if let Some(at) = self.buffer.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=at).collect();
                let line = &line[..line.len() - 1];
                if line.is_empty() {
                    continue;
                }
                return parse(line).map(Some);
            }
            match timeout_at(self.deadline, self.body.next()).await {
                Err(_) => return Err(NetError::Unreachable),
                Ok(None) => return Ok(None),
                Ok(Some(Err(_))) => return Err(NetError::Unreachable),
                Ok(Some(Ok(chunk))) => {
                    if !chunk.is_empty() {
                        self.deadline = Instant::now() + SILENCE;
                        self.buffer.extend_from_slice(&chunk);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use futures_util::stream;
    use tokio::time::{sleep, timeout};

    #[tokio::test(start_paused = true)]
    async fn silence_deadline_survives_cancelled_reads_and_refreshes_on_partial_line() {
        let partial_line = stream::once(async {
            sleep(Duration::from_secs(45)).await;
            Ok(Bytes::from_static(b"{"))
        });
        let mut mailbox = Stream {
            body: partial_line.chain(stream::pending()).boxed(),
            buffer: Vec::new(),
            deadline: Instant::now() + SILENCE,
        };

        // The five tick wakes cancel reads at 20, 40, 60, 80 and 100 s.
        // The partial line keeps the stream alive past the first deadline.
        for _ in 0..5 {
            assert!(
                timeout(Duration::from_secs(20), mailbox.next())
                    .await
                    .is_err()
            );
        }
        // The last received byte was at 45 s, so the stream expires at 105 s,
        // before the next tick can cancel the read.
        assert!(matches!(
            timeout(Duration::from_secs(6), mailbox.next()).await,
            Ok(Err(NetError::Unreachable))
        ));
    }
}
