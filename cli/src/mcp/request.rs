//! Transport-independent JSON-RPC 2.0 and MCP planning (ARCHITECTURE.md
//! §6; docs/guidelines/agents.md A1–A4, A8–A10).

use std::time::Instant;

use flare_core::agent_card::Role;
use serde_json::{Map, Number, Value, json};

use super::host::{Advance, Host};
use super::result::ResultPage;
use super::tools::Call;
use super::{describe, log};

pub(crate) const PROTOCOL_VERSION: &str = "2026-07-28";

/// How to run an engagement, for every harness: the text the packages
/// ship (plugins/check.mjs), compiled in from its one source.
const INSTRUCTIONS: &str = include_str!("../../../plugins/shared/engagement.md");

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum Id {
    Text(String),
    Number(Number),
    Null,
}

impl Id {
    pub(super) fn parse(value: Value) -> Option<Self> {
        match value {
            Value::String(text) => Some(Self::Text(text)),
            Value::Number(n) if n.is_i64() || n.is_u64() => Some(Self::Number(n)),
            Value::Null => Some(Self::Null),
            _ => None,
        }
    }
}

pub(crate) struct Request {
    pub(super) id: Option<Id>,
    pub(crate) method: String,
    pub(super) params: Value,
    top_protocol_matches: bool,
}

impl Request {
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, Value> {
        let parsed =
            serde_json::from_slice(bytes).map_err(|_| fault(&Id::Null, -32700, "parse error"))?;
        let Value::Object(mut fields) = parsed else {
            return Err(fault(&Id::Null, -32600, "invalid request"));
        };
        let id = match fields.remove("id") {
            Some(value) => {
                Some(Id::parse(value).ok_or_else(|| fault(&Id::Null, -32600, "invalid request"))?)
            }
            None => None,
        };
        if fields.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Err(fault(
                id.as_ref().unwrap_or(&Id::Null),
                -32600,
                "invalid request",
            ));
        }
        let Some(Value::String(method)) = fields.remove("method") else {
            return Err(fault(
                id.as_ref().unwrap_or(&Id::Null),
                -32600,
                "invalid request",
            ));
        };
        let params = fields.remove("params").unwrap_or(Value::Null);
        let top_protocol_matches = meta_matches(fields.get("_meta"));
        Ok(Self {
            id,
            method,
            params,
            top_protocol_matches,
        })
    }

    pub(crate) fn tool_name(&self) -> Option<&str> {
        if self.method != "tools/call" {
            return None;
        }
        self.params.get("name").and_then(Value::as_str)
    }

    pub(crate) fn supports_protocol(&self) -> bool {
        self.top_protocol_matches
            && meta_matches(self.params.get("_meta"))
            && (self.method != "initialize"
                || self
                    .params
                    .get("protocolVersion")
                    .is_none_or(|value| value.as_str() == Some(PROTOCOL_VERSION)))
    }

    pub(crate) fn plan(self, start: Instant) -> Option<Work> {
        let id = self.id?;
        let (method, outcome, response) = match self.method.as_str() {
            "initialize" => (
                "initialize",
                "ok",
                reply(
                    &id,
                    json!({
                        "protocolVersion": PROTOCOL_VERSION,
                        "capabilities":{"tools":{"listChanged":false}},
                        "serverInfo":{"name":"flare","version":env!("CARGO_PKG_VERSION")},
                        "instructions":INSTRUCTIONS,
                    }),
                ),
            ),
            "ping" => ("ping", "ok", reply(&id, json!({}))),
            "tools/list" => ("tools/list", "ok", reply(&id, describe::list())),
            "tools/call" => {
                if let Some(call) = Call::parse(self.params) {
                    return Some(Work::Tool(id, call));
                }
                (
                    "tools/call",
                    "invalid_params",
                    fault(&id, -32602, "invalid tool arguments"),
                )
            }
            _ => (
                "unknown",
                "method_not_found",
                fault(&id, -32601, "method not found"),
            ),
        };
        log(method, None, outcome, start);
        Some(Work::Ready(id, response))
    }
}

fn meta_matches(meta: Option<&Value>) -> bool {
    meta.is_none_or(|meta| {
        meta.is_object()
            && meta
                .get("protocolVersion")
                .is_none_or(|value| value.as_str() == Some(PROTOCOL_VERSION))
    })
}

pub(crate) enum Work {
    Ready(Id, Value),
    Tool(Id, Call),
}

impl Work {
    pub(super) fn id(&self) -> &Id {
        match self {
            Self::Ready(id, _) | Self::Tool(id, _) => id,
        }
    }

    pub(super) fn tool_name(&self) -> Option<&'static str> {
        match self {
            Self::Ready(..) => None,
            Self::Tool(_, call) => Some(call.name()),
        }
    }

    pub(crate) fn role(&self) -> Option<Role> {
        match self {
            Self::Ready(..) => None,
            Self::Tool(_, call) => call.role(),
        }
    }

    pub(crate) async fn run(self, host: &Host, start: Instant) -> Prepared {
        match self {
            Self::Ready(_, response) => Prepared::Ready(response),
            Self::Tool(id, call) => {
                let name = call.name();
                let result = call.run(host).await;
                log("tools/call", Some(name), result.outcome, start);
                Prepared::Tool(id, result)
            }
        }
    }
}

pub(crate) enum Prepared {
    Ready(Value),
    Tool(Id, ResultPage),
}

impl Prepared {
    pub(crate) fn into_response(self) -> (Value, Option<Advance>) {
        match self {
            Self::Ready(data) => (data, None),
            Self::Tool(id, result) if result.is_invalid() => {
                (fault(&id, -32602, "invalid tool arguments"), None)
            }
            Self::Tool(id, result) => {
                let (payload, advance) = result.into_payload();
                (reply(&id, payload), advance)
            }
        }
    }
}

pub(crate) const fn scope_name(role: Role) -> &'static str {
    match role {
        Role::Read => "read",
        Role::Send => "send",
        Role::React => "react",
        Role::Ask => "ask",
        Role::SendFiles => "files",
    }
}

fn envelope(id: &Id, field: &'static str, value: Value) -> Value {
    let id = match id {
        Id::Text(s) => Value::String(s.clone()),
        Id::Number(n) => Value::Number(n.clone()),
        Id::Null => Value::Null,
    };
    Value::Object(Map::from_iter([
        ("jsonrpc".into(), Value::String("2.0".into())),
        ("id".into(), id),
        (field.into(), value),
    ]))
}

fn reply(id: &Id, result: Value) -> Value {
    envelope(id, "result", result)
}

pub(super) fn fault(id: &Id, code: i32, message: &'static str) -> Value {
    envelope(id, "error", json!({"code":code,"message":message}))
}
