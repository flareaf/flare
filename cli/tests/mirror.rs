//! Flare Mirror end to end: real `flare` processes against a real server
//! binary link a mirror to a phone, keep what a friend sends without
//! sending, marking read or printing it, restore a lost phone, refuse an
//! exposed directory, a busy one and a confirmation without a terminal,
//! stop when removed, and report a stopped, stale or cut-off mirror
//! (docs/guidelines/mirror.md M2–M7; ARCHITECTURE.md D12; roadmap task 24).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "mirror/fixture.rs"]
mod fixture;
#[path = "mirror/running.rs"]
mod running;
mod support;

use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use fixture::{
    FRIEND, HELLO, PHONE, STEP, Window, chat, friend, link, link_mirror, mirror_keeps_hello, now,
    phone, send_history, start_mirror, status_file,
};
use running::{Running, finished};
use serde_json::{Value, json};
use support::{Cell, Terminal};

/// The keys the status file may hold, and no others (M3).
const STATUS_KEYS: [&str; 11] = [
    "chats",
    "connected",
    "devices",
    "last_contact_at",
    "last_event_at",
    "last_message_at",
    "since",
    "started_at",
    "state",
    "updated_at",
    "version",
];

/// A second text, sent while the mirror is stopped.
const SECOND: &str = "second from the mirror test cedar flint";

fn mode(path: &std::path::Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn a_linked_mirror_keeps_what_the_friend_sends() {
    let cell = Cell::start();
    let phone = phone(&cell);
    let friend = friend(&cell, &phone);
    let mirror = link_mirror(&cell, &phone);
    mirror_keeps_hello(&friend, &mirror.terminal);

    assert_eq!(chat(&mirror.terminal, FRIEND)["last"], HELLO);
    // A person checking a mirror that was stopped is told it is not running.
    let (code, lines) = mirror.terminal.run(&["mirror", "status"]);
    assert_eq!((code, lines.len()), (1, 1));
    assert_eq!(lines[0]["verdict"], "stopped");
}

#[test]
fn the_mirror_never_sends_or_marks_read() {
    let cell = Cell::start();
    let phone = phone(&cell);
    let friend = friend(&cell, &phone);
    let mirror = link_mirror(&cell, &phone);
    mirror_keeps_hello(&friend, &mirror.terminal);
    assert_eq!(chat(&mirror.terminal, FRIEND)["unread"], 1);

    // Its directory refuses whatever would send or mark read (M2).
    for args in [
        &["send", FRIEND, "from the mirror"][..],
        &["read", FRIEND],
        &["listen", "--echo", "--seconds", "1"],
        &["group", "rename", FRIEND, "Renamed"],
    ] {
        let (code, lines) = mirror.terminal.run(args);
        assert_eq!((code, &lines[0]["code"]), (1, &"mirror".into()), "{args:?}");
    }
    // Device administration still runs the mailbox: the friend's second
    // text, queued while it was stopped, arrives and stays unread.
    assert_eq!(friend.one(&["send", PHONE, SECOND])["event"], "sent");
    let (code, devices) = mirror.terminal.run(&["devices", "list"]);
    assert_eq!(code, 0);
    let phone_id = devices.iter().find(|d| d["this"] == false).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let args = ["devices", "send-history", &phone_id, "--wait", "6"];
    let (code, lines) = finished(mirror.terminal.command(&args), "send-history", STEP);
    assert_eq!((code, &lines[0]["code"]), (1, &"not_allowed".into()));
    let kept = chat(&mirror.terminal, FRIEND);
    assert_eq!(
        (&kept["last"], &kept["unread"]),
        (&SECOND.into(), &2.into())
    );

    // The friend takes in whatever the mirror's account sent: no text, no
    // read receipt.
    let (code, _) = finished(
        friend.command(&["listen", "--seconds", "5"]),
        "listen",
        STEP,
    );
    assert_eq!(code, 0);
    let (code, read) = friend.run(&["read", PHONE]);
    assert_eq!(code, 0);
    let texts: Vec<&Value> = read
        .iter()
        .filter(|line| line["text"].is_string())
        .collect();
    assert_eq!(texts.len(), 2);
    assert!(texts.iter().all(|line| line["mine"] == true));
    assert!(texts.iter().all(|line| line["state"] != "read"));
}

#[test]
fn the_mirror_writes_no_text_to_its_output_or_status_file() {
    let cell = Cell::start();
    let phone = phone(&cell);
    let friend = friend(&cell, &phone);
    let mirror = link_mirror(&cell, &phone);
    let run = mirror_keeps_hello(&friend, &mirror.terminal);

    let dir = mirror.terminal.dir.path();
    let file = std::fs::read_to_string(dir.join("mirror.status.json")).unwrap();
    let chat_id = chat(&mirror.terminal, FRIEND)["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (code, devices) = mirror.terminal.run(&["devices", "list"]);
    assert_eq!((code, devices.len()), (0, 2));
    let mut secrets = vec![HELLO, FRIEND, PHONE, &chat_id];
    secrets.extend(devices.iter().map(|d| d["id"].as_str().unwrap()));
    for (written, what) in [
        (run.stdout(), "stdout"),
        (run.stderr(), "stderr"),
        (file.clone(), "file"),
    ] {
        for (fixture, secret) in secrets.iter().enumerate() {
            assert!(
                !written.contains(secret),
                "the mirror's {what} holds fixture {fixture}"
            );
        }
    }
    let file: Value = serde_json::from_str(&file).unwrap();
    let mut keys: Vec<&str> = file
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, STATUS_KEYS);
    assert!(!run.printed().is_empty());
    assert!(run.printed().iter().all(|line| line["event"] == "mirror"));
}

#[test]
fn an_exposed_directory_is_refused() {
    let cell = Cell::start();
    // An existing directory others can reach is never linked into (M4).
    let open = Terminal::new(&cell);
    mode(open.dir.path(), 0o755);
    let (code, lines) = open.run(&["link", "laptop"]);
    assert_eq!((code, &lines[0]["code"]), (1, &"dir_exposed".into()));
    assert!(!open.dir.path().join("keys").exists(), "keys were written");

    let phone = phone(&cell);
    let mirror = link(&cell, &phone, "mirror").terminal;
    let dir = mirror.dir.path();
    // The run that finished linking wrote one; an exposed run writes none.
    std::fs::remove_file(dir.join("mirror.status.json")).unwrap();
    mode(dir, 0o755);
    let (code, lines) = mirror.run(&["mirror", "run", "--seconds", "2"]);
    assert_eq!((code, lines.len()), (1, 1));
    assert_eq!(lines[0]["code"], "dir_exposed");
    assert!(
        status_file(dir).is_none(),
        "an exposed directory got a status file"
    );

    mode(dir, 0o700);
    mode(&dir.join("keys"), 0o640);
    let (code, lines) = mirror.run(&["mirror", "run", "--seconds", "2"]);
    assert_eq!((code, &lines[0]["code"]), (1, &"key_file_exposed".into()));

    mode(&dir.join("keys"), 0o600);
    let (code, lines) = mirror.run(&["mirror", "run", "--seconds", "2"]);
    assert_eq!(code, 0, "{lines:?}");
    assert_eq!(lines.last().unwrap()["state"], "stopping");
    assert!(status_file(dir).is_some());
}

#[test]
fn removing_the_mirror_stops_it() {
    let cell = Cell::start();
    let phone = phone(&cell);
    let mirror = link(&cell, &phone, "mirror");
    let mut running = start_mirror(&mirror.terminal);
    running.line("the mirror online", STEP, |line| line["state"] == "online");

    // Without a terminal nobody can answer "remove": a script cannot (M7).
    let (code, lines) = phone.run(&["devices", "remove", &mirror.id]);
    assert_eq!((code, &lines[0]["code"]), (1, &"no_terminal".into()));
    let removed_at = Instant::now();
    let mut removing = Running::start(phone.command(&["devices", "remove", &mirror.id]));
    removing.type_line("remove");
    assert_eq!(removing.exit("devices remove", STEP), 0);
    let line = running.line("removed", STEP, |line| line["state"] == "removed");
    assert_eq!(line["event"], "mirror");
    assert_eq!(running.exit("the removed mirror", STEP), 3);
    assert!(removed_at.elapsed() <= STEP);
    let dir = mirror.terminal.dir.path();
    assert_eq!(status_file(dir).unwrap()["state"], "removed");

    let second = mirror.terminal.command(&["mirror", "run"]);
    let (code, lines) = finished(second, "a second start", Duration::from_secs(10));
    assert_eq!(code, 3);
    assert_eq!(lines.last().unwrap()["state"], "removed");
    // launchd restarts every failure, so it is given a clean exit instead;
    // the status file still says removed.
    let clean = mirror
        .terminal
        .command(&["mirror", "run", "--removed-exit", "0"]);
    let (code, lines) = finished(clean, "a clean start", Duration::from_secs(10));
    assert_eq!(code, 0);
    assert_eq!(lines.last().unwrap()["state"], "removed");
    // Its files stay for the person to delete (M6).
    assert!(dir.join("keys").exists());
    let (code, lines) = mirror.terminal.run(&["mirror", "status"]);
    assert_eq!((code, &lines[0]["status"]["state"]), (3, &"removed".into()));
    assert_eq!(lines[0]["verdict"], "removed");
    let plain = std::process::Command::new(env!("CARGO_BIN_EXE_flare"))
        .arg("--dir")
        .arg(dir)
        .args(["mirror", "status"])
        .output()
        .unwrap();
    let text = String::from_utf8(plain.stdout).unwrap() + &String::from_utf8(plain.stderr).unwrap();
    assert_eq!(plain.status.code(), Some(3));
    assert!(text.starts_with("removed\tremoved"), "{text}");
}

#[test]
fn a_mirror_restores_a_lost_phone() {
    let cell = Cell::start();
    let phone = phone(&cell);
    let friend = friend(&cell, &phone);
    let mirror = link_mirror(&cell, &phone);
    mirror_keeps_hello(&friend, &mirror.terminal);

    let window = Window::open(&cell, "phone2");
    let mut running = start_mirror(&mirror.terminal);
    running.line("the mirror online", STEP, |line| line["state"] == "online");
    let busy = mirror
        .terminal
        .command(&["devices", "approve", &window.link]);
    let (code, lines) = finished(busy, "approve while the mirror runs", STEP);
    assert_eq!((code, &lines[0]["code"]), (1, &"busy".into()));
    running.terminate();
    assert_eq!(running.exit("mirror run after SIGTERM", STEP), 0);

    let phone2 = window.finish(&mirror.terminal, &["listen", "--seconds", "120"]);
    send_history(&mirror.terminal, &phone2.id);
    // Restored once the friend's message itself has arrived, not just the
    // chat it belongs to.
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let listen = phone2.terminal.command(&["listen", "--seconds", "10"]);
        assert_eq!(finished(listen, "phone2 listening", STEP).0, 0);
        let (code, chats) = phone2.terminal.run(&["chats"]);
        assert_eq!(code, 0);
        if let Some(chat) = chats.into_iter().find(|chat| chat["name"] == FRIEND) {
            let (code, read) = phone2.terminal.run(&["read", chat["id"].as_str().unwrap()]);
            assert_eq!(code, 0);
            if read
                .iter()
                .any(|line| line["text"] == HELLO && line["mine"] == false)
            {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "phone2 never got the friend's message"
        );
    }

    // A device made or linked without --mirror is never a mirror: `mirror
    // run` refuses it and leaves no mark or status file (M2).
    assert!(mirror.terminal.dir.path().join("mirror.role").exists());
    for ordinary in [&phone, &phone2.terminal] {
        let dir = ordinary.dir.path();
        mode(dir, 0o700);
        assert!(!dir.join("mirror.role").exists(), "linked as a mirror");
        let (code, lines) = ordinary.run(&["mirror", "run", "--seconds", "2"]);
        assert_eq!((code, &lines[0]["code"]), (1, &"not_a_mirror".into()));
        assert!(!dir.join("mirror.role").exists(), "mirror run marked it");
        assert!(status_file(dir).is_none(), "mirror run wrote a status");
    }
}

#[test]
fn a_wrong_code_is_refused_three_times() {
    let cell = Cell::start();
    let phone = phone(&cell);
    let mut window = Window::mirror(&cell, "mirror");
    let (mut approving, code) = window.offer(&phone, &["--wait", "20"]);
    for typo in 0..3 {
        // One character mistyped, as a person might.
        let mut wrong: Vec<char> = code.chars().collect();
        wrong[typo] = if wrong[typo] == 'x' { 'y' } else { 'x' };
        window
            .linking
            .type_line(&wrong.into_iter().collect::<String>());
    }
    assert_eq!(window.linking.exit("flare link", STEP), 1);
    let refused = window.linking.printed();
    assert_eq!(refused.last().unwrap()["code"], "mismatch");
    assert!(refused.iter().all(|line| line["event"] != "account"));
    // The first two misses ask again; the third ends the attempt.
    let asked_again = window.linking.stderr().matches("does not match").count();
    assert_eq!(asked_again, 2);

    assert_eq!(approving.exit("devices approve", STEP), 1);
    assert_eq!(approving.printed().last().unwrap()["code"], "pending");
    let (code, devices) = phone.run(&["devices", "list"]);
    assert_eq!((code, devices.len()), (0, 1));
    assert_eq!(devices[0]["this"], true);

    // The failed link reserved its directory for a mirror (M2): no account
    // of its own is made there, and no ordinary device is linked into it.
    let reserved = &window.terminal;
    assert!(reserved.dir.path().join("mirror.role").exists());
    let (code, lines) = reserved.run(&["create", "Mallory"]);
    assert_eq!((code, &lines[0]["code"]), (1, &"role".into()));
    let (code, lines) = reserved.run(&["link", "laptop"]);
    assert_eq!((code, &lines[0]["code"]), (1, &"role".into()));
    let account = reserved.one(&["whoami"]);
    assert_eq!(account["state"], "none", "an account was made");
}

#[test]
fn status_reports_stale_and_gap() {
    let terminal = Terminal {
        dir: tempfile::tempdir().unwrap(),
        url: "http://127.0.0.1:9".into(),
    };
    let now = now();
    let day = 24 * 60 * 60;
    let write = |status: &Value| {
        let path = terminal.dir.path().join("mirror.status.json");
        std::fs::write(path, serde_json::to_vec(status).unwrap()).unwrap();
    };
    let cases = [
        ("online", now, json!(now), 0, "fresh"),
        ("online", now - 600, json!(now - 600), 1, "stale"),
        ("online", now, json!(now - 31 * day), 1, "gap"),
        ("stopping", now, json!(now), 1, "stopped"),
        // Restarted today, never in contact since its first run 40 days ago.
        ("offline", now, json!(null), 1, "gap"),
    ];
    for (state, updated_at, last_contact_at, exit, verdict) in cases {
        let status = json!({
            "version": 1,
            "state": state,
            "started_at": now,
            "since": now - 40 * day,
            "updated_at": updated_at,
            "last_contact_at": last_contact_at,
            "last_event_at": updated_at,
            "connected": state == "online",
            "devices": 2,
            "chats": 1,
            "last_message_at": null,
        });
        write(&status);
        let (code, lines) = terminal.run(&["mirror", "status"]);
        assert_eq!((code, lines.len()), (exit, 1), "{verdict}");
        assert_eq!(lines[0]["verdict"], verdict);
    }
    // A state it never writes is refused, not echoed (M3).
    let mut status = status_file(terminal.dir.path()).unwrap();
    status["state"] = HELLO.into();
    write(&status);
    let (code, lines) = terminal.run(&["mirror", "status"]);
    assert_eq!((code, &lines[0]["code"]), (1, &"invalid".into()));
    assert!(!lines[0].to_string().contains(HELLO));
}
