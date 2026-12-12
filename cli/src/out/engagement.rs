//! Engagements as plain lines: what a link offers, an agent's request and
//! an engagement room's state, every text as core cleaned it and drawn as
//! text (docs/guidelines/envelopes.md E8; docs/guidelines/text.md T1–T3).

use flare_core::engagement::{EngagementPreview, PendingEngagement};
use serde::Serialize;

/// An engagement room this account is in.
#[derive(Debug, Serialize)]
pub struct EngagementLine {
    pub chat: String,
    pub name: Option<String>,
    pub role: &'static str,
    pub state: &'static str,
    pub done_by: Vec<&'static str>,
    /// Unix seconds; `None` until known.
    pub closes_at: Option<u64>,
}

impl EngagementLine {
    pub(super) fn plain(&self) -> String {
        let done = if self.done_by.is_empty() {
            String::new()
        } else {
            format!("\tdone: {}", self.done_by.join(", "))
        };
        format!(
            "{}\t{}\t{}\t{}{done}",
            self.chat,
            self.name.as_deref().unwrap_or("(no name)"),
            self.role,
            self.state,
        )
    }
}

pub(super) fn preview(preview: &EngagementPreview) -> String {
    let checked = if preview.sponsor_verified {
        "verified"
    } else {
        "not verified"
    };
    let mut text = format!(
        "{} ({checked}) asks you to talk with {}, {} · {}\n{}\n{}\n\n{}",
        preview.sponsor_name,
        preview.agent_label,
        preview.ai.name,
        preview.ai.vendor,
        preview.title,
        preview.purpose,
        preview.opener,
    );
    if preview.recipient_is_me == Some(false) {
        text.push_str("\n\nThis link is for someone else.");
    }
    text
}

pub(super) fn request(request: &PendingEngagement) -> String {
    format!(
        "{}\t{}\t{}",
        request.request_id, request.agent_label, request.lander.title
    )
}
