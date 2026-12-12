//! `flare devices` as lines: this account's devices, the device asking to
//! be linked, the comparison code shown here for the person to type on the
//! new device, history transfers and removals. Device names and ids are for
//! the person at this terminal; no message text is ever printed
//! (docs/guidelines/mirror.md M3, M7; docs/guidelines/keys.md K8; names as
//! core cleaned them, docs/guidelines/text.md T1, T2).

use serde::Serialize;

/// One step of `flare devices`.
#[derive(Debug, Default, Serialize)]
pub struct DevicesLine {
    pub step: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub this: Option<bool>,
    /// Unix seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asked_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comparison: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<&'static str>,
    /// Unix seconds when a history transfer is due.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due_at: Option<u64>,
}

impl DevicesLine {
    pub fn device(
        id: String,
        name: Option<String>,
        os: Option<String>,
        this: bool,
        last_seen: Option<u64>,
    ) -> Self {
        Self {
            step: "device",
            id: Some(id),
            name,
            os,
            this: Some(this),
            last_seen,
            ..Self::default()
        }
    }

    pub fn approve_ask(name: String, os: String, asked_seconds: u64) -> Self {
        Self {
            step: "approve_ask",
            name: Some(name),
            os: Some(os),
            asked_seconds: Some(asked_seconds),
            ..Self::default()
        }
    }

    pub fn approved(comparison: String) -> Self {
        Self {
            step: "approved",
            comparison: Some(comparison),
            ..Self::default()
        }
    }

    pub fn linked(id: String, name: String) -> Self {
        Self {
            step: "linked",
            id: Some(id),
            name: Some(name),
            ..Self::default()
        }
    }

    pub fn history(
        status: &'static str,
        id: Option<String>,
        name: Option<String>,
        due_at: Option<u64>,
    ) -> Self {
        Self {
            step: "history",
            id,
            name,
            status: Some(status),
            due_at,
            ..Self::default()
        }
    }

    pub fn removed(id: String, status: &'static str) -> Self {
        Self {
            step: "removed",
            id: Some(id),
            status: Some(status),
            ..Self::default()
        }
    }

    pub(super) fn plain(&self) -> String {
        let id = self.id.as_deref().unwrap_or_default();
        let name = self.name.as_deref().unwrap_or("(no name)");
        let status = self.status.unwrap_or_default();
        match self.step {
            "device" => {
                let mut line = format!("{id}  {name}");
                if let Some(os) = &self.os {
                    line.push_str(&format!("  {os}"));
                }
                if self.this == Some(true) {
                    line.push_str("  (this device)");
                } else if let Some(seen) = self.last_seen {
                    line.push_str(&format!("  last seen {seen}"));
                }
                line
            }
            "approve_ask" => format!(
                "{name} ({}) asked to join this account {}s ago.",
                self.os.as_deref().unwrap_or("unknown"),
                self.asked_seconds.unwrap_or_default()
            ),
            "approved" => format!("Code: {}", self.comparison.as_deref().unwrap_or_default()),
            "linked" => format!("linked {name} as {id}"),
            "history" => match (&self.id, self.due_at) {
                (Some(_), Some(due)) => format!("history {status} for {name} ({id}), due {due}"),
                (_, Some(due)) => format!("history {status}, due {due}"),
                _ => format!("history {status}"),
            },
            "removed" => format!("{id} {status}"),
            step => step.to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::out::Out;

    fn json(line: DevicesLine) -> String {
        serde_json::to_string(&Out::Devices(Box::new(line))).unwrap_or_default()
    }

    #[test]
    fn devices_json_lines_are_stable() {
        let cases = [
            (
                DevicesLine::device("d1@eu1".into(), Some("Mac".into()), None, true, Some(7)),
                r#"{"event":"devices","step":"device","id":"d1@eu1","name":"Mac","this":true,"last_seen":7}"#,
            ),
            (
                DevicesLine::approve_ask("Ada's phone".into(), "ios".into(), 12),
                r#"{"event":"devices","step":"approve_ask","name":"Ada's phone","os":"ios","asked_seconds":12}"#,
            ),
            (
                DevicesLine::approved("4821 0937".into()),
                r#"{"event":"devices","step":"approved","comparison":"4821 0937"}"#,
            ),
            (
                DevicesLine::linked("d2@eu1".into(), "Ada's phone".into()),
                r#"{"event":"devices","step":"linked","id":"d2@eu1","name":"Ada's phone"}"#,
            ),
            (
                DevicesLine::history("outgoing", Some("d2@eu1".into()), Some("P".into()), Some(9)),
                r#"{"event":"devices","step":"history","id":"d2@eu1","name":"P","status":"outgoing","due_at":9}"#,
            ),
            (
                DevicesLine::removed("d2@eu1".into(), "removed"),
                r#"{"event":"devices","step":"removed","id":"d2@eu1","status":"removed"}"#,
            ),
        ];
        for (line, want) in cases {
            assert_eq!(json(line), want);
        }
    }
}
