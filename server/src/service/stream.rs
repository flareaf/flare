//! The mailbox stream (docs/guidelines/delivery.md D1, D4, D5, D6, D7, D18,
//! D19; ARCHITECTURE.md §5): one task per open response writes a line for
//! each item, in order, then follows what arrives, and says `reset` where
//! items it had not reached were deleted. A followed stream holds a place
//! on its mailbox and takes its wake-up before it reads, so an item queued
//! while it reads is not missed; a drain holds a place among the drains.
//! It never looks inside an item, and it ends when the server is told to
//! stop, when its device is removed, when the device's credential ends,
//! when a newer stream takes its place and when its reader takes nothing
//! for a minute. What waits for a slow reader is bounded in bytes, and so
//! is the number of bodies a mailbox has alive: a body the connection still
//! holds outlives the stream that filled it.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Bytes;
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_stream::Stream;

use crate::address::DeviceId;
use crate::api::delivery::mailbox::MailboxLine;
use crate::auth::tokens::b64;
use crate::error::{ApiError, ApiResult};
use crate::refusal;
use crate::state::AppState;
use crate::store::StoreError;
use crate::store::mailbox::{MailboxItem, Page};
use crate::waiters::{Parked, Place};

/// How long a stream stays silent before it says it is alive (D7).
pub const PING_EVERY: Duration = Duration::from_secs(25);
/// What one read takes: the stream holds a megabyte of ciphertext and one
/// item at most, however full the mailbox is and however slow its reader.
const PAGE: Page = Page {
    items: 100,
    bytes: 1 << 20,
};
/// The most followed streams one mailbox has. One more takes the place of
/// the oldest (D18).
pub const MAX_FOLLOWED: usize = 4;
/// The most drains one mailbox has open, counted apart from followed
/// streams. One more ends the oldest: a drain nobody reads holds its lines
/// in memory until its connection goes (D18).
pub const MAX_DRAINS: usize = 2;
/// How long a line waits for room when the reader takes nothing (D18).
pub const SEND_WITHIN: Duration = Duration::from_secs(60);
/// How many lines may wait for a slow reader before the task waits too.
pub const BUFFERED: usize = 16;
/// How many bytes of lines may wait for a slow reader: a line larger than
/// this waits alone.
pub const BUFFERED_BYTES: usize = 2 << 20;
/// The most response bodies a mailbox has alive, displaced ones included:
/// a reader that takes a little at a time keeps its connection, and with it
/// what its body still holds (D18).
pub const MAX_BODIES: usize = MAX_FOLLOWED + MAX_DRAINS;
/// How often a stream that stays open writes its device's `last_seen_at`.
const SEEN_EVERY_SECS: i64 = 3600;

/// One line of the body, or why the body broke.
pub type Line = Result<Bytes, io::Error>;

/// Whose mailbox a stream reads.
pub struct Reader {
    pub device_id: DeviceId,
    pub mailbox_id: i64,
}

/// A body's lines, each with the room it takes until the body hands it on.
/// It holds a place among the mailbox's bodies until it ends or is dropped.
pub struct Lines {
    rx: Receiver<(Line, OwnedSemaphorePermit)>,
    place: Option<Place<i64>>,
}

impl Stream for Lines {
    type Item = Line;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Line>> {
        let next = self.rx.poll_recv(cx);
        if let Poll::Ready(None) = next {
            self.place = None;
        }
        next.map(|taken| taken.map(|(line, _room)| line))
    }
}

/// Where a stream's task writes: lines, and the bytes they may take.
struct Out {
    tx: Sender<(Line, OwnedSemaphorePermit)>,
    room: Arc<Semaphore>,
}

impl Out {
    /// Hands the reader one line. False when the stream is over: the reader
    /// is gone, or it took nothing for `SEND_WITHIN` (D18). The body then
    /// ends after the lines already waiting, and the reader connects again
    /// with the last number it has.
    async fn send(&self, what: &MailboxLine) -> bool {
        let line = line(what);
        let size = line.as_ref().map_or(1, Bytes::len).min(BUFFERED_BYTES);
        let room = u32::try_from(size).unwrap_or(u32::MAX);
        let sent = async {
            let room = self.room.clone().acquire_many_owned(room).await.ok()?;
            self.tx.send((line, room)).await.ok()
        };
        matches!(tokio::time::timeout(SEND_WITHIN, sent).await, Ok(Some(())))
    }

    async fn closed(&self) {
        self.tx.closed().await;
    }
}

/// The lines of a mailbox, as a response body takes them. `since_seq` is
/// the last number the reader has; `follow` keeps the stream open once it
/// has caught up. 429 when the mailbox has `MAX_BODIES` bodies alive.
pub fn open(
    app: AppState,
    reader: Reader,
    since_seq: Option<u64>,
    follow: bool,
) -> ApiResult<Lines> {
    open_with(app, reader, since_seq, follow, PING_EVERY)
}

/// The same, with the silence before a ping chosen by the caller: a test
/// does not wait 25 seconds for one.
pub fn open_with(
    app: AppState,
    reader: Reader,
    since_seq: Option<u64>,
    follow: bool,
    ping_every: Duration,
) -> ApiResult<Lines> {
    let place = app.bodies.take(reader.mailbox_id, MAX_BODIES);
    let place = place.ok_or(ApiError::RateLimited {
        // A place is given back when a stream ends, and nothing says when.
        refusal: refusal::TOO_MANY_STREAMS,
        retry_after: 1,
    })?;
    let (tx, rx) = mpsc::channel(BUFFERED);
    let tx = Out {
        tx,
        room: Arc::new(Semaphore::new(BUFFERED_BYTES)),
    };
    let closing = app.closing.clone();
    // Every stream holds one place on its mailbox from here until its task
    // ends. A followed stream's place is in `streams`, so `is_open` is true
    // for exactly the readers that will be told of the next item; a
    // drain's is in `drains` and is never woken. Places are taken in the
    // order streams are opened, and one too many takes the oldest's (D18).
    let parked = if follow {
        app.streams.park_within(reader.mailbox_id, MAX_FOLLOWED)
    } else {
        app.drains.park_within(reader.mailbox_id, MAX_DRAINS)
    };
    // When the handler wrote `last_seen_at`: the hour to the next write
    // counts from here, not from when the task first runs.
    let opened = app.clock.unix();
    tokio::spawn(async move {
        // A stop, and a newer stream taking this one's place, end the
        // stream wherever it is, with no line of their own: the reader
        // sees the body close and connects again. They are looked at
        // first, so a reader that frees room does not buy more lines.
        let followed = follow.then_some(&parked);
        tokio::select! {
            biased;
            () = closing.begun() => {}
            () = parked.displaced() => {}
            () = run(app, reader, since_seq, followed, ping_every, tx, opened) => {}
        }
    });
    Ok(Lines {
        rx,
        place: Some(place),
    })
}

/// Writes lines until the reader is gone or takes nothing for
/// `SEND_WITHIN`, the mailbox is drained and not followed, the device may
/// no longer read, or storage fails. After a failure the reader connects
/// again with the last number it has.
async fn run(
    app: AppState,
    reader: Reader,
    since: Option<u64>,
    parked: Option<&Parked<i64>>,
    ping_every: Duration,
    tx: Out,
    opened: i64,
) {
    let Reader {
        device_id,
        mailbox_id,
    } = reader;
    let held = match app.store.held(mailbox_id).await {
        Ok(held) => held,
        Err(error) => return failed(&error),
    };
    // The first number this reader can still be given. Its place is gone
    // when items after it were deleted unread, and it never was one when
    // the mailbox has not reached it: a mailbox restored from its copy, or
    // a number kept from another mailbox (D6). `since` is any number a
    // client sent, so the sum must not wrap.
    let first = held.oldest.unwrap_or(held.next);
    // A reader that names no number starts at what is held.
    let mut cursor = since.unwrap_or(first.saturating_sub(1));
    if let Some(since) = since
        && (since.saturating_add(1) < first || since >= held.next)
    {
        if !tx.send(&MailboxLine::Reset).await {
            return;
        }
        cursor = first - 1;
    }
    let mut seen = opened;
    loop {
        // Taken before the read (D5): an item queued while this turn reads
        // wakes the wait at the end of the turn.
        let woken = parked.map(Parked::woken);
        let now = app.clock.unix();
        if now - seen >= SEEN_EVERY_SECS {
            if let Err(error) = app.store.device_seen(device_id.clone(), now).await {
                return failed(&error);
            }
            seen = now;
        }
        let batch = match app.store.read_after(mailbox_id, cursor, PAGE, now).await {
            Ok(batch) => batch,
            Err(error) => return failed(&error),
        };
        for item in batch.items {
            // Numbers have no gaps (D1): one here is items deleted unread
            // while this stream was behind them, by a full mailbox or the
            // sweep (D19, D3), and the reader is told so (D6).
            if item.seq != cursor + 1 && !tx.send(&MailboxLine::Reset).await {
                return;
            }
            cursor = item.seq;
            if !tx.send(&to_line(item)).await {
                return;
            }
        }
        if batch.more {
            continue;
        }
        let Some(woken) = woken else {
            // Drained and not followed. Whether the reader is still there
            // no longer matters.
            tx.send(&MailboxLine::End).await;
            return;
        };
        tokio::select! {
            () = woken => {}
            () = tokio::time::sleep(ping_every) => {
                if !tx.send(&MailboxLine::Ping).await {
                    return;
                }
            }
            () = tx.closed() => return,
        }
    }
}

/// Why a stream ends early. `NotFound` is the store saying the device may
/// no longer read (removed, or its credential ended): that is no fault and
/// is not logged. Anything else is storage failing; the line carries the
/// error's text and nothing about the mailbox (D4).
fn failed(error: &StoreError) {
    if !matches!(error, StoreError::NotFound) {
        tracing::error!(%error, "mailbox stream");
    }
}

/// An item as the stream carries it: the ciphertext as base64url, unread
/// (D4).
fn to_line(item: MailboxItem) -> MailboxLine {
    MailboxLine::Item {
        seq: item.seq,
        kind: item.kind,
        group_id: item.group_id,
        ciphertext: b64(&item.ciphertext),
    }
}

/// One JSON value and a line feed.
fn line(line: &MailboxLine) -> Line {
    let mut bytes = serde_json::to_vec(line).map_err(io::Error::other)?;
    bytes.push(b'\n');
    Ok(Bytes::from(bytes))
}
