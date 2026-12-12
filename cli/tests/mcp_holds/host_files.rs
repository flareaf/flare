//! Files of any size the cell stores, named inside the operator's root: a
//! held one opens whole for its sponsor first, a direct one that outlives
//! its call reports on wait (ARCHITECTURE.md §6; docs/guidelines/agents.md
//! A1, A11; docs/guidelines/delivery.md D11–D13; app.md F4).

use std::os::unix::fs::symlink;
use std::path::Path;
use std::time::Duration;

use flare_core::Core;
use flare_core::codec::sha256;
use flare_core::outcome::{
    DownloadAttachment, FileLine, HeldContent, Messages, NeedsYou, NeedsYouItem, Roles, Verdict,
    WithoutAsking,
};
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};

use crate::pair::{Grouped, Paired, ROLES};
use crate::pairing_fixture::Sponsor;
use crate::process::{MCP, Mcp, data, error_code, private_chat};
use crate::sponsor_hold;
use crate::support::{Cell, Terminal};

const MIB: usize = 1024 * 1024;
const TYPE: &str = "application/octet-stream";
const FILES: Roles = Roles {
    send_files: true,
    ..ROLES
};

fn media_cell(extra: &[(&str, &str)]) -> Cell {
    let mut env = vec![
        ("FLARE_MEDIA", "on"),
        ("FLARE_BLOB_MIN_FREE_BYTES", "1"),
        ("FLARE_BLOB_RETENTION", "keep"),
    ];
    env.extend_from_slice(extra);
    Cell::start_with(&env)
}

/// A private root apart from the account, holding `name` of `size` bytes.
fn root(name: &str, size: usize) -> (tempfile::TempDir, Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    let bytes: Vec<u8> = (0..size).map(|at| (at % 251) as u8).collect();
    std::fs::write(dir.path().join(name), &bytes).unwrap();
    (dir, bytes)
}

fn with_files(terminal: &Terminal, dir: &Path) -> Mcp {
    let mut args = MCP.to_vec();
    let path = dir.to_str().unwrap();
    args.extend(["--files", path]);
    Mcp::start(terminal, &args)
}

fn staged(terminal: &Terminal) -> usize {
    let dir = terminal
        .dir
        .path()
        .join("agents/deploybot/blobs/agent-outgoing");
    std::fs::read_dir(dir).map_or(0, |entries| entries.count())
}

async fn within<T, F: Future<Output = Option<T>>>(seconds: u64, mut probe: impl FnMut() -> F) -> T {
    timeout(Duration::from_secs(seconds), async {
        loop {
            if let Some(found) = probe().await {
                return found;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the file did not settle in time")
}

/// The plaintext a device holds once it downloads `message`'s file.
async fn plain(core: &Core, chat: &str, message: &str) -> Vec<u8> {
    core.server_info().await;
    assert!(matches!(
        core.download_attachment(chat, message, 0).await,
        DownloadAttachment::Queued | DownloadAttachment::Cached
    ));
    let source = within(60, || async { core.media_source(chat, message, 0).await }).await;
    let mut bytes = Vec::new();
    source.copy_plain(&mut bytes).unwrap();
    bytes
}

/// The message in `chat` carrying a file of `size` bytes.
async fn file_message(core: &Core, chat: &str, size: u64) -> String {
    within(90, || async {
        let Messages::Ok { messages, .. } = core.messages(chat, None, None).await else {
            return None;
        };
        messages
            .into_iter()
            .find(|row| {
                row.attachments
                    .first()
                    .is_some_and(|file| file.size == size)
            })
            .map(|row| row.id)
    })
    .await
}

/// The verdict on `send_id`, however long the file takes.
async fn verdict(host: &mut Mcp, send_id: &str) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(150);
    while tokio::time::Instant::now() < deadline {
        let page = host
            .tool("messages_wait", json!({"timeout_seconds":5}))
            .await;
        let found = data(&page)["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["verdict"]["send_id"] == send_id)
            .map(|row| row["verdict"].clone());
        if let Some(found) = found {
            return found;
        }
    }
    panic!("no verdict on the file");
}

#[tokio::test]
async fn attachment_send_streams_a_24_mib_host_file_and_holds_it_whole() {
    let cell = media_cell(&[]);
    let (group, host, chat) = Grouped::start(&cell, FILES).await;
    host.finish().await;
    let (dir, bytes) = root("launch.bin", 24 * MIB);
    let mut host = with_files(&group.pairing.terminal, dir.path());
    private_chat(&mut host).await;
    let args = json!({"conversation_id":chat,"path":"launch.bin","media_type":TYPE});
    let held = data(&host.tool("attachment_send", args).await).clone();
    assert_eq!(held["state"], "held");
    let send_id = held["send_id"].as_str().unwrap().to_owned();
    let size = bytes.len() as u64;
    let file = FileLine {
        name: "launch.bin".into(),
        media_type: TYPE.into(),
        size,
    };
    let content = HeldContent::Media {
        files: vec![file],
        caption: None,
    };
    let approval = sponsor_hold(&group, content).await;
    let sponsor = &group.pairing.sponsor.core;
    let (room, copy) = within(60, || async {
        let NeedsYou::List { items } = sponsor.needs_you().await else {
            return None;
        };
        items.into_iter().find_map(|item| match item {
            NeedsYouItem::HeldSend {
                send_id, review, ..
            } if send_id == approval => review.map(|at| (at.chat_id, at.message_id)),
            _ => None,
        })
    })
    .await;
    // What the sponsor opens is the exact file.
    assert_eq!(sha256(&plain(sponsor, &room, &copy).await), sha256(&bytes));
    assert_eq!(
        sponsor.approve_send(&approval, WithoutAsking::NotYet).await,
        Verdict::Sent
    );
    assert_eq!(verdict(&mut host, &send_id).await["sent"], true);
    let peer = &group.peer.core;
    let received = file_message(peer, &group.peer_group, size).await;
    assert_eq!(
        sha256(&plain(peer, &group.peer_group, &received).await),
        sha256(&bytes)
    );

    // An existing name is refused once the attachment is known.
    let taken =
        json!({"conversation_id":chat,"message_id":send_id,"index":0,"save_to":"launch.bin"});
    assert_eq!(
        error_code(&host.tool("attachment_get", taken).await),
        "file_refused"
    );
    let save = json!({"conversation_id":chat,"message_id":send_id,"index":0,"save_to":"back.bin"});
    let saved = data(&host.tool("attachment_get", save).await).clone();
    assert_eq!(saved["saved"], json!({"path":"back.bin","size":size}));
    assert_eq!(
        saved["info"]["name"],
        json!({"untrusted_text":"launch.bin"})
    );
    let back = std::fs::read(dir.path().join("back.bin")).unwrap();
    assert_eq!(sha256(&back), sha256(&bytes));
    assert_eq!(staged(&group.pairing.terminal), 0);
    let log = host.finish().await;
    for private in [
        "launch.bin",
        "back.bin",
        &size.to_string(),
        dir.path().to_str().unwrap(),
    ] {
        assert!(!log.contains(private), "the log names a file");
    }
}

#[tokio::test]
async fn host_paths_stay_inside_the_files_root() {
    // Media on: a send's own checks come before anything its path names.
    let cell = media_cell(&[]);
    let pairing = Paired::approve(&cell, Sponsor::start(&cell).await, FILES, vec![]).await;
    let mut host = Mcp::start(&pairing.terminal, MCP);
    let room = private_chat(&mut host).await;
    let send = |path: &str| json!({"conversation_id":room,"path":path,"media_type":TYPE});
    assert_eq!(
        error_code(&host.tool("attachment_send", send("a.bin")).await),
        "files_off"
    );
    let get = json!({"conversation_id":room,"message_id":"m","index":0,"save_to":"a.bin"});
    assert_eq!(
        error_code(&host.tool("attachment_get", get).await),
        "files_off"
    );
    host.finish().await;

    let (dir, _) = root("taken.bin", 8);
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret"), b"key").unwrap();
    symlink(outside.path().join("secret"), dir.path().join("link")).unwrap();
    // A parent symlink that stays inside the root is refused as well.
    std::fs::create_dir(dir.path().join("docs")).unwrap();
    std::fs::write(dir.path().join("docs/real.bin"), b"x").unwrap();
    symlink(dir.path().join("docs"), dir.path().join("inner")).unwrap();
    let fifo = dir.path().join("fifo");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let mut host = with_files(&pairing.terminal, dir.path());
    let room = private_chat(&mut host).await;
    let send = |path: &str| json!({"conversation_id":room,"path":path,"media_type":TYPE});
    let escape = outside.path().join("secret");
    for path in [
        "../secret",
        "link",
        "fifo",
        "inner/real.bin",
        "missing.bin",
        escape.to_str().unwrap(),
    ] {
        let refused = host.tool("attachment_send", send(path)).await;
        assert_eq!(error_code(&refused), "file_refused", "{path}");
    }
    // An unknown conversation is that, whatever the path names.
    let elsewhere = json!({"conversation_id":"nope","path":"missing.bin","media_type":TYPE});
    assert_eq!(
        error_code(&host.tool("attachment_send", elsewhere).await),
        "no_such_conversation"
    );
    // The attachment comes first: an unknown message is that, whatever the
    // destination, and nothing is made there.
    let get = json!({"conversation_id":room,"message_id":"m","index":0,"save_to":"taken.bin"});
    assert_eq!(
        error_code(&host.tool("attachment_get", get).await),
        "no_such_message"
    );
    assert_eq!(
        std::fs::read(dir.path().join("taken.bin")).unwrap().len(),
        8
    );
    // A root inside the account directory is refused at startup.
    let inside = pairing.terminal.dir.path().join("agents");
    let mut args = MCP.to_vec();
    args.extend(["--files", inside.to_str().unwrap()]);
    let refused = crate::pairing_fixture::command(&pairing.terminal, &args)
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(2));
    let log = host.finish().await;
    assert!(!log.contains("secret") && !log.contains(dir.path().to_str().unwrap()));
}

#[tokio::test]
async fn a_send_its_role_refuses_is_not_allowed_whatever_the_path() {
    let cell = media_cell(&[]);
    let pairing = Paired::approve(&cell, Sponsor::start(&cell).await, ROLES, vec![]).await;
    let (dir, _) = root("real.bin", 8);
    let mut host = with_files(&pairing.terminal, dir.path());
    let room = private_chat(&mut host).await;
    // Without send_files, the answer never says what the filesystem holds.
    for path in ["real.bin", "missing.bin", "../outside.bin"] {
        let args = json!({"conversation_id":room,"path":path,"media_type":TYPE});
        let refused = host.tool("attachment_send", args).await;
        assert_eq!(error_code(&refused), "not_allowed", "{path}");
    }
    host.finish().await;
    // With no root, no path is looked at at all: files_off comes first.
    let mut host = Mcp::start(&pairing.terminal, MCP);
    let room = private_chat(&mut host).await;
    let args = json!({"conversation_id":room,"path":"real.bin","media_type":TYPE});
    assert_eq!(
        error_code(&host.tool("attachment_send", args).await),
        "files_off"
    );
    host.finish().await;
}

#[tokio::test]
async fn a_too_large_file_is_refused_before_staging_with_the_limit() {
    let cell = media_cell(&[("FLARE_MAX_BLOB_BYTES", "1048576")]);
    let pairing = Paired::approve(&cell, Sponsor::start(&cell).await, FILES, vec![]).await;
    let (dir, _) = root("big.bin", 2 * MIB);
    let mut host = with_files(&pairing.terminal, dir.path());
    let room = private_chat(&mut host).await;
    let args = json!({"conversation_id":room,"path":"big.bin","media_type":TYPE});
    let refused = host.tool("attachment_send", args).await;
    assert_eq!(error_code(&refused), "too_large");
    let max = refused["structuredContent"]["max_bytes"].as_u64().unwrap();
    assert!(max > 1_000_000 && max < 1_048_576);
    assert_eq!(staged(&pairing.terminal), 0);
    // The largest size it names is sent.
    std::fs::write(dir.path().join("fits.bin"), vec![7u8; max as usize]).unwrap();
    let args = json!({"conversation_id":room,"path":"fits.bin","media_type":TYPE});
    assert_eq!(
        data(&host.tool("attachment_send", args).await)["state"],
        "sent"
    );
    host.finish().await;
}

#[tokio::test]
async fn a_direct_file_send_that_outlasts_the_deadline_reports_on_wait() {
    let mut cell = media_cell(&[]);
    let pairing = Paired::approve(&cell, Sponsor::start(&cell).await, FILES, vec![]).await;
    let (dir, bytes) = root("large.bin", 96 * MIB);
    let mut host = with_files(&pairing.terminal, dir.path());
    let room = private_chat(&mut host).await;
    let args = json!({"conversation_id":room,"path":"large.bin","media_type":TYPE});
    let call = host.begin_tool("attachment_send", args);
    // The cell stops once the upload is reserved, and the call's 30
    // seconds pass without a receipt.
    let uploads = cell.uploads();
    within(30, || async {
        std::fs::read_dir(&uploads)
            .ok()
            .and_then(|mut entries| entries.next())
            .map(|_| ())
    })
    .await;
    cell.stop();
    host.wait = Duration::from_secs(60);
    let sending = data(&host.tool_response(call).await).clone();
    assert_eq!(sending["state"], "sending");
    let send_id = sending["send_id"].as_str().unwrap().to_owned();
    // Restarted, the cell resumes the upload from its offset: the outcome
    // arrives as a verdict under the same id, never as a second send.
    cell.restart();
    host.wait = Duration::from_secs(12);
    assert_eq!(verdict(&mut host, &send_id).await["sent"], true);
    let sponsor = &pairing.sponsor.core;
    file_message(sponsor, &pairing.sponsor_chat, bytes.len() as u64).await;
    assert_eq!(staged(&pairing.terminal), 0);
    host.finish().await;
    // Handed out once: a new process does not hand the receipt out again.
    let mut host = with_files(&pairing.terminal, dir.path());
    let page = host
        .tool("messages_wait", json!({"timeout_seconds":1}))
        .await;
    let again = data(&page)["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["verdict"]["send_id"] == send_id);
    assert!(!again, "the receipt came back after it was handed out");
    host.finish().await;
}
