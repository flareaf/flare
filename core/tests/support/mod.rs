//! A real cell for core's tests: the server binary from ../server, built
//! and started on a free port with its own files, and a proxy that can lose
//! an answer the cell gave, and the people every test makes
//! (docs/guidelines/app.md F3, F5; docs/guidelines/keys.md K1;
//! roadmap tasks 07b and 01).

#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

pub mod devices;
pub mod federation;
pub mod pdf;
pub mod people;
pub mod proxy;
pub mod turn;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use flare_core::outcome::Event;
use flare_core::secrets::MemorySecrets;
use flare_core::{CellAddr, Core, Settings};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;

/// The server, built once per test binary under its own pinned toolchain.
static SERVER: LazyLock<PathBuf> = LazyLock::new(|| {
    // A reviewed cell can be rehearsed before its source lands locally.
    // An explicitly requested binary must exist; never fall back silently.
    if let Some(path) = std::env::var_os("FLARE_TEST_SERVER_BINARY") {
        let path = PathBuf::from(path);
        assert!(
            path.is_absolute() && path.is_file(),
            "FLARE_TEST_SERVER_BINARY must name an absolute executable path"
        );
        return path;
    }
    let server = Path::new(env!("CARGO_MANIFEST_DIR")).join("../server");
    let status = std::process::Command::new("cargo")
        .args(["build", "--quiet", "--locked", "--bin", "flare-server"])
        .current_dir(&server)
        .env_remove("RUSTUP_TOOLCHAIN")
        .env_remove("CARGO_TARGET_DIR")
        .status()
        .expect("cargo");
    assert!(status.success(), "the server builds");
    server.join("target/debug/flare-server")
});

// Hold the handoff from a free port to the child bind. Concurrent tests
// could otherwise select the same port before either child has bound it.
static CELL_START: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const CELL_LOG: &str = "cell.log";

pub struct Cell {
    pub addr: CellAddr,
    pub port: u16,
    _child: Child,
    _dir: tempfile::TempDir,
}

impl Cell {
    pub fn database(&self) -> PathBuf {
        self._dir.path().join("flare.db")
    }

    /// Assert delivery actually reached the cell before checking its log
    /// for private fixture text. Never print a matching line (O1).
    pub fn assert_never_logged(&self, texts: &[&str]) {
        let log = std::fs::read_to_string(self._dir.path().join(CELL_LOG)).unwrap();
        assert!(
            log.lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .any(|line| line["route"] == "/v1/groups/{group_id}/messages"
                    && line["method"] == "POST"
                    && line["status"] == 202),
            "the cell log did not capture an accepted encrypted message"
        );
        for (fixture, text) in texts.iter().enumerate() {
            assert!(!log.contains(text), "cell log contains fixture {fixture}");
        }
    }

    pub async fn start() -> Cell {
        Self::start_with(&[]).await
    }

    pub async fn start_with(env: &[(&str, &str)]) -> Cell {
        let _start = CELL_START.lock().await;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        Self::start_reserved(listener, env).await
    }

    async fn start_reserved(listener: std::net::TcpListener, env: &[(&str, &str)]) -> Cell {
        let binary = SERVER.clone();
        let dir = tempfile::tempdir().unwrap();
        let port = listener.local_addr().unwrap().port();
        let host = format!("localhost:{port}");
        let at = |name: &str| dir.path().join(name).display().to_string();
        let log_path = dir.path().join(CELL_LOG);
        let log = std::fs::File::create(&log_path).unwrap();
        drop(listener);
        let mut child = Command::new(binary)
            // A disposable cell never inherits provider or peer settings.
            .env_clear()
            .env("FLARE_LISTEN", format!("127.0.0.1:{port}"))
            .env("FLARE_CELL_HOST", &host)
            .env("FLARE_DB", at("flare.db"))
            .env("FLARE_CELL_KEY", at("cell.key"))
            .env("FLARE_BLOBS", format!("file://{}", at("blobs")))
            .env("FLARE_UPLOAD_DIR", at("uploads"))
            // Off unless set (docs/guidelines/release.md R7); tests pair
            // agents, and a test of the switch passes `off`.
            .env("FLARE_AGENTS", "on")
            .envs(env.iter().copied())
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let addr = CellAddr {
            host,
            base: format!("http://127.0.0.1:{port}"),
        };
        let client = flare_core::net::Client::new(addr.clone()).unwrap();
        for _ in 0..200 {
            if let Some(status) = child.try_wait().unwrap() {
                panic!(
                    "the cell exited {status}: {}",
                    std::fs::read_to_string(&log_path).unwrap_or_default()
                );
            }
            if client.get("/v1/cell").await.is_ok() {
                return Cell {
                    addr,
                    port,
                    _child: child,
                    _dir: dir,
                };
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!(
            "the cell did not start: {}",
            std::fs::read_to_string(&log_path).unwrap_or_default()
        );
    }
}

/// One install of the app: a data directory and a keychain that outlive
/// the `Core` running on them, so a test can restart it.
pub struct Device {
    pub dir: tempfile::TempDir,
    pub secrets: Arc<MemorySecrets>,
    pub addr: CellAddr,
    // Apps on this install whose Core has not dropped yet.
    live: Arc<AtomicUsize>,
    #[cfg(feature = "test-clock")]
    clock: Option<flare_core::TestClock>,
    #[cfg(feature = "test-clock")]
    turn_clock: Option<flare_core::TestClock>,
    #[cfg(feature = "test-clock")]
    call_clock: Option<flare_core::TestClock>,
    #[cfg(feature = "test-clock")]
    wall_ahead: u64,
}

pub struct Running {
    pub core: Core,
    pub events: Arc<Mutex<Vec<Event>>>,
    task: tokio::task::JoinHandle<()>,
    // Resolves once the last clone of `core` has dropped; `stop` takes it.
    gone: Option<oneshot::Receiver<()>>,
    // Keep the install directory until after the core and task fields drop.
    device: Option<Device>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Running {
    /// Stop the process-equivalent before reopening its install. Aborting
    /// `run` aborts the tasks it spawned (the receipt payer, transfers),
    /// but the runtime drops them, and their clones of the Core, on its
    /// own threads after this task has ended. Until the last clone goes,
    /// the store and its profile lock stay held, as by a process that has
    /// not exited yet, and the next app on this install finds it busy.
    pub async fn stop(mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
        let gone = self.gone.take();
        drop(self);
        if let Some(gone) = gone {
            assert!(
                tokio::time::timeout(Duration::from_secs(20), gone)
                    .await
                    .is_ok(),
                "a task still holds the stopped app's Core"
            );
        }
    }
}

/// The listener's half of an app: its events, and a sender that drops with
/// the listener, so only after the last clone of its Core. The Core drops
/// its session, with the store and its profile lock, before its listener.
struct Heard {
    events: Arc<Mutex<Vec<Event>>>,
    _alive: oneshot::Sender<()>,
    _live: Live,
}

impl Heard {
    fn push(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }
}

/// One app counted on its install until its Core, store and lock are gone.
struct Live(Arc<AtomicUsize>);

impl Drop for Live {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Device {
    pub fn new(addr: &CellAddr) -> Device {
        Device {
            dir: tempfile::tempdir().unwrap(),
            secrets: Arc::new(MemorySecrets::default()),
            addr: addr.clone(),
            live: Arc::new(AtomicUsize::new(0)),
            #[cfg(feature = "test-clock")]
            clock: None,
            #[cfg(feature = "test-clock")]
            turn_clock: None,
            #[cfg(feature = "test-clock")]
            call_clock: None,
            #[cfg(feature = "test-clock")]
            wall_ahead: 0,
        }
    }

    #[cfg(feature = "test-clock")]
    pub fn with_clock(mut self, clock: flare_core::TestClock) -> Self {
        self.clock = Some(clock);
        self
    }

    #[cfg(feature = "test-clock")]
    pub fn with_turn_clock(mut self, clock: flare_core::TestClock) -> Self {
        self.turn_clock = Some(clock);
        self
    }

    /// Runs this install's wall clock ahead of the cell's for pins.
    #[cfg(feature = "test-clock")]
    pub fn with_wall_ahead(mut self, millis: u64) -> Self {
        self.wall_ahead = millis;
        self
    }

    #[cfg(feature = "test-clock")]
    pub fn with_call_clock(mut self, clock: flare_core::TestClock) -> Self {
        self.call_clock = Some(clock);
        self
    }

    /// Starts the app on this install, without its mailbox loop.
    #[track_caller]
    pub fn open(&self) -> (Core, Arc<Mutex<Vec<Event>>>) {
        let (core, events, _) = self.open_watched();
        (core, events)
    }

    /// `open`, and what resolves once that Core and every clone are gone.
    #[track_caller]
    fn open_watched(&self) -> (Core, Arc<Mutex<Vec<Event>>>, oneshot::Receiver<()>) {
        if self.live.fetch_add(1, Ordering::SeqCst) > 0 {
            self.assert_unlocked();
        }
        let events = Arc::new(Mutex::new(Vec::new()));
        let (alive, gone) = oneshot::channel();
        let heard = Heard {
            events: Arc::clone(&events),
            _alive: alive,
            _live: Live(Arc::clone(&self.live)),
        };
        let core = Core::new(
            Settings {
                data_dir: self.dir.path().to_path_buf(),
                cell: self.addr.clone(),
                server: "test.server".to_owned(),
            },
            self.secrets.clone(),
            Box::new(move |event| heard.push(event)),
        );
        #[cfg(feature = "test-clock")]
        let core = if let Some(clock) = &self.clock {
            core.with_test_clock(clock.clone()).unwrap()
        } else {
            core
        };
        #[cfg(feature = "test-clock")]
        let core = if let Some(clock) = &self.turn_clock {
            core.with_test_turn_clock(clock.clone()).unwrap()
        } else {
            core
        };
        #[cfg(feature = "test-clock")]
        let core = if let Some(clock) = &self.call_clock {
            core.with_test_call_clock(clock.clone()).unwrap()
        } else {
            core
        };
        #[cfg(feature = "test-clock")]
        core.set_test_wall_ahead(self.wall_ahead);
        (core, events, gone)
    }

    /// Starts the app with its mailbox loop running.
    #[track_caller]
    pub fn start(&self) -> Running {
        let (core, events, gone) = self.open_watched();
        let runner = core.clone();
        let task = tokio::spawn(async move { runner.run().await });
        Running {
            core,
            events,
            task,
            gone: Some(gone),
            device: None,
        }
    }

    /// An earlier app on this install whose Core still holds its store keeps
    /// the profile lock, and the new app would find the store busy: its
    /// calls fail with State and its mailbox loop backs off for 30 seconds.
    /// A dropped `Running` aborts its tasks without waiting for them; only
    /// `Running::stop` waits until they have let go.
    #[track_caller]
    fn assert_unlocked(&self) {
        let Ok(file) = std::fs::File::open(self.dir.path().join("flare.lock")) else {
            return;
        };
        assert!(
            !matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
            "an earlier app on this install still holds its store; stop it first"
        );
    }
}

/// Polls `check` until it gives a value, for up to 20 seconds.
pub async fn eventually<T, F, Fut>(what: &str, mut check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    for _ in 0..200 {
        if let Some(value) = check().await {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("never happened: {what}");
}
