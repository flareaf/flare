//! A real local cell relays MLS signalling and signed TURN mint requests
//! (envelopes.md E1/E4, delivery.md D14, app.md F3/F5).

#![allow(clippy::unwrap_used, clippy::panic)]

#[path = "calls/authority.rs"]
mod authority;
mod support;

use flare_core::outcome::{
    AnswerCall, CallSignalSent, CallStateResult, CallStateView, CallView, EndCall, Event, MarkCall,
    Messages, SignalView, StartCall, SystemLine, TurnOutcome,
};
use flare_core::{CallStep, Core, EndReason};

use support::people::{connect, make_account};
use support::{Cell, eventually, turn::Stub};

fn sdp(ufrag: &str) -> String {
    let fingerprint = std::iter::repeat_n("AF", 32).collect::<Vec<_>>().join(":");
    format!("v=0\r\na=fingerprint:sha-256 {fingerprint}\r\na=ice-ufrag:{ufrag}\r\n")
}

async fn dial(core: &Core, chat: &str) -> String {
    match core.start_call(chat, false).await {
        StartCall::Ok {
            call_id,
            ice_servers,
        } => {
            assert!(
                ice_servers
                    .iter()
                    .any(|server| server.urls.iter().any(|url| url.starts_with("turn:")))
            );
            call_id
        }
        _ => panic!("a direct call starts"),
    }
}

async fn send(core: &Core, id: &str, step: CallStep, payload: String) {
    assert_eq!(
        core.send_call_signal(id, step, Some(payload)).await,
        CallSignalSent::Queued
    );
}

async fn state(core: &Core, id: &str, expected: CallStateView) -> (CallView, Vec<SignalView>) {
    eventually("call reaches expected state", || async {
        match core.call_state(id).await {
            CallStateResult::Ok { call, signals } if call.state == expected => {
                Some((call, signals))
            }
            _ => None,
        }
    })
    .await
}

async fn ended_lines(core: &Core, chat: &str) -> usize {
    match core.messages(chat, None, None).await {
        Messages::Ok { messages, .. } => messages
            .iter()
            .filter(|message| {
                matches!(
                    message.system.as_deref(),
                    Some(SystemLine::CallEnded { video: false, .. })
                )
            })
            .count(),
        _ => panic!("chat history loads"),
    }
}

#[tokio::test]
async fn takes_fresh_credentials_for_every_mint_and_refuses_unavailable_relay() {
    let provider = Stub::start().await;
    let cell = provider.cell().await;
    let person = make_account(&cell, "Alice").await;
    let core = &person.core;
    assert!(core.server_info().await.calls());
    let mints = async {
        match core.turn_credentials().await {
            TurnOutcome::Ok {
                ice_servers,
                ttl: 3600,
            } => ice_servers,
            _ => panic!("fresh signed mint"),
        }
    };
    let first = mints.await;
    let TurnOutcome::Ok {
        ice_servers: second,
        ttl: 3600,
    } = core.turn_credentials().await
    else {
        panic!("second signed mint");
    };
    assert!(first[0].username != second[0].username && first[0].credential != second[0].credential);
    assert_eq!(provider.hits(), 2);
    provider.set_unavailable(true);
    for _ in 0..2 {
        assert!(matches!(
            core.turn_credentials().await,
            TurnOutcome::Unreachable
        ));
    }
    assert_eq!(provider.hits(), 4);
    assert!(
        core.calls_known(),
        "a transient provider failure must not suppress calls"
    );
}

#[tokio::test]
async fn plain_cell_never_offers_calls() {
    let cell = Cell::start().await;
    let a = make_account(&cell, "Alice").await;
    let b = make_account(&cell, "Bob").await;
    let (chat, _) = connect(&a, &b).await;
    assert!(!a.core.server_info().await.calls());
    assert!(matches!(
        a.core.start_call(&chat, false).await,
        StartCall::CallsOff
    ));
    assert!(matches!(
        a.core.turn_credentials().await,
        TurnOutcome::NotSetUp
    ));
    assert!(!a.core.cached_server_info().calls());
}

#[tokio::test]
async fn call_renegotiates_and_hangs_up_with_one_timeline_line_per_device() {
    let provider = Stub::start().await;
    let cell = provider.cell().await;
    let a = make_account(&cell, "Alice").await;
    let b = make_account(&cell, "Bob").await;
    let (a_chat, b_chat) = connect(&a, &b).await;
    assert!(a.core.server_info().await.calls() && b.core.server_info().await.calls());
    let call = dial(&a.core, &a_chat).await;
    assert_eq!(
        a.core
            .send_call_signal(&call, CallStep::Offer, Some("v=0\r\n".into()))
            .await,
        CallSignalSent::Invalid
    );
    let initial = sdp("alice-initial");
    send(&a.core, &call, CallStep::Offer, initial.clone()).await;
    let (view, signals) = state(&b.core, &call, CallStateView::RingingIn).await;
    assert!(
        view.ice_servers.is_empty() && signals.is_empty(),
        "no ICE or SDP before accepting"
    );
    assert!(b.events.lock().unwrap().contains(&Event::CallChanged {
        call_id: call.clone()
    }));
    let AnswerCall::Ok { offer, .. } = b.core.answer_call(&call).await else {
        panic!("accepted call");
    };
    assert!(
        offer == initial,
        "the accepted offer must be the authenticated SDP"
    );
    let answer = sdp("bob-initial");
    send(&b.core, &call, CallStep::Answer, answer.clone()).await;
    let (_, signals) = state(&a.core, &call, CallStateView::Connecting).await;
    assert!(
        signals
            .iter()
            .any(|frame| frame.step == CallStep::Answer && frame.payload.as_ref() == Some(&answer))
    );
    assert_eq!(a.core.mark_call(&call, true).await, MarkCall::Ok);
    assert_eq!(b.core.mark_call(&call, true).await, MarkCall::Ok);
    assert_eq!(provider.hits(), 2);

    let update = sdp("bob-update");
    send(&b.core, &call, CallStep::Offer, update.clone()).await;
    eventually("live offer is applied on the same call", || async {
        let CallStateResult::Ok {
            call: view,
            signals,
        } = a.core.call_state(&call).await
        else {
            return None;
        };
        (view.state == CallStateView::Active
            && signals.iter().any(|frame| {
                frame.step == CallStep::Offer && frame.payload.as_ref() == Some(&update)
            }))
        .then_some(())
    })
    .await;
    send(&a.core, &call, CallStep::Answer, sdp("alice-update")).await;
    eventually("renegotiation answer reaches the exact peer", || async {
        let CallStateResult::Ok { signals, .. } = b.core.call_state(&call).await else {
            return None;
        };
        signals
            .iter()
            .any(|frame| frame.step == CallStep::Answer)
            .then_some(())
    })
    .await;
    assert_eq!(
        b.core.end_call(&call, EndReason::HungUp).await,
        EndCall::Ended
    );
    let (view, _) = state(&a.core, &call, CallStateView::Ended).await;
    assert_eq!(view.reason, Some(EndReason::HungUp));
    assert!(view.ice_servers.is_empty());
    assert_eq!(ended_lines(&a.core, &a_chat).await, 1);
    assert_eq!(ended_lines(&b.core, &b_chat).await, 1);
}

#[tokio::test]
async fn crossed_dials_converge_and_busy_does_not_end_the_winner() {
    let provider = Stub::start().await;
    let cell = provider.cell().await;
    let a = make_account(&cell, "Alice").await;
    let b = make_account(&cell, "Bob").await;
    let c = make_account(&cell, "Carol").await;
    let (a_chat, b_chat) = connect(&a, &b).await;
    let (c_chat, _) = connect(&c, &b).await;
    assert!(
        a.core.server_info().await.calls()
            && b.core.server_info().await.calls()
            && c.core.server_info().await.calls()
    );
    let (left, right) = tokio::join!(dial(&a.core, &a_chat), dial(&b.core, &b_chat));
    // Either inbound offer may beat the opposite local SDP to the queue.
    let (l, r) = tokio::join!(
        a.core
            .send_call_signal(&left, CallStep::Offer, Some(sdp("left"))),
        b.core
            .send_call_signal(&right, CallStep::Offer, Some(sdp("right"))),
    );
    assert!(matches!(l, CallSignalSent::Queued | CallSignalSent::Gone));
    assert!(matches!(r, CallSignalSent::Queued | CallSignalSent::Gone));
    assert!(l == CallSignalSent::Queued || r == CallSignalSent::Queued);
    let winner = eventually("both devices agree on one initial dial", || async {
        let left = a.core.active_call().await?;
        (b.core.active_call().await.as_deref() == Some(&left)).then_some(left)
    })
    .await;
    assert!(winner == left || winner == right);
    let other = dial(&c.core, &c_chat).await;
    send(&c.core, &other, CallStep::Offer, sdp("other")).await;
    let (view, _) = state(&c.core, &other, CallStateView::Ended).await;
    assert_eq!(view.reason, Some(EndReason::Busy));
    assert!(b.core.active_call().await.as_ref() == Some(&winner));
}

#[cfg(feature = "test-clock")]
#[tokio::test]
async fn renewal_is_fresh_and_pause_cancels_retry() {
    use std::time::Duration;
    use support::{Device, people::create_account};
    let provider = Stub::start().await;
    let cell = provider.cell().await;
    let clock = flare_core::TestClock::new();
    let install = Device::new(&cell.addr).with_turn_clock(clock.clone());
    let a = install.start();
    create_account(&a.core, "Alice").await;
    let b = make_account(&cell, "Bob").await;
    let (a_chat, _) = connect(&a, &b).await;
    assert!(a.core.server_info().await.calls() && b.core.server_info().await.calls());
    let call = dial(&a.core, &a_chat).await;
    send(&a.core, &call, CallStep::Offer, sdp("caller")).await;
    let _ = state(&b.core, &call, CallStateView::RingingIn).await;
    assert!(matches!(
        b.core.answer_call(&call).await,
        AnswerCall::Ok { .. }
    ));
    send(&b.core, &call, CallStep::Answer, sdp("callee")).await;
    let _ = state(&a.core, &call, CallStateView::Connecting).await;
    assert_eq!(a.core.mark_call(&call, true).await, MarkCall::Ok);
    clock.advance(Duration::from_secs(3480));
    eventually("renewal exposes only new per-call credentials", || async {
        let CallStateResult::Ok { call, .. } = a.core.call_state(&call).await else {
            return None;
        };
        (call.ice_rev == 1 && call.ice_servers[0].username == "fixture-user-3").then_some(())
    })
    .await;
    provider.set_unavailable(true);
    clock.advance(Duration::from_secs(3480));
    eventually("one provider refusal in the next window", || async {
        (provider.hits() == 4).then_some(())
    })
    .await;
    a.core.pause().await;
    clock.advance(Duration::from_secs(60));
    a.core.resume();
    assert!(a.core.active_call().await.is_none());
    assert_eq!(provider.hits(), 4);
}
