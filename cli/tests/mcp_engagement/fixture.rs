//! What the engagement tests share: the harness's request, the sponsor's
//! confirm, messages_wait until a step, and a link handed to a terminal on
//! stdin (docs/guidelines/agents.md A8–A10; docs/guidelines/envelopes.md E7).

use std::io::Write;
use std::process::Stdio;
use std::time::Duration;

use flare_core::Core;
use flare_core::engagement::{ConfirmEngagement, EngagementEdits, PendingEngagements};
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::pair::eventually;
use crate::process::{Mcp, data};
use crate::support::Terminal;

pub fn ask() -> Value {
    json!({
        "title":"Kitchen remodel quote",
        "purpose":"Gather dates and a budget for the quote.",
        "opener":"Hi! Jordan asked me to collect two things.",
    })
}

/// The sponsor's device sees the request and confirms it as asked.
pub async fn confirm(sponsor: &Core, id: &str) -> String {
    let lander = eventually(|| async {
        let PendingEngagements::List { items } = sponsor.pending_engagements().await else {
            return None;
        };
        items
            .into_iter()
            .find(|item| item.request_id == id)
            .map(|item| item.lander)
    })
    .await;
    let edits = EngagementEdits {
        title: lander.title,
        purpose: lander.purpose,
        opener: lander.opener,
        reply_without_asking: lander.reply_without_asking,
    };
    let ConfirmEngagement::Started { link, .. } = sponsor.confirm_engagement(id, edits).await
    else {
        panic!("the sponsor could not confirm");
    };
    link
}

/// Calls messages_wait until the engagement reaches `state`, keeping every
/// engagement step and text it was handed.
pub async fn until(host: &mut Mcp, state: &str, heard: &mut Vec<Value>) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        assert!(Instant::now() < deadline, "the harness never heard {state}");
        let page = host
            .tool("messages_wait", json!({"timeout_seconds":5}))
            .await;
        for message in data(&page)["messages"].as_array().unwrap() {
            heard.push(message.clone());
        }
        if let Some(event) = heard
            .iter()
            .find(|message| message["engagement"]["state"] == state)
        {
            return event["engagement"].clone();
        }
    }
}

pub fn states(heard: &[Value]) -> Vec<&str> {
    heard
        .iter()
        .filter_map(|message| message["engagement"]["state"].as_str())
        .collect()
}

/// Runs `flare <args> -` with `link` on stdin, never in argv.
pub fn with_link(terminal: &Terminal, args: &[&str], link: &str) -> (i32, Vec<Value>) {
    let mut child = terminal
        .command(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(link.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let lines = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (output.status.code().unwrap(), lines)
}
