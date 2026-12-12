//! Three terminals make, add to, rename, remove from and leave a group
//! against a real cell (milestone F1; ARCHITECTURE.md C4, §4; docs/guidelines/
//! delivery.md D15, D17 and text.md T1, T3).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::process::Child;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use serde_json::Value;
use support::{Cell, Terminal, received, stop, wait_for};

#[test]
fn three_terminals_run_a_group() {
    let cell = Cell::start();
    let ann = Terminal::new(&cell);
    let ben = Terminal::new(&cell);
    let cy = Terminal::new(&cell);
    let dee = Terminal::new(&cell);
    for (person, name) in [(&ann, "Ann"), (&ben, "Ben"), (&cy, "Cy"), (&dee, "Cy")] {
        assert_eq!(person.one(&["create", name])["state"], "ready");
    }

    let invite = ann.one(&["invite"]);
    let link = invite["link"].as_str().unwrap();
    let ben_id = meet(&ann, &ben, link, "Ben", &[]);
    let cy_id = meet(&ann, &cy, link, "Cy", &[]);

    refuses(
        &ann,
        &["group", "create", "--sensitive", "Sensitive", "Ben"],
        1,
        "unverified",
    );
    let group = ann.one(&["group", "create", "Launch crew", "Ben"]);
    assert_eq!(group["event"], "group");
    assert_eq!(group["people"], 2);
    assert_eq!(group["agents"], 0);
    let ann_chat = group["id"].as_str().unwrap();
    let ben_chat = join(&ben, "Launch crew", 2);

    let ben_listens = Listening::start(&ben);
    changed(
        &ann,
        &["group", "add", "Launch crew", "Cy"],
        ann_chat,
        "done",
    );
    let added = ben_listens.system(&ben_chat, "member_added");
    assert_eq!(added["line"]["members"][0]["id"], cy_id);
    let cy_chat = join(&cy, "Launch crew", 3);
    assert_eq!(ann.one(&["send", ann_chat, "hello group"])["event"], "sent");
    let hello = wait_for(&ben_listens.lines, "Ben hears Ann", received("hello group"));
    assert_eq!(hello["chat"], ben_chat);
    assert_eq!(hello["from"], "Ann");
    refuses(&ben, &["contacts"], 1, "busy");
    drop(ben_listens);

    let ann_listens = Listening::start(&ann);
    assert_eq!(
        ben.one(&["send", "Launch crew", "hi group"])["event"],
        "sent"
    );
    let hi = wait_for(&ann_listens.lines, "Ann hears Ben", received("hi group"));
    assert_eq!(hi["chat"], ann_chat);
    assert_eq!(hi["from"], "Ben");
    changed(
        &ben,
        &["group", "rename", "Launch crew", "Launch"],
        &ben_chat,
        "done",
    );
    let renamed = ann_listens.system(ann_chat, "group_renamed");
    assert_eq!(renamed["line"]["by"]["id"], ben_id);
    assert_eq!(renamed["line"]["name"], "Launch");
    drop(ann_listens);

    refuses(&ann, &["group", "add", "Launch", "Nobody"], 1, "no_contact");
    refuses(
        &ann,
        &["group", "remove", "Launch", "Nobody"],
        1,
        "no_member",
    );
    let ben_listens = Listening::start(&ben);
    let cy_listens = Listening::start(&cy);
    changed(&ann, &["group", "remove", "Launch", "Cy"], ann_chat, "done");
    let removed = ben_listens.system(&ben_chat, "member_removed");
    assert_eq!(removed["line"]["members"][0]["id"], cy_id);
    cy_listens.system(&cy_chat, "removed");
    drop(cy_listens);
    drop(ben_listens);
    let remaining = members(&ben, "Launch");
    assert_eq!(remaining.len(), 2);
    assert!(remaining.iter().all(|line| line["id"] != cy_id));
    refuses(&cy, &["send", &cy_chat, "no longer a member"], 1, "removed");

    changed(&ben, &["group", "leave", "Launch"], &ben_chat, "pending");
    let ann_listens = Listening::start(&ann);
    let left = ann_listens.system(ann_chat, "member_left");
    assert_eq!(left["line"]["member"]["id"], ben_id);
    assert_eq!(left["line"]["member"]["name"], "Ben");
    let ben_listens = Listening::start(&ben);
    ben_listens.system(&ben_chat, "removed");
    drop(ben_listens);
    drop(ann_listens);
    let alone = ann.one(&["group", "members", "Launch"]);
    refuses(&ann, &["group", "leave", "Launch"], 1, "not_allowed");
    assert_eq!(alone["event"], "member");
    assert_eq!(alone["me"], true);

    refuses(&dee, &["group", "add", "Launch", "Ann"], 1, "no_chat");
    refuses(&ann, &["group", "create", "X"], 2, "usage");

    // One exact name worked above; two exact matches must not pick a person
    // or group arbitrarily. The opaque ids still identify each one.
    let dee_id = meet(&ann, &dee, link, "Cy", &[&cy_id]);
    refuses(
        &ann,
        &["group", "add", "Launch", "Cy"],
        1,
        "ambiguous_contact",
    );
    let other = ann.one(&["group", "create", "Launch", &cy_id, &dee_id]);
    assert_eq!(other["people"], 3);
    let other_chat = other["id"].as_str().unwrap();
    refuses(&ann, &["group", "members", "Launch"], 1, "ambiguous_chat");
    refuses(
        &ann,
        &["group", "remove", other_chat, "Cy"],
        1,
        "ambiguous_member",
    );
    assert_eq!(members(&ann, other_chat).len(), 3);
    assert_eq!(ann.one(&["group", "members", ann_chat])["me"], true);
}

fn meet(ann: &Terminal, person: &Terminal, link: &str, name: &str, known: &[&str]) -> String {
    assert_eq!(person.one(&["accept", link])["event"], "chat");
    let contact = wait_row(
        ann,
        &["contacts"],
        || {
            catch_up(person);
            catch_up(ann);
        },
        |row| {
            row["name"] == name
                && row["reachable"] == true
                && !known.contains(&row["id"].as_str().unwrap())
        },
    );
    wait_row(
        person,
        &["contacts"],
        || catch_up(person),
        |row| row["name"] == "Ann" && row["reachable"] == true,
    );
    contact["id"].as_str().unwrap().to_owned()
}

/// A Welcome does not write a synthetic member-added notification. Wait
/// for the group and its full membership in the recipient's local store.
fn join(person: &Terminal, name: &str, people: u32) -> String {
    let group = wait_row(
        person,
        &["group", "list"],
        || catch_up(person),
        |row| row["event"] == "group" && row["name"] == name && row["people"] == people,
    );
    let chat = group["id"].as_str().unwrap();
    assert_eq!(members(person, chat).len(), people as usize);
    chat.to_owned()
}

// A one-shot command can read the profile only after its listener exits.
fn catch_up(terminal: &Terminal) {
    let (exit, output) = terminal.run(&["listen", "--seconds", "1"]);
    assert_eq!(exit, 0, "{output:?}");
}

fn wait_row(
    terminal: &Terminal,
    args: &[&str],
    catch_up: impl Fn(),
    wanted: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (exit, rows) = terminal.run(args);
        assert_eq!(exit, 0, "{args:?}: {rows:?}");
        if let Some(row) = rows.into_iter().find(&wanted) {
            return row;
        }
        assert!(
            Instant::now() < deadline,
            "condition not reached for {args:?}"
        );
        catch_up();
    }
}

fn members(terminal: &Terminal, group: &str) -> Vec<Value> {
    let (exit, lines) = terminal.run(&["group", "members", group]);
    assert_eq!(exit, 0, "{group}: {lines:?}");
    assert!(lines.iter().all(|line| line["event"] == "member"));
    lines
}

fn changed(terminal: &Terminal, args: &[&str], chat: &str, status: &str) {
    let result = terminal.one(args);
    assert_eq!(result["event"], "group_change");
    assert_eq!(result["group"], chat);
    assert_eq!(result["status"], status);
}

fn refuses(terminal: &Terminal, args: &[&str], exit: i32, code: &str) {
    let (actual, lines) = terminal.run(args);
    assert_eq!(actual, exit, "{args:?}: {lines:?}");
    assert_eq!(lines.len(), 1, "{args:?}: {lines:?}");
    assert_eq!(lines[0]["event"], "error");
    assert_eq!(lines[0]["code"], code);
}

struct Listening {
    child: Option<Child>,
    lines: Receiver<Value>,
}

impl Listening {
    fn start(terminal: &Terminal) -> Self {
        let (child, lines) = terminal.listen(&[]);
        Self {
            child: Some(child),
            lines,
        }
    }

    fn system(&self, chat: &str, kind: &str) -> Value {
        wait_for(&self.lines, kind, |row| {
            row["event"] == "system" && row["chat"] == chat && row["line"]["kind"] == kind
        })
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() {
            stop(child);
        }
    }
}
