//! MCP tool result projection and notification checkpoint (ARCHITECTURE.md
//! §6; docs/guidelines/app.md F4).

use flare_core::agents::host::{HostEnded, HostError, HostSend};
use serde_json::{Map, Value, json};

use super::host::Advance;

pub(crate) struct ResultPage {
    data: Value,
    is_error: bool,
    /// Arguments the tool could judge only by doing the work: a JSON-RPC
    /// invalid-params fault, as a parse failure is.
    invalid: bool,
    pub outcome: &'static str,
    advance: Option<Advance>,
}

impl ResultPage {
    pub(super) fn ok(data: Value, outcome: &'static str) -> Self {
        Self {
            data,
            outcome,
            is_error: false,
            invalid: false,
            advance: None,
        }
    }

    pub(super) fn with_advance(self, advance: Option<Advance>) -> Self {
        Self { advance, ..self }
    }

    pub(super) fn invalid_params() -> Self {
        Self {
            invalid: true,
            ..Self::refusal("invalid_params")
        }
    }

    pub(super) fn is_invalid(&self) -> bool {
        self.invalid
    }

    /// Adds `key` to a result that is no error.
    pub(super) fn with_field(mut self, key: &str, value: Value) -> Self {
        if let (false, Some(fields)) = (self.is_error, self.data.as_object_mut()) {
            fields.insert(key.to_owned(), value);
        }
        self
    }

    /// Adds `key` to a typed refusal.
    pub(super) fn with_error_field(mut self, key: &str, value: Value) -> Self {
        if let (true, Some(fields)) = (self.is_error, self.data.as_object_mut()) {
            fields.insert(key.to_owned(), value);
        }
        self
    }

    pub(super) fn error(error: HostError) -> Self {
        Self::refusal(match error {
            HostError::NoSuchChat => "no_such_conversation",
            HostError::NoSuchMessage => "no_such_message",
            HostError::NoAttachment => "no_attachment",
            // The largest plain size that fits, so a harness can split or stop.
            HostError::TooLarge { max: Some(max) } => {
                return Self {
                    data: json!({"error":"too_large","max_bytes":max}),
                    ..Self::refusal("too_large")
                };
            }
            HostError::TooLarge { max: None } => "too_large",
            HostError::NotAllowed => "not_allowed",
            HostError::Unavailable => "unavailable",
            HostError::Busy => "busy",
            HostError::Interrupted => "interrupted",
            HostError::FileRefused => "file_refused",
            HostError::Ended(HostEnded::Revoked) => "revoked",
            HostError::Ended(HostEnded::Expired) => "expired",
        })
    }

    /// A typed refusal: `{"error": code}`.
    pub(super) fn refusal(code: &'static str) -> Self {
        Self {
            data: json!({"error":code}),
            outcome: code,
            is_error: true,
            invalid: false,
            advance: None,
        }
    }

    pub(super) fn into_payload(self) -> (Value, Option<Advance>) {
        let content = Value::Array(vec![Value::Object(Map::from_iter([
            ("type".into(), Value::String("text".into())),
            ("text".into(), Value::String(self.data.to_string())),
        ]))]);
        let payload = Value::Object(Map::from_iter([
            ("content".into(), content),
            ("structuredContent".into(), self.data),
            ("isError".into(), Value::Bool(self.is_error)),
        ]));
        (payload, self.advance)
    }
}

pub(super) fn send_result(send: HostSend, id_field: &'static str) -> ResultPage {
    match send {
        HostSend::Sent { message_id } => {
            ResultPage::ok(json!({"state":"sent",(id_field):message_id}), "sent")
        }
        HostSend::Held { send_id } => {
            ResultPage::ok(json!({"state":"held","send_id":send_id}), "held")
        }
        HostSend::HeldAsk { send_id, ask_id } => ResultPage::ok(
            json!({"state":"held","send_id":send_id,"ask_id":ask_id}),
            "held",
        ),
        // Still uploading: the verdict under send_id says how it ended.
        HostSend::Sending { send_id } => {
            ResultPage::ok(json!({"state":"sending","send_id":send_id}), "sending")
        }
        HostSend::Status => ResultPage::ok(json!({"state":"sent"}), "sent"),
        HostSend::Refused | HostSend::NoMedia => {
            ResultPage::ok(json!({"state":"refused"}), "refused")
        }
        HostSend::Failed(error) => ResultPage::error(error),
    }
}
