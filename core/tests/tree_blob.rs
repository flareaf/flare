//! Welcomes over the inline limit carry an encrypted ratchet-tree blob that
//! joiners read with their device signature (roadmap decision 20; delivery D21).

#![cfg(debug_assertions)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::io::{self, ErrorKind};
use std::sync::{Arc, Mutex};

use flare_core::codec::unb64url;
use flare_core::outcome::{ChatKind, Contacts, CreateGroup, GroupChange, MessageState, Messages};
use flare_core::{CellAddr, Core};
use serde::Deserialize;
use support::people::{chat_named, connect, create_account, make_account, send};
use support::{Cell, Device, Running, eventually};
use tokio::io::{
    AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, copy, copy_bidirectional,
};
use tokio::net::{TcpListener, TcpStream};

// The spike's two-member inline Welcome alone was 5,701 bytes.
const INLINE_MAX: usize = 4096;
const GROUP: &str = "Tree crew";

struct Crew {
    ann: Running,
    ben: Running,
    cy: Running,
    ann_group: String,
}

impl Crew {
    async fn start(cell: &Cell, ann_device: &Device, trace: &Trace, with_cy: bool) -> Self {
        std::fs::write(
            ann_device.dir.path().join("test-tree-inline-max"),
            INLINE_MAX.to_string(),
        )
        .unwrap();
        let ann = ann_device.start();
        create_account(&ann.core, "Ann").await;
        let ben = make_account(cell, "Ben").await;
        let cy = make_account(cell, "Cy").await;
        connect(&ann, &ben).await;
        connect(&ann, &cy).await;
        let mut ids = vec![reachable(&ann.core, "Ben").await];
        if with_cy {
            ids.push(reachable(&ann.core, "Cy").await);
        }
        trace.lock().unwrap().clear();
        let CreateGroup::Started { chat_id: ann_group } =
            ann.core.create_group(GROUP, &ids, false).await
        else {
            panic!("Ann starts a group with her selected contacts");
        };
        Self {
            ann,
            ben,
            cy,
            ann_group,
        }
    }
}

async fn reachable(core: &Core, name: &str) -> String {
    eventually(&format!("{name} is reachable"), || async {
        let Contacts::Ok { contacts } = core.contacts().await else {
            return None;
        };
        contacts
            .into_iter()
            .find_map(|row| (row.reachable && row.name.as_deref() == Some(name)).then_some(row.id))
    })
    .await
}

async fn joined(peer: &Running, people: u32) -> String {
    eventually(&format!("{GROUP} with {people} people"), || async {
        chat_named(&peer.core, GROUP)
            .await
            .filter(|chat| chat.kind == ChatKind::Group && chat.people == people)
            .map(|chat| chat.id)
    })
    .await
}

async fn heard_ann(peer: &Running, chat: &str, text: &str) {
    eventually(&format!("Ann's message {text:?} arrives"), || async {
        let Messages::Ok { messages, .. } = peer.core.messages(chat, None, None).await else {
            return None;
        };
        messages.iter().find_map(|message| {
            (message.text == text && message.state == MessageState::Received).then(|| {
                assert_eq!(
                    message
                        .sender
                        .as_ref()
                        .and_then(|sender| sender.name.as_deref()),
                    Some("Ann")
                );
            })
        })
    })
    .await;
}

#[tokio::test]
async fn a_large_welcome_sends_its_tree_as_a_blob() {
    let cell = Cell::start().await;
    let (addr, trace) = observing_cell(&cell).await;
    let ann = Device::new(&addr);
    let crew = Crew::start(&cell, &ann, &trace, true).await;
    let ben_group = joined(&crew.ben, 3).await;
    let cy_group = joined(&crew.cy, 3).await;
    assert_eq!(joined(&crew.ann, 3).await, crew.ann_group);
    assert_tree_commit(&trace);
    let text = "Hello from Ann";
    send(&crew.ann.core, &crew.ann_group, text).await;
    heard_ann(&crew.ben, &ben_group, text).await;
    heard_ann(&crew.cy, &cy_group, text).await;
}

#[tokio::test]
async fn a_member_added_later_joins_through_the_blob() {
    let cell = Cell::start().await;
    let (addr, trace) = observing_cell(&cell).await;
    let ann = Device::new(&addr);
    let crew = Crew::start(&cell, &ann, &trace, true).await;
    assert_eq!(joined(&crew.ann, 3).await, crew.ann_group);
    joined(&crew.ben, 3).await;
    joined(&crew.cy, 3).await;
    let dee = make_account(&cell, "Dee").await;
    connect(&crew.ann, &dee).await;
    let dee_id = reachable(&crew.ann.core, "Dee").await;
    trace.lock().unwrap().clear();
    assert_eq!(
        crew.ann.core.add_members(&crew.ann_group, &[dee_id]).await,
        GroupChange::Done
    );
    let dee_group = joined(&dee, 4).await;
    assert_eq!(joined(&crew.ann, 4).await, crew.ann_group);
    assert_tree_commit(&trace);
    let text = "Welcome aboard, Dee";
    send(&crew.ann.core, &crew.ann_group, text).await;
    heard_ann(&dee, &dee_group, text).await;
}

#[tokio::test]
async fn two_invitees_join_an_existing_two_member_group_through_separate_blobs() {
    let cell = Cell::start().await;
    let (addr, trace) = observing_cell(&cell).await;
    let ann = Device::new(&addr);
    let crew = Crew::start(&cell, &ann, &trace, false).await;
    assert_eq!(joined(&crew.ann, 2).await, crew.ann_group);
    joined(&crew.ben, 2).await;
    let dee = make_account(&cell, "Dee").await;
    connect(&crew.ann, &dee).await;
    let ids = [
        reachable(&crew.ann.core, "Cy").await,
        reachable(&crew.ann.core, "Dee").await,
    ];
    trace.lock().unwrap().clear();
    assert_eq!(
        crew.ann.core.add_members(&crew.ann_group, &ids).await,
        GroupChange::Done
    );
    let cy_group = joined(&crew.cy, 4).await;
    let dee_group = joined(&dee, 4).await;
    assert_eq!(joined(&crew.ann, 4).await, crew.ann_group);
    {
        let steps = trace.lock().unwrap();
        assert_eq!(steps.len(), 8, "two complete tree commits: {steps:?}");
        for commit in steps.chunks_exact(4) {
            assert_tree_steps(commit);
        }
    }
    let text = "Both new members can read this";
    send(&crew.ann.core, &crew.ann_group, text).await;
    heard_ann(&crew.cy, &cy_group, text).await;
    heard_ann(&dee, &dee_group, text).await;
}

#[tokio::test]
async fn the_welcome_had_no_tree() {
    let cell = Cell::start().await;
    let (addr, trace) = observing_cell(&cell).await;
    let ann = Device::new(&addr);
    let crew = Crew::start(&cell, &ann, &trace, true).await;
    assert_eq!(joined(&crew.ann, 3).await, crew.ann_group);
    let welcome_bytes = assert_tree_commit(&trace);
    assert!(
        welcome_bytes < INLINE_MAX,
        "decoded Welcome was {welcome_bytes} bytes, inline limit is {INLINE_MAX}"
    );
    eprintln!(
        "tree reserve 201 → complete PATCH 204 → commit 200; decoded Welcome: {welcome_bytes} bytes (limit {INLINE_MAX})"
    );
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Reserve { status: u16, bytes: usize },
    Complete { status: u16, bytes: usize },
    CommitSent,
    Commit { status: u16, welcomes: Vec<usize> },
}

type Trace = Arc<Mutex<Vec<Step>>>;

fn assert_tree_commit(trace: &Trace) -> usize {
    assert_tree_steps(&trace.lock().unwrap())
}

fn assert_tree_steps(trace: &[Step]) -> usize {
    let [
        Step::Reserve {
            status: 201,
            bytes: reserved,
        },
        Step::Complete {
            status: 204,
            bytes: stored,
        },
        Step::CommitSent,
        Step::Commit {
            status: 200,
            welcomes,
        },
    ] = trace
    else {
        panic!("expected reserve, completed upload, then accepted commit: {trace:?}");
    };
    assert!(*reserved > 0);
    assert_eq!(reserved, stored, "the complete PATCH stored the whole blob");
    let &[welcome_bytes] = welcomes.as_slice() else {
        panic!("expected one shared Welcome, got lengths {welcomes:?}");
    };
    assert!(welcome_bytes > 0);
    welcome_bytes
}

/// As in the contact tests, the followed mailbox passes straight through.
/// Observe the three finite exchanges without keeping keys, IDs, or bodies
/// in the trace. Record commit arrival separately from its response.
async fn observing_cell(cell: &Cell) -> (CellAddr, Trace) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut addr = cell.addr.clone();
    addr.base = format!("http://{}", listener.local_addr().unwrap());
    let trace = Trace::default();
    let seen = Arc::clone(&trace);
    let port = cell.port;
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(relay(stream, port, Arc::clone(&seen)));
        }
    });
    (addr, trace)
}

async fn relay(stream: TcpStream, port: u16, trace: Trace) -> io::Result<()> {
    let mut client = BufReader::new(stream);
    let mut request = String::new();
    if client.read_line(&mut request).await? == 0 {
        return Ok(());
    }
    let commit = request.starts_with("POST /v1/groups/") && request.contains("/commits ");
    if commit {
        trace.lock().unwrap().push(Step::CommitSent);
    }
    let mut upstream = BufReader::new(TcpStream::connect(("127.0.0.1", port)).await?);
    upstream.write_all(request.as_bytes()).await?;
    if request.starts_with("GET /v1/mailbox") && !request.contains("follow=false") {
        copy_bidirectional(&mut client, &mut upstream).await?;
        return Ok(());
    }

    let headers = read_headers(&mut client).await?;
    for line in headers.split_inclusive("\r\n") {
        if !line
            .split_once(':')
            .is_some_and(|(key, _)| key.eq_ignore_ascii_case("connection"))
        {
            upstream.write_all(line.as_bytes()).await?;
        }
    }
    upstream.write_all(b"Connection: close\r\n\r\n").await?;
    let len = number(&headers, "content-length");
    let mut body = (&mut client).take(len as u64);
    let welcomes = if commit {
        let mut bytes = Vec::with_capacity(len);
        body.read_to_end(&mut bytes).await?;
        upstream.write_all(&bytes).await?;
        Some(welcome_sizes(&bytes)?)
    } else {
        copy(&mut body, &mut upstream).await?;
        None
    };

    let mut response = String::new();
    upstream.read_line(&mut response).await?;
    let status = response
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or(ErrorKind::InvalidData)?;
    let reply_headers = read_headers(&mut upstream).await?;
    let observed = if request.starts_with("POST /v1/blobs ") {
        Some(Step::Reserve {
            status,
            bytes: number(&headers, "upload-length"),
        })
    } else if request.starts_with("PATCH /v1/uploads/")
        && header(&headers, "upload-complete") == Some("?1")
    {
        Some(Step::Complete {
            status,
            bytes: number(&reply_headers, "upload-offset"),
        })
    } else {
        welcomes.map(|welcomes| Step::Commit { status, welcomes })
    };
    if let Some(step) = observed {
        trace.lock().unwrap().push(step);
    }
    client.write_all(response.as_bytes()).await?;
    client.write_all(reply_headers.as_bytes()).await?;
    client.write_all(b"\r\n").await?;
    copy(&mut upstream, &mut client).await?;
    client.shutdown().await
}

async fn read_headers(stream: &mut BufReader<TcpStream>) -> io::Result<String> {
    let mut headers = String::new();
    loop {
        let start = headers.len();
        if stream.read_line(&mut headers).await? == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        if &headers[start..] == "\r\n" {
            headers.truncate(start);
            return Ok(headers);
        }
    }
}

fn header<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    headers.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

fn number(headers: &str, name: &str) -> usize {
    header(headers, name)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

fn welcome_sizes(bytes: &[u8]) -> io::Result<Vec<usize>> {
    #[derive(Deserialize)]
    struct Commit<'a> {
        #[serde(borrow)]
        welcomes: Vec<Welcome<'a>>,
    }
    #[derive(Deserialize)]
    struct Welcome<'a> {
        welcome: &'a str,
    }
    let commit: Commit<'_> = serde_json::from_slice(bytes)?;
    commit
        .welcomes
        .iter()
        .map(|item| {
            unb64url(item.welcome)
                .map(|bytes| bytes.len())
                .ok_or_else(|| ErrorKind::InvalidData.into())
        })
        .collect()
}
