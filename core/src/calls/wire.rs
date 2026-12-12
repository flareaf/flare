//! Authenticated call content (envelopes.md E1, E4; app.md F2–F4).

use serde::Deserialize;

use crate::codec::unb64url;
use crate::content::CallStep;
use crate::outcome::{EndReason, SignalView};

pub(super) const FRESH_MS: u64 = 60_000;
const MAX_SDP: usize = 32 * 1024;
const MAX_CANDIDATE_JSON: usize = 4096;
const MAX_CANDIDATE_LINE: usize = 2048;

pub(super) type Subject = [u8; 32];

#[derive(PartialEq, Eq)]
pub(super) struct Wire {
    pub id: String,
    pub round: String,
    pub target: Option<Subject>,
    pub step: CallStep,
    pub payload: Option<String>,
}

impl Wire {
    pub fn valid(&self) -> bool {
        valid_id(&self.id)
            && valid_id(&self.round)
            && match self.step {
                CallStep::Offer => {
                    (self.round == self.id) == self.target.is_none()
                        && valid_payload(self.step, self.payload.as_deref())
                }
                CallStep::Answer => {
                    self.target.is_some() && valid_payload(self.step, self.payload.as_deref())
                }
                CallStep::Candidate if self.selection() => true,
                _ => valid_payload(self.step, self.payload.as_deref()),
            }
    }

    pub fn selection(&self) -> bool {
        self.step == CallStep::Candidate
            && self.round == self.id
            && self.target.is_some()
            && self.payload.is_none()
    }

    pub fn view(self) -> SignalView {
        SignalView {
            step: self.step,
            payload: self.payload,
        }
    }
}

pub(super) fn fresh(now: u64, at: u64) -> bool {
    now.abs_diff(at) <= FRESH_MS
}

fn valid_id(text: &str) -> bool {
    text.len() == 22 && unb64url(text).is_some_and(|bytes| bytes.len() == 16)
}

pub(super) fn target(text: Option<&str>) -> Option<Option<Subject>> {
    match text {
        None => Some(None),
        Some(raw) if raw.len() == 43 => Some(Some(unb64url(raw)?.try_into().ok()?)),
        Some(_) => None,
    }
}

pub(super) fn valid_payload(step: CallStep, payload: Option<&str>) -> bool {
    match step {
        CallStep::Offer | CallStep::Answer => payload.is_some_and(fingerprint_ok),
        CallStep::Candidate => payload.and_then(candidate).is_some(),
        CallStep::Hangup => wire_reason(payload).is_some(),
    }
}

pub(super) fn wire_reason(reason: Option<&str>) -> Option<EndReason> {
    match reason {
        None | Some("ended") => Some(EndReason::HungUp),
        Some("declined") => Some(EndReason::Declined),
        Some("missed") => Some(EndReason::Missed),
        Some("busy") => Some(EndReason::Busy),
        Some("failed") => Some(EndReason::Failed),
        Some(other)
            if !other.is_empty()
                && other.len() <= 32
                && other.bytes().all(|byte| byte.is_ascii_graphic()) =>
        {
            Some(EndReason::HungUp)
        }
        _ => None,
    }
}

pub(super) fn reason_frame(reason: EndReason) -> &'static str {
    match reason {
        EndReason::Declined => "declined",
        EndReason::Busy => "busy",
        EndReason::Missed => "missed",
        EndReason::Failed | EndReason::Unreachable => "failed",
        _ => "ended",
    }
}

pub(super) fn offer_video(sdp: &str) -> bool {
    sdp.lines().any(|line| {
        line.strip_prefix("m=video ")
            .and_then(|parts| parts.split_ascii_whitespace().next())
            .is_some_and(|port| port != "0")
    })
}

/// Only a root disposition from the exact caller or an admitted sibling can
/// close an offer that has not been accepted on this install.
pub(super) fn pending_end(
    wire: &Wire,
    caller: Subject,
    own: Subject,
    subject: Subject,
    sibling: bool,
) -> Option<EndReason> {
    if wire.round != wire.id || subject == own {
        return None;
    }
    if sibling {
        if wire.target != Some(caller) {
            return None;
        }
        return match wire.step {
            CallStep::Answer => Some(EndReason::AnsweredElsewhere),
            CallStep::Hangup
                if wire_reason(wire.payload.as_deref()) == Some(EndReason::Declined) =>
            {
                Some(EndReason::Declined)
            }
            _ => None,
        };
    }
    if subject != caller {
        return None;
    }
    if wire.selection() && wire.target != Some(own) {
        return Some(EndReason::AnsweredElsewhere);
    }
    (wire.step == CallStep::Hangup && wire.target.is_none_or(|target| target == own))
        .then(|| wire_reason(wire.payload.as_deref()))
        .flatten()
}

/// Check *every* fingerprint attribute. Repeated BUNDLE fingerprints are
/// normal, but weaker algorithms or differing certs are not this protocol.
fn fingerprint_ok(sdp: &str) -> bool {
    if sdp.len() > MAX_SDP {
        return false;
    }
    let mut fingerprint: Option<&str> = None;
    for line in sdp.split_terminator('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
            return false;
        }
        let line = line.trim_ascii();
        let Some((attribute, value)) = line.split_once(':') else {
            if line.eq_ignore_ascii_case("a=fingerprint") {
                return false;
            }
            continue;
        };
        if !attribute
            .trim_ascii_end()
            .eq_ignore_ascii_case("a=fingerprint")
        {
            continue;
        }
        let mut fields = value.split_ascii_whitespace();
        let (Some("sha-256"), Some(hash), None) = (fields.next(), fields.next(), fields.next())
        else {
            return false;
        };
        if hash.len() != 95
            || !hash.bytes().enumerate().all(|(i, b)| {
                if i % 3 == 2 {
                    b == b':'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
            || fingerprint.is_some_and(|old| !old.eq_ignore_ascii_case(hash))
        {
            return false;
        }
        fingerprint = Some(hash);
    }
    fingerprint.is_some()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Candidate<'a> {
    candidate: &'a str,
    sdp_mid: Option<&'a str>,
    sdp_m_line_index: Option<u16>,
    username_fragment: Option<&'a str>,
}

fn ice_token(text: &str, max: usize) -> bool {
    !text.is_empty() && text.len() <= max && text.bytes().all(|b| b.is_ascii_graphic())
}

fn candidate(text: &str) -> Option<Candidate<'_>> {
    if text.len() > MAX_CANDIDATE_JSON {
        return None;
    }
    let value: Candidate<'_> = serde_json::from_str(text).ok()?;
    if value.sdp_mid.is_some_and(|mid| !ice_token(mid, 64))
        || value.sdp_m_line_index.is_some_and(|line| line >= 128)
        || value
            .username_fragment
            .is_some_and(|frag| !ice_token(frag, 256))
        || !value.candidate.is_empty()
            && (!value.candidate.starts_with("candidate:")
                || value.candidate.len() > MAX_CANDIDATE_LINE
                || !value
                    .candidate
                    .bytes()
                    .all(|b| b == b' ' || b.is_ascii_graphic())
                || value.sdp_mid.is_none() && value.sdp_m_line_index.is_none())
    {
        return None;
    }
    // Keep the browser's candidate grammar, but reject truncated frames.
    if !value.candidate.is_empty() {
        let mut fields = value.candidate.split_ascii_whitespace();
        let (foundation, component, transport, priority, address, port, label, kind) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        );
        if !foundation
            .and_then(|value| value.strip_prefix("candidate:"))
            .is_some_and(|value| ice_token(value, 32))
            || !component
                .and_then(|value| value.parse::<u16>().ok())
                .is_some_and(|value| (1..=256).contains(&value))
            || transport.is_none()
            || priority
                .and_then(|value| value.parse::<u32>().ok())
                .is_none()
            || address.is_none()
            || port.and_then(|value| value.parse::<u16>().ok()).is_none()
            || label != Some("typ")
            || !matches!(kind, Some("host" | "srflx" | "prflx" | "relay"))
        {
            return None;
        }
    }
    Some(value)
}

/// Remember only ICE generation names, not a second copy of SDP in memory.
#[derive(Default)]
pub(super) struct IceFragments(Vec<String>);

impl IceFragments {
    pub fn read(sdp: &str) -> Self {
        Self(
            sdp.lines()
                .filter_map(|line| line.strip_prefix("a=ice-ufrag:"))
                .map(str::trim_ascii)
                .filter(|frag| ice_token(frag, 256))
                .map(str::to_owned)
                .collect(),
        )
    }

    pub fn matches(&self, payload: Option<&str>) -> bool {
        payload.and_then(candidate).is_some_and(|value| {
            let mut fields = value.candidate.split_ascii_whitespace().skip(8);
            let extension = std::iter::from_fn(|| Some((fields.next()?, fields.next()?)))
                .find_map(|(key, value)| (key == "ufrag").then_some(value));
            value
                .username_fragment
                .is_none_or(|frag| self.0.iter().any(|known| known == frag))
                && extension.is_none_or(|frag| self.0.iter().any(|known| known == frag))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_complete_sha256_fingerprint_is_accepted() {
        let hash = std::iter::repeat_n("AF", 32).collect::<Vec<_>>().join(":");
        let sdp = format!("v=0\r\na=fingerprint:sha-256 {hash}\r\n");
        assert!(fingerprint_ok(&sdp));
        assert!(fingerprint_ok(&format!(
            "{sdp}a=fingerprint:sha-256 {}\n",
            hash.to_lowercase()
        )));
        assert!(!fingerprint_ok("v=0\n"));
        assert!(!fingerprint_ok("a=fingerprint:sha-256 AA:BB\n"));
        assert!(!fingerprint_ok(&format!(
            "{sdp}a=fingerprint:sha-1 {hash}\n"
        )));
        assert!(!fingerprint_ok(&format!(
            "{sdp}a=fingerprint:sha-256 {}\n",
            hash.replace("AF", "FA")
        )));
        assert!(!fingerprint_ok(&format!("{sdp}{}", "x".repeat(MAX_SDP))));
    }

    #[test]
    fn candidate_frame_agrees_with_current_ice_generation() {
        let ice = IceFragments::read("a=ice-ufrag:match\r\n");
        let candidate = |frag| {
            format!(
                r#"{{"candidate":"candidate:1 1 udp 1 host.local 9 typ host","sdpMid":"0","usernameFragment":"{frag}"}}"#
            )
        };
        assert!(ice.matches(Some(&candidate("match"))));
        assert!(ice.matches(Some(
            r#"{"candidate":"candidate:1 1 udp 1 host.local 9 typ host","sdpMid":"0"}"#
        )));
        assert!(!ice.matches(Some(&candidate("old"))));
        assert!(!valid_payload(
            CallStep::Candidate,
            Some(r#"{"candidate":"candidate:1","sdpMid":"0"}"#)
        ));
        assert!(ice.matches(Some(r#"{"candidate":""}"#)));
        assert!(!valid_payload(
            CallStep::Candidate,
            Some(&candidate(&"x".repeat(4096)))
        ));
    }

    #[test]
    fn stale_or_future_dials_do_not_ring() {
        assert!(fresh(61_000, 1_000));
        assert!(!fresh(61_001, 1_000));
        assert!(!fresh(1_000, 61_001));
    }
}
