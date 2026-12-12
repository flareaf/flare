//! Linking this directory as a new device, as lines: the link window with
//! its QR, then the offer from the approving device. The comparison code is
//! never printed here: the person types it from the other device
//! (docs/guidelines/keys.md K8; docs/guidelines/mirror.md M7; names as
//! core cleaned them, docs/guidelines/text.md T1, T2).

use serde::Serialize;

/// One step of `flare link`.
#[derive(Debug, Serialize)]
pub struct LinkLine {
    pub step: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// Unix seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approved_on: Option<String>,
    /// The terminal QR of `link`, plain output only.
    #[serde(skip)]
    pub qr: Option<String>,
}

impl LinkLine {
    pub fn window(link: String, expires_at: u64, qr: Option<String>) -> Self {
        Self {
            step: "window",
            link: Some(link),
            expires_at: Some(expires_at),
            account_name: None,
            approved_on: None,
            qr,
        }
    }

    pub fn offered(account_name: String, approved_on: String) -> Self {
        Self {
            step: "offered",
            link: None,
            expires_at: None,
            account_name: Some(account_name),
            approved_on: Some(approved_on),
            qr: None,
        }
    }

    pub(super) fn plain(&self) -> String {
        let link = self.link.as_deref().unwrap_or_default();
        match (self.step, &self.qr, &self.approved_on) {
            ("window", Some(qr), _) => format!(
                "On a device already signed in, open Devices and scan this, or paste the link:\n\n{qr}\n{link}"
            ),
            ("window", None, _) => link.to_owned(),
            (_, _, Some(on)) => format!(
                "{} approved this link on {on}.",
                self.account_name.as_deref().unwrap_or("(no name)")
            ),
            (step, _, None) => step.to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::out::Out;

    fn json(line: LinkLine) -> String {
        serde_json::to_string(&Out::Linking(Box::new(line))).unwrap_or_default()
    }

    #[test]
    fn link_window_json_has_no_qr() {
        let line = LinkLine::window(
            "https://flareaf.com/l#abc".into(),
            1_800_000_000,
            Some("██".into()),
        );
        assert_eq!(
            json(line),
            r#"{"event":"linking","step":"window","link":"https://flareaf.com/l#abc","expires_at":1800000000}"#
        );
    }

    #[test]
    fn link_offered_json_carries_no_comparison() {
        let line = LinkLine::offered("Ada".into(), "Ada's phone".into());
        assert_eq!(
            json(line),
            r#"{"event":"linking","step":"offered","account_name":"Ada","approved_on":"Ada's phone"}"#
        );
    }
}
