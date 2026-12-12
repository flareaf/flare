//! The people and processes of the mirror tests: a phone made with
//! `create`, a friend who meets it by invite, and a mirror linked to the
//! phone with the link through stdin and the typed word and the typed code
//! at a terminal, as a person does it (docs/guidelines/mirror.md M7;
//! docs/guidelines/keys.md K8). Captured output is never echoed on an
//! assertion failure: it may hold the texts the tests look for.

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::running::{Running, finished};
use crate::support::{Cell, Terminal};

pub const PHONE: &str = "Pia Mirrortest Basalt";
pub const FRIEND: &str = "Fen Mirrortest Cobalt";
pub const HELLO: &str = "hello from the mirror test amber delta";
/// The longest any one step may take before the test fails.
pub const STEP: Duration = Duration::from_secs(60);

/// An account made with `create`: the person's phone.
pub fn phone(cell: &Cell) -> Terminal {
    let phone = Terminal::new(cell);
    assert_eq!(phone.one(&["create", PHONE])["state"], "ready");
    phone
}

/// A second account that accepted the phone's invite.
pub fn friend(cell: &Cell, phone: &Terminal) -> Terminal {
    let friend = Terminal::new(cell);
    assert_eq!(friend.one(&["create", FRIEND])["state"], "ready");
    let invite = phone.one(&["invite"]);
    let chat = friend.one(&["accept", invite["link"].as_str().unwrap()]);
    assert_eq!(
        (&chat["event"], &chat["name"]),
        (&"chat".into(), &PHONE.into())
    );
    friend
}

/// A directory linked as a device of the approver's account.
pub struct Linked {
    pub terminal: Terminal,
    /// Its device id, as the approver listed it.
    pub id: String,
}

/// `flare link --mirror <name>` in a new directory, approved by `approver`
/// with the typed word, finished with the code `approver` showed, then
/// started with `flare mirror run` as `link`'s hint says (M2).
pub fn link(cell: &Cell, approver: &Terminal, name: &str) -> Linked {
    Window::mirror(cell, name).finish(approver, &MIRROR_RUN)
}

/// How the mirror runs in these tests: its file written every second.
pub const MIRROR_RUN: [&str; 4] = ["mirror", "run", "--interval", "1"];

/// A new directory's `flare link`, waiting for a device to approve it.
pub struct Window {
    pub terminal: Terminal,
    pub linking: Running,
    pub link: String,
    name: String,
}

impl Window {
    /// An ordinary device's `flare link <name>`.
    pub fn open(cell: &Cell, name: &str) -> Window {
        Window::start(cell, name, &["link", name])
    }

    /// A mirror's `flare link --mirror <name>`.
    pub fn mirror(cell: &Cell, name: &str) -> Window {
        Window::start(cell, name, &["link", "--mirror", name])
    }

    fn start(cell: &Cell, name: &str, args: &[&str]) -> Window {
        let terminal = Terminal::new(cell);
        // Owner-only, as a mirror's directory must be (M4); a new temporary
        // directory follows the umask.
        let owner_only = std::os::unix::fs::PermissionsExt::from_mode(0o700);
        std::fs::set_permissions(terminal.dir.path(), owner_only).unwrap();
        let linking = Running::start(terminal.command(args));
        let window = linking.line("the link window", STEP, |line| line["step"] == "window");
        Window {
            terminal,
            linking,
            link: window["link"].as_str().unwrap().to_owned(),
            name: name.to_owned(),
        }
    }

    /// The approver offers the link and this side reads the offer: the
    /// approving process and the code it shows.
    pub fn offer(&self, approver: &Terminal, extra: &[&str]) -> (Running, String) {
        let approving = approve(approver, &self.link, extra);
        let approved = approving.line("the comparison code", STEP, |line| {
            line["step"] == "approved"
        });
        let offered = self
            .linking
            .line("the offer", STEP, |line| line["step"] == "offered");
        assert_eq!(offered["account_name"], PHONE);
        let code = approved["comparison"].as_str().unwrap().to_owned();
        (approving, code)
    }

    /// Types the code, then runs the new device with `runner` until the
    /// approver sees it join: the approver names it only once the new
    /// device has joined the account and said so, which it does while it
    /// runs.
    pub fn finish(mut self, approver: &Terminal, runner: &[&str]) -> Linked {
        let (mut approving, code) = self.offer(approver, &[]);
        self.linking.type_line(&code);
        let account = self.linking.line("the new device's account", STEP, |line| {
            line["event"] == "account"
        });
        assert_eq!(
            (&account["state"], &account["name"]),
            (&"ready".into(), &PHONE.into())
        );
        assert_eq!(self.linking.exit("flare link", STEP), 0);
        let mut running = Running::start(self.terminal.command(runner));
        let linked = approving.line("the new device appears", STEP * 2, |line| {
            line["step"] == "linked"
        });
        assert_eq!(approving.exit("devices approve", STEP), 0);
        assert_eq!(linked["name"], self.name.as_str());
        running.interrupt();
        assert_eq!(running.exit("the new device's first run", STEP), 0);
        Linked {
            terminal: self.terminal,
            id: linked["id"].as_str().unwrap().to_owned(),
        }
    }
}

/// `devices approve -` on `approver`: the link on stdin, the word approve
/// typed at its terminal.
pub fn approve(approver: &Terminal, link: &str, extra: &[&str]) -> Running {
    let mut args = vec!["devices", "approve", "-"];
    args.extend_from_slice(extra);
    let mut approving = Running::start(approver.command(&args));
    approving.feed(link);
    approving.type_line("approve");
    approving
}

/// A mirror linked to the phone, added to the phone's chats and sent the
/// phone's history, as the link's own hint tells the person to do.
pub fn link_mirror(cell: &Cell, phone: &Terminal) -> Linked {
    let mirror = link(cell, phone, "mirror");
    send_history(phone, &mirror.id);
    mirror
}

/// `devices send-history <id>` on `from`: it runs until `from` has added
/// the device to its chats, then sends.
pub fn send_history(from: &Terminal, id: &str) {
    let args = ["devices", "send-history", id, "--wait", "120"];
    let (code, lines) = finished(from.command(&args), "send-history", STEP * 3);
    assert_eq!(code, 0, "send-history: {lines:?}");
    // A link can already have carried the history; both end the send.
    let status = &lines.last().unwrap()["status"];
    assert!(status == "sent" || status == "already_sent", "{lines:?}");
}

/// `flare mirror run` in the background, writing its file every second.
pub fn start_mirror(mirror: &Terminal) -> Running {
    Running::start(mirror.command(&MIRROR_RUN))
}

/// The status file as the mirror last wrote it, if it has.
pub fn status_file(dir: &Path) -> Option<Value> {
    let bytes = std::fs::read(dir.join("mirror.status.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Polls the status file until `wanted` accepts it.
pub fn status_until(dir: &Path, what: &str, wanted: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        if let Some(status) = status_file(dir).filter(&wanted) {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "the status file never showed: {what}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The friend's "hello" reaches the mirror while `mirror run` runs; the
/// run is then stopped as a service manager stops it.
pub fn mirror_keeps_hello(friend: &Terminal, mirror: &Terminal) -> Running {
    let sent_at = now().saturating_sub(2);
    assert_eq!(friend.one(&["send", PHONE, HELLO])["event"], "sent");
    let mut running = start_mirror(mirror);
    status_until(mirror.dir.path(), "the friend's message", |status| {
        status["last_message_at"]
            .as_u64()
            .is_some_and(|at| at >= sent_at)
    });
    running.terminate();
    assert_eq!(running.exit("mirror run after SIGTERM", STEP), 0);
    running
}

/// The chat with `name` in `terminal`'s `flare chats`.
pub fn chat(terminal: &Terminal, name: &str) -> Value {
    let (code, chats) = terminal.run(&["chats"]);
    assert_eq!(code, 0);
    chats
        .into_iter()
        .find(|chat| chat["name"] == name)
        .unwrap_or_else(|| panic!("no chat named {name}"))
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}
