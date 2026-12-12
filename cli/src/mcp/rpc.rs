//! Newline-delimited JSON-RPC 2.0, MCP revision 2026-07-28 (ARCHITECTURE.md
//! §6; docs/guidelines/app.md F4).

use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::timeout;

use super::host::{Advance, Host};
use super::line::{Line, Lines};
use super::log;
use super::request::{Id, Request, Work, fault};

// Keep one slot for control requests even if seven tool calls are pending.
const MAX_ACTIVE: usize = 8;
const EOF_DRAIN: Duration = Duration::from_secs(1);

pub async fn serve(
    input: impl AsyncBufRead + Unpin,
    output: impl AsyncWrite + Unpin,
    host: Host,
) -> io::Result<()> {
    // Only the writer touches stdout. Backpressure bounds queued responses;
    // a tool blocked on output still occupies one of the active slots.
    let (send, receive) = mpsc::channel(1);
    let read = read_loop(input, send, Arc::new(host));
    let write = write_loop(output, receive);
    tokio::pin!(read, write);
    tokio::select! {
        result = &mut write => result,
        result = &mut read => {
            let active = result?;
            for task in active.ids.values().filter(|task| task.tool) {
                task.handle.abort();
            }
            // Drain ready replies, but never hang on a peer that closed
            // stdin and abandoned a full stdout pipe.
            let drained = timeout(EOF_DRAIN, &mut write).await.unwrap_or(Ok(()));
            drop(active);
            drained
        }
    }
}

async fn write_loop(
    mut output: impl AsyncWrite + Unpin,
    mut receive: mpsc::Receiver<Response>,
) -> io::Result<()> {
    while let Some(response) = receive.recv().await {
        if response
            .completion
            .as_ref()
            .is_some_and(|completion| completion.cancelled.load(Ordering::Relaxed))
        {
            continue;
        }
        let mut frame = serde_json::to_vec(&response.data)?;
        frame.push(b'\n');
        output.write_all(&frame).await?;
        output.flush().await?;
        if let Some(completion) = response.completion {
            if let Some(advance) = completion.advance
                && let Some(seen) = advance.commit()
            {
                seen.await;
            }
            let _ = completion.written.send(());
        }
    }
    Ok(())
}

struct Active {
    tasks: JoinSet<Id>,
    ids: HashMap<Id, InFlight>,
}

struct InFlight {
    handle: AbortHandle,
    cancelled: Arc<AtomicBool>,
    tool: bool,
}

struct Response {
    data: Value,
    completion: Option<Completion>,
}

struct Completion {
    cancelled: Arc<AtomicBool>,
    advance: Option<Advance>,
    written: oneshot::Sender<()>,
}

async fn read_loop(
    input: impl AsyncBufRead + Unpin,
    send: mpsc::Sender<Response>,
    host: Arc<Host>,
) -> io::Result<Active> {
    let mut lines = Lines::new(input);
    let mut active = Active {
        tasks: JoinSet::new(),
        ids: HashMap::new(),
    };
    loop {
        tokio::select! {
            biased;
            Some(done) = active.tasks.join_next() => match done {
                Ok(id) => { active.ids.remove(&id); }
                Err(error) => { active.ids.retain(|_, task| task.handle.id() != error.id()); }
            },
            line = lines.next() => match line? {
                Line::End => break,
                Line::Overlong => {
                    log("invalid", None, "parse_error", Instant::now());
                    send_response(&send, fault(&Id::Null, -32700, "parse error")).await?;
                }
                Line::Complete => match Request::parse(lines.bytes()) {
                    Ok(request) => dispatch(request, &mut active, &send, &host).await?,
                    Err(response) => {
                        log("invalid", None, "invalid_request", Instant::now());
                        send_response(&send, response).await?;
                    }
                },
            }
        }
    }
    Ok(active)
}

async fn dispatch(
    request: Request,
    active: &mut Active,
    send: &mpsc::Sender<Response>,
    host: &Arc<Host>,
) -> io::Result<()> {
    let start = Instant::now();
    let Some(id) = request.id.as_ref() else {
        if request.method == "notifications/cancelled"
            && let Some(id) = cancel_id(request.params)
            && let Some(task) = active.ids.get(&id)
        {
            task.cancelled.store(true, Ordering::Relaxed);
            task.handle.abort();
            log("notifications/cancelled", None, "cancelled", start);
        }
        return Ok(());
    };
    if active.ids.contains_key(id) {
        log("invalid", None, "duplicate_id", start);
        return send_response(send, fault(&Id::Null, -32600, "duplicate request id")).await;
    }
    if active.tasks.len() >= MAX_ACTIVE {
        log("request", None, "busy", start);
        return send_response(send, fault(id, -32000, "too many active requests")).await;
    }
    if let Some(work) = request.plan(start) {
        if let Some(tool) = work.tool_name()
            && active.tasks.len() >= MAX_ACTIVE - 1
        {
            log("tools/call", Some(tool), "busy", start);
            return send_response(send, fault(work.id(), -32000, "too many active requests")).await;
        }
        spawn(active, work, send.clone(), Arc::clone(host), start);
    }
    Ok(())
}

fn spawn(
    active: &mut Active,
    work: Work,
    send: mpsc::Sender<Response>,
    host: Arc<Host>,
    start: Instant,
) {
    let id = work.id().clone();
    let task_id = id.clone();
    let tool = work.tool_name().is_some();
    let cancelled = Arc::new(AtomicBool::new(false));
    let response_cancelled = Arc::clone(&cancelled);
    let handle = active.tasks.spawn(async move {
        let prepared = work.run(&host, start).await;
        if let Ok(permit) = send.reserve().await {
            let (data, advance) = prepared.into_response();
            let (written, received) = oneshot::channel();
            permit.send(Response {
                data,
                completion: Some(Completion {
                    cancelled: response_cancelled,
                    advance,
                    written,
                }),
            });
            let _ = received.await;
        }
        task_id
    });
    active.ids.insert(
        id,
        InFlight {
            handle,
            cancelled,
            tool,
        },
    );
}

fn cancel_id(params: Value) -> Option<Id> {
    let Value::Object(mut params) = params else {
        return None;
    };
    Id::parse(params.remove("requestId")?)
}

async fn send_response(send: &mpsc::Sender<Response>, value: Value) -> io::Result<()> {
    send.send(Response {
        data: value,
        completion: None,
    })
    .await
    .map_err(|_| io::ErrorKind::BrokenPipe.into())
}
