//! A `flare` process in the background with a pseudo-terminal as its
//! controlling terminal, so the word and the code are typed at a terminal
//! as a person types them, never through stdin (docs/guidelines/mirror.md
//! M7; docs/guidelines/keys.md K8). Captured output is never echoed on an
//! assertion failure: it may hold the texts the tests look for.

use std::ffi::CStr;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

#[cfg(target_os = "macos")]
const TIOCSCTTY: libc::c_ulong = 0x2000_7461;
#[cfg(not(target_os = "macos"))]
use libc::TIOCSCTTY;

/// A `flare` process running in the background: its JSON lines as they
/// are printed, and everything it wrote to stdout and stderr.
pub struct Running {
    child: Child,
    stdin: Option<ChildStdin>,
    /// The terminal's side the test types on.
    terminal: File,
    /// Kept open so a line typed before `flare` opens its terminal waits.
    _slave: File,
    lines: Receiver<Value>,
    stdout: Arc<Mutex<String>>,
    stderr: Arc<Mutex<String>>,
    readers: Vec<std::thread::JoinHandle<()>>,
}

/// `ptsname` answers in a buffer shared by the process.
static PTSNAME: Mutex<()> = Mutex::new(());

/// A new pseudo-terminal: the side the test types on, and the side that
/// becomes the process's controlling terminal. Both are opened close-on-
/// exec in the same call (std's open), so a process another test spawns
/// meanwhile inherits neither, and each is owned the moment it opens.
fn pty() -> (File, File) {
    let open = |path: &std::path::Path| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(path)
            .unwrap()
    };
    let master = open("/dev/ptmx".as_ref());
    let fd = master.as_raw_fd();
    // SAFETY: an open master this function owns.
    assert_eq!(unsafe { libc::grantpt(fd) }, 0, "grantpt");
    // SAFETY: as above.
    assert_eq!(unsafe { libc::unlockpt(fd) }, 0, "unlockpt");
    let name = {
        let _shared = PTSNAME.lock().unwrap();
        // SAFETY: as above; the name is copied before the lock is released.
        let name = unsafe { libc::ptsname(fd) };
        assert!(!name.is_null(), "ptsname");
        // SAFETY: a NUL-terminated string ptsname just returned.
        unsafe { CStr::from_ptr(name) }.to_bytes().to_vec()
    };
    let slave = open(std::ffi::OsStr::from_bytes(&name).as_ref());
    (master, slave)
}

impl Running {
    pub fn start(mut command: Command) -> Running {
        let (terminal, slave) = pty();
        let slave_fd = slave.as_raw_fd();
        // Everything that can fail is done before the child exists.
        let mut shown = terminal.try_clone().unwrap();
        // SAFETY: only async-signal-safe calls between fork and exec: a
        // new session (refused when it is one already) and the terminal.
        unsafe {
            command.pre_exec(move || {
                libc::setsid();
                if libc::ioctl(slave_fd, TIOCSCTTY as _, 0) == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            });
        }
        let child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (send, lines) = mpsc::channel();
        // Owned at once: from here a failure kills and reaps it (Drop).
        let mut running = Running {
            child,
            stdin: None,
            terminal,
            _slave: slave,
            lines,
            stdout: Arc::new(Mutex::new(String::new())),
            stderr: Arc::new(Mutex::new(String::new())),
            readers: Vec::new(),
        };
        running.stdin = running.child.stdin.take();
        // What flare prints at its terminal (the questions, the echo) is
        // read and dropped so the terminal never fills; the thread ends
        // when the last side closes.
        std::thread::spawn(move || {
            let mut buffer = [0u8; 1024];
            while matches!(shown.read(&mut buffer), Ok(n) if n > 0) {}
        });
        let out = running.child.stdout.take().unwrap();
        let kept = Arc::clone(&running.stdout);
        running.readers.push(std::thread::spawn(move || {
            for line in BufReader::new(out).lines() {
                let Ok(line) = line else { return };
                let mut text = kept.lock().unwrap();
                text.push_str(&line);
                text.push('\n');
                drop(text);
                if let Ok(value) = serde_json::from_str(&line) {
                    let _ = send.send(value);
                }
            }
        }));
        let mut err = running.child.stderr.take().unwrap();
        let kept = Arc::clone(&running.stderr);
        running.readers.push(std::thread::spawn(move || {
            let mut text = String::new();
            let _ = err.read_to_string(&mut text);
            kept.lock().unwrap().push_str(&text);
        }));
        running
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Types one line at its terminal, as a person would.
    pub fn type_line(&mut self, line: &str) {
        self.terminal
            .write_all(format!("{line}\n").as_bytes())
            .unwrap();
        self.terminal.flush().unwrap();
    }

    /// Writes `text` on its stdin, then closes it.
    pub fn feed(&mut self, text: &str) {
        let mut stdin = self.stdin.take().unwrap();
        stdin.write_all(text.as_bytes()).unwrap();
    }

    /// The first line `wanted` accepts within `within`.
    pub fn line(&self, what: &str, within: Duration, wanted: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + within;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) if wanted(&line) => return line,
                Ok(_) => {}
                Err(_) => panic!("never printed: {what}"),
            }
        }
    }

    /// Asks it to stop as a service manager does (SIGTERM).
    pub fn terminate(&self) {
        self.signal(libc::SIGTERM);
    }

    /// Asks it to stop as a person at the terminal does (Ctrl-C).
    pub fn interrupt(&self) {
        self.signal(libc::SIGINT);
    }

    fn signal(&self, signal: libc::c_int) {
        let pid = libc::pid_t::try_from(self.pid()).unwrap();
        // SAFETY: a signal to this test's own child, still unreaped.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
    }

    /// Waits up to `within` for it to exit, then its exit code; kills it
    /// and fails the test if it is still running.
    pub fn exit(&mut self, what: &str, within: Duration) -> i32 {
        let deadline = Instant::now() + within;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                self.stdin = None;
                for reader in self.readers.drain(..) {
                    reader.join().unwrap();
                }
                return status.code().unwrap();
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("{what}: still running after {within:?}");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Every JSON line it printed, once it has exited.
    pub fn printed(&self) -> Vec<Value> {
        self.stdout()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    pub fn stdout(&self) -> String {
        self.stdout.lock().unwrap().clone()
    }

    pub fn stderr(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Runs `command` to its end, killed by its own PID and failing the test
/// if it outlives `within`: its exit code and JSON lines.
pub fn finished(command: Command, what: &str, within: Duration) -> (i32, Vec<Value>) {
    let mut running = Running::start(command);
    running.feed("");
    let code = running.exit(what, within);
    (code, running.printed())
}
