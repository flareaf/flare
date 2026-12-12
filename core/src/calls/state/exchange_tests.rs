//! Winning ICE candidates, sibling races and renewal glare are observable
//! only after exact epoch-authorized inputs (envelopes.md E1/E4; app.md F5).

use std::sync::Arc;

use ed25519_dalek::SigningKey;

use super::*;
use crate::net::{CellAddr, NetError};
use crate::session::Net;

const ME: Subject = [1; 32];
const WINNER: Subject = [2; 32];
const SIBLING: Subject = [3; 32];
const ROOT: &str = "root";

fn net() -> Result<Arc<Net>, NetError> {
    Ok(Arc::new(Net::new(
        CellAddr::https("cell.test"),
        SigningKey::from_bytes(&[7; 32]),
        Some("fixture".into()),
    )?))
}

fn frame(step: CallStep, round: &str, to: Option<Subject>, payload: Option<String>) -> Wire {
    Wire {
        id: ROOT.into(),
        round: round.into(),
        target: to,
        step,
        payload,
    }
}

fn description(step: CallStep, round: &str, to: Option<Subject>, fragment: &str) -> Wire {
    frame(step, round, to, Some(sdp(fragment)))
}

fn sdp(fragment: &str) -> String {
    let hash = std::iter::repeat_n("AB", 32).collect::<Vec<_>>().join(":");
    format!("v=0\r\na=fingerprint:sha-256 {hash}\r\na=ice-ufrag:{fragment}\r\n")
}

fn candidate(round: &str, sender: &str, n: usize, fragment: &str) -> Wire {
    frame(
        CallStep::Candidate,
        round,
        Some(ME),
        Some(format!(
            r#"{{"candidate":"candidate:{sender}{n} 1 udp 1 host.test 9 typ host","sdpMid":"0","usernameFragment":"{fragment}"}}"#,
        )),
    )
}

#[test]
fn first_answer_unlocks_only_exact_subject_and_ice_generation() -> Result<(), NetError> {
    let net = net()?;
    let mut call = Call::outgoing("chat".into(), &net, false);
    call.sent(&description(CallStep::Offer, ROOT, None, "local"));
    call.remote(false, ME, SIBLING, candidate(ROOT, "loser", 1, "shared"));
    call.remote(
        false,
        ME,
        WINNER,
        candidate("stale-round", "stale", 1, "shared"),
    );
    call.remote(false, ME, WINNER, candidate(ROOT, "oldice", 1, "other"));
    let first = candidate(ROOT, "winning", 1, "shared");
    let second = candidate(ROOT, "winning", 2, "shared");
    let wanted = [first.payload.clone(), second.payload.clone()];
    assert!(!call.remote(false, ME, WINNER, first));
    assert!(!call.remote(false, ME, WINNER, second));
    assert!(call.remote(
        false,
        ME,
        WINNER,
        description(CallStep::Answer, ROOT, Some(ME), "shared")
    ));
    assert!(!call.remote(
        false,
        ME,
        SIBLING,
        description(CallStep::Answer, ROOT, Some(ME), "shared")
    ));
    assert!(!call.remote(
        false,
        ME,
        SIBLING,
        frame(CallStep::Hangup, ROOT, Some(ME), None)
    ));
    let (view, routed) = call.view(ROOT);
    assert_eq!(view.state, State::Connecting);
    assert_eq!(
        routed.first().map(|signal| signal.step),
        Some(CallStep::Answer)
    );
    assert_eq!(
        routed
            .into_iter()
            .skip(1)
            .map(|signal| signal.payload)
            .collect::<Vec<_>>(),
        wanted
    );
    for n in 0..(MAX_CANDIDATES + 4) {
        let accepted = call.remote(false, ME, WINNER, candidate(ROOT, "bounded", n, "shared"));
        assert_eq!(accepted, n < MAX_CANDIDATES);
    }
    let (_, routed) = call.view(ROOT);
    assert_eq!(
        routed.len(),
        MAX_CANDIDATES,
        "oversupplied candidates never evict earlier ones"
    );
    Ok(())
}

#[test]
fn ringing_call_only_accepts_a_hangup_for_its_offer() -> Result<(), NetError> {
    let net = net()?;
    let mut call = Call::incoming(
        "chat".into(),
        &net,
        WINNER,
        ROOT.into(),
        sdp("caller"),
        false,
    );
    assert!(!call.remote(
        false,
        ME,
        WINNER,
        frame(CallStep::Hangup, "other-round", Some(ME), None)
    ));
    assert!(call.remote(
        false,
        ME,
        WINNER,
        frame(CallStep::Hangup, ROOT, Some(ME), None)
    ));
    assert_eq!(call.view(ROOT).0.reason, Some(EndReason::HungUp));
    Ok(())
}

#[test]
fn simultaneous_answers_settle_only_when_the_caller_selects() -> Result<(), NetError> {
    let net = net()?;
    let inbound = || Call::incoming("chat".into(), &net, ME, ROOT.into(), sdp("first"), false);
    let mut won = inbound();
    let mut lost = inbound();
    let answer = || description(CallStep::Answer, ROOT, Some(ME), "local");
    won.sent(&answer());
    lost.sent(&answer());
    assert!(!won.remote(true, WINNER, SIBLING, answer()));
    assert!(!lost.remote(true, SIBLING, WINNER, answer()));
    let selection = || frame(CallStep::Candidate, ROOT, Some(WINNER), None);
    assert!(
        !lost.remote(false, SIBLING, WINNER, selection()),
        "a different signing subject cannot choose the winner"
    );
    assert!(!won.remote(false, WINNER, ME, selection()));
    assert!(lost.remote(false, SIBLING, ME, selection()));
    assert!(won.live());
    assert_eq!(lost.view(ROOT).0.reason, Some(EndReason::AnsweredElsewhere));
    Ok(())
}

#[test]
fn glare_preserves_the_original_callers_offer_and_pins_renegotiation() -> Result<(), NetError> {
    let net = net()?;
    let mut caller = Call::outgoing("chat".into(), &net, false);
    let mut callee = Call::incoming("chat".into(), &net, ME, ROOT.into(), sdp("caller"), false);
    caller.sent(&description(CallStep::Offer, ROOT, None, "caller"));
    let first_answer = || description(CallStep::Answer, ROOT, Some(ME), "callee");
    callee.sent(&first_answer());
    assert!(caller.remote(false, ME, WINNER, first_answer()));
    let _ = caller.view(ROOT);
    let caller_reoffer = || description(CallStep::Offer, "caller-round", Some(WINNER), "caller2");
    let callee_reoffer = || description(CallStep::Offer, "callee-round", Some(ME), "callee2");
    caller.sent(&caller_reoffer());
    callee.sent(&callee_reoffer());
    assert!(!caller.remote(false, ME, WINNER, callee_reoffer()));
    assert!(!callee.remote(false, WINNER, SIBLING, caller_reoffer()));
    assert!(callee.remote(false, WINNER, ME, caller_reoffer()));
    let answer = || description(CallStep::Answer, "caller-round", Some(ME), "callee3");
    callee.sent(&answer());
    assert!(caller.remote(false, ME, WINNER, answer()));
    assert!(!caller.remote(false, ME, WINNER, first_answer()));
    assert_eq!(
        caller
            .view(ROOT)
            .1
            .into_iter()
            .map(|signal| signal.step)
            .collect::<Vec<_>>(),
        [CallStep::Answer]
    );
    Ok(())
}
