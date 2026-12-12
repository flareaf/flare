//! A real terminal host and sponsor for the pairing journey (A2, A5;
//! wireframe 5.3). Never echo captured process output on assertion failure.

use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use flare_core::outcome::{AnswerPairing, CreateKeys, FindPairing, Publish};
use flare_core::secrets::MemorySecrets;
use flare_core::{CellAddr, Core, Settings};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::support::{Cell, Terminal};

const WAIT: Duration = Duration::from_secs(25);
static CELL_START: Mutex<()> = Mutex::new(());

pub fn cell() -> Cell {
    let _start = CELL_START.lock().unwrap();
    Cell::start()
}

pub struct Sponsor {
    pub core: Core,
    run: tokio::task::JoinHandle<()>,
    _data: tempfile::TempDir,
}

impl Sponsor {
    pub async fn start(cell: &Cell) -> Self {
        let data = tempfile::tempdir().unwrap();
        let (_, port) = cell.url.rsplit_once(':').unwrap();
        let host = format!("localhost:{port}");
        let settings = Settings {
            data_dir: data.path().to_path_buf(),
            cell: CellAddr {
                host: host.clone(),
                base: cell.url.clone(),
            },
            server: host,
        };
        let core = Core::new(settings, Arc::<MemorySecrets>::default(), Box::new(|_| {}));
        assert_eq!(core.create_keys("Jordan").await, CreateKeys::Created);
        assert!(matches!(core.publish().await, Publish::Ready { .. }));
        let online = core.clone();
        let run = tokio::spawn(async move { online.run().await });
        Self {
            core,
            run,
            _data: data,
        }
    }

    pub async fn answer(&self, code: &str) -> String {
        let FindPairing::Found { pairing_id } = self.core.find_pairing(code).await else {
            panic!("sponsor could not find the pairing");
        };
        assert_eq!(
            self.core.answer_pairing(&pairing_id).await,
            AnswerPairing::Answered
        );
        pairing_id
    }
}

impl Drop for Sponsor {
    fn drop(&mut self) {
        self.run.abort();
    }
}

pub fn command(terminal: &Terminal, args: &[&str]) -> Command {
    let mut command = terminal.command(args);
    command.env_remove("FLARE_AGENT");
    command
}

pub fn run(command: &mut Command) -> (i32, Vec<Value>) {
    let output = command.output().unwrap();
    assert!(!contains_agent_token(&output.stdout), "token in stdout");
    assert!(!contains_agent_token(&output.stderr), "token in stderr");
    let lines = output
        .stdout
        .split(|&byte| byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).expect("expected one JSON fact per line"))
        .collect();
    (output.status.code().unwrap(), lines)
}

pub struct Host {
    child: Child,
    lines: mpsc::UnboundedReceiver<Result<Value, &'static str>>,
    stderr: Option<JoinHandle<bool>>,
}

impl Host {
    pub fn start(terminal: &Terminal, args: &[&str]) -> Self {
        let mut child = command(terminal, args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, lines) = mpsc::unbounded_channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).split(b'\n') {
                let result = line.map_err(|_| "could not read stdout").and_then(|line| {
                    if contains_agent_token(&line) {
                        return Err("token in stdout");
                    }
                    serde_json::from_slice(&line).map_err(|_| "expected one JSON fact per line")
                });
                if send.send(result).is_err() {
                    break;
                }
            }
        });
        let mut pipe = child.stderr.take().unwrap();
        let stderr = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            pipe.read_to_end(&mut bytes).expect("could not read stderr");
            contains_agent_token(&bytes)
        });
        Self {
            child,
            lines,
            stderr: Some(stderr),
        }
    }

    pub async fn event(&mut self, name: &str) -> Value {
        let value = timeout(WAIT, self.lines.recv())
            .await
            .unwrap_or_else(|_| panic!("never printed {name}"))
            .unwrap_or_else(|| panic!("stdout closed before {name}"))
            .unwrap_or_else(|error| panic!("{error}"));
        assert!(value["event"] == name, "expected {name} as the next fact");
        value
    }

    pub async fn finish(mut self, code: i32) {
        assert!(
            timeout(WAIT, self.lines.recv()).await.unwrap().is_none(),
            "unexpected output after the last fact"
        );
        assert!(
            !self.stderr.take().unwrap().join().unwrap(),
            "token in stderr"
        );
        assert_eq!(self.child.wait().unwrap().code(), Some(code));
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn contains_agent_token(bytes: &[u8]) -> bool {
    // Same selector and secret lengths/alphabet as scripts/hooks/pre-commit.
    bytes.windows(66).any(|candidate| {
        candidate.starts_with(b"flare_")
            && candidate[6..22]
                .iter()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
            && candidate[22] == b'_'
            && candidate[23..]
                .iter()
                .all(|&byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    })
}
