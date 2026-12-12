//! A harness speaking the real stdio binding without logging the child or its
//! messages (ARCHITECTURE.md §6; docs/guidelines/agents.md A2).

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::pairing_fixture::command;
use crate::support::Terminal;

const IO_WAIT: Duration = Duration::from_secs(12);
pub const MCP: &[&str] = &["--agent", "deploybot", "mcp"];

pub async fn private_chat(mcp: &mut Mcp) -> String {
    // The Welcome and encrypted sponsor profile arrive separately.
    timeout(Duration::from_secs(5), async {
        loop {
            let result = mcp.tool("conversations_list", json!({})).await;
            let chat = data(&result)
                .as_array()
                .unwrap()
                .iter()
                .find(|chat| chat["with_sponsor"] == true)
                .unwrap();
            assert_eq!(chat["people"], 1);
            assert_eq!(chat["agents"], 1);
            if chat["title"] == json!({"untrusted_text":"Jordan"}) {
                return chat["conversation_id"].as_str().unwrap().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the sponsor profile has not arrived")
}

pub struct Mcp {
    child: Child,
    input: Option<ChildStdin>,
    rows: mpsc::UnboundedReceiver<Result<Value, &'static str>>,
    stderr: Option<JoinHandle<String>>,
    next_id: u32,
    /// How long a response may take; a long transfer sets more.
    pub wait: Duration,
}

impl Mcp {
    pub fn start(terminal: &Terminal, args: &[&str]) -> Self {
        // Terminal::command supplies --json on purpose: stdio always wins.
        let mut child = command(terminal, args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (send, rows) = mpsc::unbounded_channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).split(b'\n') {
                let result = line
                    .map_err(|_| "could not read MCP stdout")
                    .and_then(|line| {
                        serde_json::from_slice(&line).map_err(|_| "MCP stdout was not JSON-RPC")
                    });
                if send.send(result).is_err() {
                    break;
                }
            }
        });
        let mut pipe = child.stderr.take().unwrap();
        let stderr = std::thread::spawn(move || {
            let mut log = String::new();
            pipe.read_to_string(&mut log).unwrap();
            log
        });
        Self {
            child,
            input,
            rows,
            stderr: Some(stderr),
            next_id: 1,
            wait: IO_WAIT,
        }
    }

    pub fn write(&mut self, bytes: &[u8]) {
        self.input.as_mut().unwrap().write_all(bytes).unwrap();
    }

    pub fn begin(&mut self, method: &str, params: Value) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        self.write(&wire(
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        ));
        id
    }

    pub fn notify(&mut self, method: &str, params: Value) {
        self.write(&wire(
            json!({"jsonrpc":"2.0","method":method,"params":params}),
        ));
    }

    pub fn begin_tool(&mut self, name: &str, arguments: Value) -> u32 {
        self.begin("tools/call", json!({"name":name,"arguments":arguments}))
    }

    pub async fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.begin(method, params);
        self.response(id).await
    }

    pub async fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let id = self.begin_tool(name, arguments);
        self.tool_response(id).await
    }

    pub async fn tool_response(&mut self, id: u32) -> Value {
        let mut response = self.response(id).await;
        let result = response["result"].take();
        let text = result["content"][0]["text"]
            .as_str()
            .expect("tool text result");
        assert_eq!(result["content"][0]["type"], "text");
        let duplicate: Value = serde_json::from_str(text).expect("tool text is JSON");
        assert!(
            result["structuredContent"] == duplicate,
            "tool result forms disagree"
        );
        result
    }

    pub async fn response(&mut self, id: u32) -> Value {
        let value = self.next().await;
        assert!(value["id"] == id, "unexpected response id");
        value
    }

    pub async fn next(&mut self) -> Value {
        let value = timeout(self.wait, self.rows.recv())
            .await
            .expect("MCP response deadline elapsed")
            .expect("MCP stdout closed before replying")
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(value["jsonrpc"], "2.0");
        value
    }

    pub async fn finish(mut self) -> String {
        drop(self.input.take());
        assert!(
            timeout(IO_WAIT, self.rows.recv()).await.unwrap().is_none(),
            "unexpected MCP output at EOF"
        );
        assert_eq!(self.child.wait().unwrap().code(), Some(0));
        self.stderr.take().unwrap().join().unwrap()
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wire(value: Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(&value).unwrap();
    bytes.push(b'\n');
    bytes
}

pub fn data(result: &Value) -> &Value {
    assert!(result["isError"] == false, "unexpected tool failure");
    &result["structuredContent"]
}

pub fn error_code(result: &Value) -> &str {
    assert!(result["isError"] == true, "expected a tool refusal");
    result["structuredContent"]["error"]
        .as_str()
        .expect("typed tool error")
}
