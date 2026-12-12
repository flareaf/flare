//! Exact 45/50/30-second call state transitions (app.md F5; wireframe 2.6).

use super::*;

#[tokio::test]
async fn unanswered_call_is_missed_on_both_sides() {
    let chat = Chat::new(Some(TestClock::new())).await;
    let previews = Arc::new(Mutex::new(Vec::new()));
    let received = Arc::clone(&previews);
    chat.b.core.set_notifier(Box::new(move |notice| {
        received.lock().unwrap().push(notice)
    }));
    let (id, _) = chat.dial().await;
    state(&chat.b.core, &id, CallStateView::RingingIn).await;
    eventually("the initial ring has reached the native drawer", || async {
        (call_notices(&previews.lock().unwrap()).len() == 1).then_some(())
    })
    .await;
    chat.advance(45);
    for core in [&chat.a.core, &chat.b.core] {
        assert_eq!(
            state(core, &id, CallStateView::Ended).await.reason,
            Some(EndReason::Missed)
        );
    }
    chat.advance(5);
    assert!(matches!(
        lines(&chat.a.core, &chat.a_id).await.as_slice(),
        [(_, SystemLine::CallNoAnswer { video: false })]
    ));
    assert!(matches!(
        lines(&chat.b.core, &chat.b_id).await.as_slice(),
        [(_, SystemLine::CallMissed { video: false })]
    ));
    eventually(
        "only the ring and its same-id missed replacement were notified",
        || async {
            let kept = previews.lock().unwrap();
            let native = flare_core::notify::native_id(&id);
            (call_notices(&kept)
                == [
                    (id.as_str(), native, "Incoming call"),
                    (id.as_str(), native, "Missed call"),
                ])
            .then_some(())
        },
    )
    .await;
}

#[tokio::test]
async fn connecting_times_out_but_a_late_ring_timer_cannot_end_an_answered_call() {
    let chat = Chat::new(Some(TestClock::new())).await;
    let (id, offer) = chat.dial().await;
    state(&chat.b.core, &id, CallStateView::RingingIn).await;
    chat.advance(44);
    answer(&chat.b.core, &id, &offer).await;
    state(&chat.a.core, &id, CallStateView::Connecting).await;
    chat.advance(6);
    let CallStateResult::Ok { call, .. } = chat.a.core.call_state(&id).await else {
        panic!("call retained");
    };
    assert_eq!(call.state, CallStateView::Connecting);
    chat.advance(24);
    for (core, chat_id) in [(&chat.a.core, &chat.a_id), (&chat.b.core, &chat.b_id)] {
        assert_eq!(
            state(core, &id, CallStateView::Ended).await.reason,
            Some(EndReason::Failed)
        );
        assert!(matches!(
            lines(core, chat_id).await.as_slice(),
            [(_, SystemLine::CallFailed)]
        ));
    }
}

#[tokio::test]
async fn declined_call_lines_identify_the_actor() {
    let chat = Chat::new(Some(TestClock::new())).await;
    let (id, _) = chat.dial().await;
    state(&chat.b.core, &id, CallStateView::RingingIn).await;
    assert_eq!(
        chat.b.core.end_call(&id, EndReason::Declined).await,
        EndCall::Ended
    );
    assert_eq!(
        state(&chat.a.core, &id, CallStateView::Ended).await.reason,
        Some(EndReason::Declined)
    );
    for (core, chat_id, local) in [
        (&chat.a.core, &chat.a_id, false),
        (&chat.b.core, &chat.b_id, true),
    ] {
        assert!(
            matches!(lines(core, chat_id).await.as_slice(), [(_, SystemLine::CallDeclined { by_me })] if *by_me == local)
        );
    }
}

#[tokio::test]
async fn ended_call_has_connected_duration() {
    let chat = Chat::new(Some(TestClock::new())).await;
    let (id, offer) = chat.dial().await;
    state(&chat.b.core, &id, CallStateView::RingingIn).await;
    answer(&chat.b.core, &id, &offer).await;
    state(&chat.a.core, &id, CallStateView::Connecting).await;
    for core in [&chat.a.core, &chat.b.core] {
        assert_eq!(core.mark_call(&id, true).await, MarkCall::Ok);
    }
    chat.advance(2);
    assert_eq!(
        chat.a.core.end_call(&id, EndReason::HungUp).await,
        EndCall::Ended
    );
    state(&chat.b.core, &id, CallStateView::Ended).await;
    for (core, chat_id) in [(&chat.a.core, &chat.a_id), (&chat.b.core, &chat.b_id)] {
        assert!(matches!(
            lines(core, chat_id).await.as_slice(),
            [(
                _,
                SystemLine::CallEnded {
                    video: false,
                    seconds: 2
                }
            )]
        ));
    }
}

#[tokio::test]
async fn expired_headless_offer_counts_as_missed_at_its_envelope_time() {
    let chat = Chat::new(Some(TestClock::new())).await;
    let Chat {
        a,
        a_id,
        b,
        b_id,
        phone,
        clock,
        ..
    } = chat;
    b.stop().await;
    let (id, _) = dial_as(&a.core, &a_id, true).await;
    a.stop().await; // No remote hangup: the pending deadline decides.
    clock.unwrap().advance(Duration::from_secs(61));
    let reopened = phone.open().0;
    let (_, notices) = complete(reopened.drain_once(DRAIN).await);
    assert_eq!(
        call_notices(&notices),
        [(
            id.as_str(),
            flare_core::notify::native_id(&id),
            "Missed video call"
        )]
    );
    assert!(reopened.active_call().await.is_none());
    assert!(matches!(
        lines(&reopened, &b_id).await.as_slice(),
        [(1_800_000_000_000, SystemLine::CallMissed { video: true })]
    ));
}
