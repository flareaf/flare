//! Native-only abuse draft (decision 37; docs/guidelines/app.md F2–F4,
//! docs/guidelines/envelopes.md E3). Never serialize a draft through IPC.

pub enum Report {
    Ready(ReportDraft),
    NotFound,
    UnsupportedTarget,
    Failed,
}

/// A recipient and mailto URI constructed by core, not by the webview.
/// Deliberately neither `Debug` nor `Serialize`: it contains private text.
pub struct ReportDraft {
    address: String,
    url: String,
}

impl ReportDraft {
    pub(crate) fn new(address: String, url: String) -> Self {
        Self { address, url }
    }

    /// Only the validated recipient may be shown if the mail app cannot open.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// Pass directly to the native opener. Never log or return this URI to IPC.
    pub fn url(&self) -> &str {
        &self.url
    }
}
