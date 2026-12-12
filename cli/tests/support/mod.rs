//! A real cell and terminals for the CLI's tests: the server binary from
//! ../server started on a free port, and `flare` processes with their own
//! directories (docs/guidelines/cells.md C4; docs/guidelines/text.md T1, T2;
//! roadmap task 01).

#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::LazyLock;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::Value;

/// The server, built once under its own pinned toolchain, as core's tests
/// build it.
static SERVER: LazyLock<PathBuf> = LazyLock::new(|| {
    let server = Path::new(env!("CARGO_MANIFEST_DIR")).join("../server");
    let status = Command::new("cargo")
        .args(["build", "--quiet", "--locked", "--bin", "flare-server"])
        .current_dir(&server)
        .env_remove("RUSTUP_TOOLCHAIN")
        .env_remove("CARGO_TARGET_DIR")
        .status()
        .expect("cargo");
    assert!(status.success(), "the server builds");
    server.join("target/debug/flare-server")
});

pub struct Cell {
    pub url: String,
    child: Child,
    port: u16,
    env: Vec<(String, String)>,
    _dir: tempfile::TempDir,
}

impl Drop for Cell {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Cell {
    pub fn start() -> Cell {
        Self::start_with(&[])
    }

    pub fn start_with(env: &[(&str, &str)]) -> Cell {
        let dir = tempfile::tempdir().unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let env: Vec<_> = env
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        // Held by the cell at once, so its drop stops the server even when
        // it never answers.
        let cell = Cell {
            url: format!("http://127.0.0.1:{port}"),
            child: spawn(dir.path(), port, &env),
            port,
            env,
            _dir: dir,
        };
        cell.answering();
        cell
    }

    /// Where uploads in progress are kept.
    pub fn uploads(&self) -> std::path::PathBuf {
        self._dir.path().join("uploads")
    }

    /// Stop the server; its database, blobs and uploads stay.
    pub fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// The same cell again, on its port, with its data.
    pub fn restart(&mut self) {
        self.child = spawn(self._dir.path(), self.port, &self.env);
        self.answering();
    }

    fn answering(&self) {
        for _ in 0..200 {
            if std::net::TcpStream::connect(("127.0.0.1", self.port)).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the cell did not start");
    }

    /// Check the real cell emitted evidence of delivery before searching
    /// the entire captured log. Never print the matching content.
    pub fn assert_never_logged(&self, texts: &[&str]) {
        let log = std::fs::read_to_string(self._dir.path().join("cell.log")).unwrap();
        assert!(
            log.lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|line| line["route"] == "/v1/groups/{group_id}/messages"
                    && line["method"] == "POST"
                    && line["status"] == 202),
            "the cell log did not capture an accepted encrypted message"
        );
        for (fixture, text) in texts.iter().enumerate() {
            assert!(!log.contains(text), "cell log contains fixture {fixture}");
        }
    }
}

/// One terminal: a directory of its own.
fn spawn(dir: &std::path::Path, port: u16, env: &[(String, String)]) -> Child {
    let at = |name: &str| dir.join(name).display().to_string();
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("cell.log"))
        .unwrap();
    Command::new(SERVER.as_path())
        .env_clear()
        .env("FLARE_LISTEN", format!("127.0.0.1:{port}"))
        .env("FLARE_CELL_HOST", format!("localhost:{port}"))
        .env("FLARE_DB", at("flare.db"))
        .env("FLARE_CELL_KEY", at("cell.key"))
        .env("FLARE_BLOBS", format!("file://{}", at("blobs")))
        .env("FLARE_UPLOAD_DIR", at("uploads"))
        // Off unless set (docs/guidelines/release.md R7); the CLI's
        // tests pair agents, and a test of the switch passes `off`.
        .env("FLARE_AGENTS", "on")
        .envs(env.iter().map(|(key, value)| (key, value)))
        .stdout(Stdio::from(log.try_clone().unwrap()))
        .stderr(Stdio::from(log))
        .spawn()
        .unwrap()
}

pub struct Terminal {
    pub dir: tempfile::TempDir,
    pub url: String,
}

impl Terminal {
    pub fn new(cell: &Cell) -> Terminal {
        Terminal {
            dir: tempfile::tempdir().unwrap(),
            url: cell.url.clone(),
        }
    }

    /// A `flare` command in this terminal's directory. It runs in a session
    /// of its own with no controlling terminal, so a question meant for a
    /// person (docs/guidelines/mirror.md M7) can never reach the terminal
    /// running the tests; the mirror tests give it a pseudo-terminal.
    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_flare"));
        command
            .arg("--dir")
            .arg(self.dir.path())
            .args(["--url", &self.url, "--json"])
            .args(args)
            .env_remove("FLARE_DIR");
        // SAFETY: setsid is async-signal-safe, the only call between fork
        // and exec.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut command, || {
                libc::setsid();
                Ok(())
            });
        }
        command
    }

    /// Runs a command to its end: its exit code and its JSON lines.
    pub fn run(&self, args: &[&str]) -> (i32, Vec<Value>) {
        let Output { status, stdout, .. } = self.command(args).output().unwrap();
        let lines = String::from_utf8(stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        (status.code().unwrap(), lines)
    }

    /// Runs a command that must succeed with one line.
    pub fn one(&self, args: &[&str]) -> Value {
        let (code, mut lines) = self.run(args);
        assert_eq!(code, 0, "{args:?}: {lines:?}");
        assert_eq!(lines.len(), 1, "{args:?}: {lines:?}");
        lines.remove(0)
    }

    /// Starts `listen` with `extra` arguments; its lines arrive on the
    /// receiver as they are printed.
    pub fn listen(&self, extra: &[&str]) -> (Child, mpsc::Receiver<Value>) {
        let mut args = vec!["listen", "--seconds", "50"];
        args.extend_from_slice(extra);
        let mut child = self.command(&args).stdout(Stdio::piped()).spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                if send.send(serde_json::from_str(&line).unwrap()).is_err() {
                    return;
                }
            }
        });
        (child, lines)
    }
}

/// Waits up to 20 seconds for a line `wanted` accepts.
pub fn wait_for(
    lines: &mpsc::Receiver<Value>,
    what: &str,
    wanted: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match lines.recv_timeout(left) {
            Ok(line) if wanted(&line) => return line,
            Ok(_) => {}
            Err(_) => panic!("never printed: {what}"),
        }
    }
}

pub fn received(text: &'static str) -> impl Fn(&Value) -> bool {
    move |line| line["event"] == "received" && line["text"] == text
}

pub fn stop(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}
