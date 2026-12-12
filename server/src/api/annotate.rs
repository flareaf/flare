//! Reads the `x-flare` note on every operation and turns it into what a
//! reviewer sees (ARCHITECTURE.md §5, §6; docs/threesix-lineage.md build
//! order): a first line on the operation naming its transport, ring and
//! standing, and one table of every operation in the document. An
//! operation without a valid note fails the build of the reference, so no
//! action ships without a stated transport.

use std::io;

use serde_json::{Map, Value, json};

/// The transports an operation may name: key, short label, what it means.
const TRANSPORTS: &[(&str, &str, &str)] = &[
    (
        "https",
        "HTTPS request",
        "One request, one response, over HTTP/2 (HTTP/3 where both ends offer it) and TLS 1.3. JSON unless a media type says otherwise; errors are RFC 9457 problem details.",
    ),
    (
        "https-mls",
        "HTTPS, raw MLS body",
        "The same, with an MLS message (`message/mls`, RFC 9420) as the body. The server stores and forwards it unread.",
    ),
    (
        "ndjson-stream",
        "NDJSON stream",
        "One long-lived HTTPS response, one JSON value per line, resumable on `since_seq`, with `ping`, `reset` and `end` lines (ARCHITECTURE.md §5, ThreeSix G6). Server to client only; the client acknowledges with a separate request.",
    ),
    (
        "long-poll",
        "HTTPS long-poll",
        "A GET the server holds until the state changes or the wait ends (`Prefer: wait`, RFC 7240). For a one-time wait by a party that has no mailbox yet.",
    ),
    (
        "resumable-upload",
        "Resumable upload",
        "Resumable Uploads for HTTP (IETF httpbis draft, in working-group last call; the successor of tus): start, append at an offset, ask for the offset after a drop.",
    ),
    (
        "range-download",
        "Ranged download",
        "HTTPS GET with byte ranges (RFC 9110), so a dropped download resumes.",
    ),
    (
        "mcp",
        "MCP tool call",
        "A `tools/call` of the Model Context Protocol, revision 2026-07-28: newline-delimited JSON-RPC over stdio, or one POST per message over Streamable HTTP.",
    ),
    (
        "mcp-http",
        "MCP Streamable HTTP",
        "The MCP endpoint itself: one POST per JSON-RPC message, no session, the reply as JSON or a request-scoped event stream.",
    ),
    (
        "oauth",
        "OAuth 2.1 over HTTPS",
        "Authorization code with PKCE: well-known JSON documents for discovery (RFC 9728, RFC 8414), a browser redirect to authorize, form-encoded requests for tokens.",
    ),
];

const STANDINGS: &[(&str, &str)] = &[
    ("decided", "Decided"),
    ("implied", "Needed by a decision; the shape is a proposal"),
    ("proposed", "Proposed, not decided"),
];

pub(super) const METHODS: &[&str] = &["get", "put", "post", "delete", "patch", "head"];

/// Annotates one OpenAPI document in place. A document without paths is
/// left alone.
pub fn annotate(document: &mut Value) -> io::Result<()> {
    let mut rows = Vec::new();
    let mut used = Vec::new();
    let Some(paths) = document.get_mut("paths").and_then(Value::as_object_mut) else {
        return Ok(());
    };
    for (path, item) in paths.iter_mut() {
        for method in METHODS {
            let Some(operation) = item.get_mut(*method).and_then(Value::as_object_mut) else {
                continue;
            };
            let call = format!("{} {path}", method.to_uppercase());
            let note = Note::read(operation, &call)?;
            if !used.contains(&note.transport.0) {
                used.push(note.transport.0);
            }
            rows.push(format!(
                "| `{call}` | {} | {} | {} | {} |",
                note.transport.1,
                auth(operation),
                note.ring,
                note.standing_line(),
            ));
            note.write(operation);
        }
    }
    if rows.is_empty() {
        return Ok(());
    }

    let legend: Vec<String> = TRANSPORTS
        .iter()
        .filter(|transport| used.contains(&transport.0))
        .map(|(_, label, meaning)| format!("| {label} | {meaning} |"))
        .collect();
    let table = format!(
        "\n## Every operation and its transport\n\n| Transport | What it means |\n|---|---|\n{}\n\n| Operation | Transport | Proves itself by | Ring | Standing |\n|---|---|---|---|---|\n{}\n",
        legend.join("\n"),
        rows.join("\n"),
    );
    if let Some(Value::String(description)) = document.pointer_mut("/info/description") {
        description.push_str(&table);
    }
    Ok(())
}

/// One operation's `x-flare` note, checked.
struct Note {
    transport: &'static (&'static str, &'static str, &'static str),
    ring: u64,
    standing: &'static (&'static str, &'static str),
    source: String,
}

impl Note {
    fn read(operation: &Map<String, Value>, call: &str) -> io::Result<Self> {
        let bad = |what: &str| io::Error::other(format!("{call}: x-flare {what}"));
        let note = operation.get("x-flare").ok_or_else(|| bad("is missing"))?;
        let text = |key: &str| note.get(key).and_then(Value::as_str);
        let transport = text("transport")
            .and_then(|key| TRANSPORTS.iter().find(|t| t.0 == key))
            .ok_or_else(|| bad("names no known transport"))?;
        let standing = text("status")
            .and_then(|key| STANDINGS.iter().find(|s| s.0 == key))
            .ok_or_else(|| bad("status is not decided, implied or proposed"))?;
        let ring = note
            .get("ring")
            .and_then(Value::as_u64)
            .ok_or_else(|| bad("has no ring"))?;
        let source = text("source")
            .ok_or_else(|| bad("has no source"))?
            .to_owned();
        Ok(Self {
            transport,
            ring,
            standing,
            source,
        })
    }

    fn standing_line(&self) -> String {
        format!("{}: {}", self.standing.1, self.source)
    }

    /// Puts the note where a reader of the operation sees it first.
    fn write(&self, operation: &mut Map<String, Value>) {
        let first = format!(
            "Transport: {}. Ring {}. {}.",
            self.transport.1,
            self.ring,
            self.standing_line(),
        );
        let rest = operation
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default();
        operation.insert(
            "description".to_owned(),
            json!(format!("{first}\n\n{rest}")),
        );
        if self.standing.0 == "proposed" {
            operation.insert("x-scalar-stability".to_owned(), json!("experimental"));
        }
    }
}

/// The security schemes an operation accepts, as text.
fn auth(operation: &Map<String, Value>) -> String {
    let names: Vec<String> = operation
        .get("security")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .flat_map(|requirement| requirement.keys().map(|name| format!("`{name}`")))
        .collect();
    if names.is_empty() {
        "nothing".to_owned()
    } else {
        names.join(" or ")
    }
}
