//! Two terminals talk with no app (docs/threesix-lineage.md ring 3;
//! ARCHITECTURE.md C4): two `flare` processes with their own directories
//! against a cell built from ../server make accounts, meet by invite, talk
//! both ways, read what was said, and one answers the other with
//! `listen --echo` (docs/guidelines/cells.md C4 for the key file;
//! docs/guidelines/text.md T1, T2).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use support::{Cell, Terminal, received, stop, wait_for};

const ANN: &str = "Ann Ringthree Quartz";
const BEN: &str = "Ben Ringthree Jasper";
const HELLO: &str = "hello from ring three crimson harbor";
const REPLY: &str = "reply from ring three violet bluff";
const PING: &str = "echo probe ring three orange ridge";
const ECHO: &str = "echo: echo probe ring three orange ridge";

#[test]
fn two_terminals_talk_with_no_app() {
    let cell = Cell::start();
    let ann = Terminal::new(&cell);
    let ben = Terminal::new(&cell);

    assert_eq!(ann.one(&["whoami"])["state"], "none");
    let account = ann.one(&["create", ANN]);
    assert_eq!(
        (&account["state"], &account["name"]),
        (&"ready".into(), &ANN.into())
    );
    assert_eq!(ben.one(&["create", BEN])["state"], "ready");
    assert_eq!(ann.one(&["whoami"])["name"], ANN);
    let mode = std::fs::metadata(ann.dir.path().join("keys")).unwrap();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode.permissions()) & 0o777,
        0o600
    );

    let link = ann.one(&["invite"]);
    let link = link["link"].as_str().unwrap();
    let chat = ben.one(&["accept", link]);
    assert_eq!(chat["event"], "chat");
    assert_eq!(chat["name"], ANN);
    let ben_chat = chat["id"].as_str().unwrap().to_owned();

    let sent = ben.one(&["send", &ben_chat, HELLO]);
    assert_eq!(
        (&sent["event"], &sent["chat"]),
        (&"sent".into(), &ben_chat.as_str().into())
    );
    let (listening, lines) = ann.listen(&[]);
    let heard = wait_for(&lines, "Ann hears Ben", received(HELLO));
    assert_eq!(heard["from"], BEN);
    stop(listening);

    let chats = ann.one(&["chats"]);
    assert_eq!(
        (&chats["name"], &chats["last"]),
        (&BEN.into(), &HELLO.into())
    );
    // By the peer's name, as a person would type it.
    assert_eq!(ann.one(&["send", BEN, REPLY])["event"], "sent");
    let (listening, lines) = ben.listen(&[]);
    wait_for(&lines, "Ben hears Ann", received(REPLY));
    stop(listening);

    let (code, read) = ben.run(&["read", ANN]);
    assert_eq!(code, 0);
    let said: Vec<(bool, &str, &str)> = read
        .iter()
        .map(|line| {
            (
                line["mine"].as_bool().unwrap(),
                line["text"].as_str().unwrap(),
                line["state"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(said, [(true, HELLO, "sent"), (false, REPLY, "received")]);

    let (echoing, echoes) = ann.listen(&["--echo"]);
    assert_eq!(ben.one(&["send", &ben_chat, PING])["event"], "sent");
    wait_for(&echoes, "Ann hears the ping", received(PING));
    wait_for(&echoes, "Ann's echo leaves", |line| line["event"] == "sent");
    let (listening, lines) = ben.listen(&[]);
    wait_for(&lines, "Ben hears the echo", received(ECHO));
    stop(listening);
    stop(echoing);
    // Ben's terminal read delivered a receipt without a persistent reader.
    // Ann drained it before receiving the later ping.
    let (code, ann_read) = ann.run(&["read", BEN]);
    assert_eq!(code, 0);
    assert!(
        ann_read
            .iter()
            .any(|line| line["text"] == REPLY && line["state"] == "read")
    );

    let (code, refused) = ann.run(&["send", "Nobody", "hello"]);
    assert_eq!(code, 1);
    assert_eq!(refused[0]["code"], "no_chat");
    let (code, _) = ann.run(&["send"]);
    assert_eq!(code, 2);
    cell.assert_never_logged(&[ANN, BEN, HELLO, REPLY, PING, ECHO]);
}
