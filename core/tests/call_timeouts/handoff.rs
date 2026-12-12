//! Durable dispositions across process and MLS epoch handoff (E2/E4, D2).

use super::*;

#[tokio::test]
async fn authenticated_sibling_win_retracts_collected_ring_without_a_missed_line() {
    let chat = Chat::new(None).await;
    let sibling = link_device(&chat.cell, &chat.b, "Tablet").await;
    assert!(sibling.core.server_info().await.calls());
    let sibling_id = only_chat(&sibling.core).await.unwrap().id;
    let Chat {
        a,
        a_id,
        b,
        b_id,
        phone,
        ..
    } = chat;
    b.stop().await;
    let (id, offer) = dial(&a.core, &a_id).await;
    state(&sibling.core, &id, CallStateView::RingingIn).await;
    answer(&sibling.core, &id, &offer).await;
    sent(&sibling.core, &sibling_id).await;
    state(&a.core, &id, CallStateView::Connecting).await;
    let reopened = phone.open().0;
    let (_, notices) = complete(reopened.drain_once(DRAIN).await);
    assert!(call_notices(&notices).is_empty());
    assert!(reopened.active_call().await.is_none());
    assert!(lines(&reopened, &b_id).await.is_empty());
}

#[tokio::test]
async fn a_pending_offer_accepts_its_exact_peer_hangup_across_a_new_epoch() {
    let chat = Chat::new(None).await;
    let Chat {
        a,
        a_id,
        b,
        b_id,
        phone,
        ref cell,
        ..
    } = chat;
    b.stop().await;
    let (id, _) = dial(&a.core, &a_id).await;
    let reopened = phone.open().0;
    let (_, notices) = complete(reopened.drain_once(DRAIN).await);
    assert_eq!(call_notices(&notices).len(), 1);

    // The old caller's account adds a leaf. Its prior exact signer remains
    // authorized; no saved leaf-index or key-package reference is consulted.
    let _new_sibling = link_device(cell, &a, "Laptop").await;
    assert_eq!(
        a.core.end_call(&id, EndReason::HungUp).await,
        EndCall::Ended
    );
    sent(&a.core, &a_id).await;
    let (_, notices) = complete(reopened.drain_once(DRAIN).await);
    assert_eq!(
        call_notices(&notices),
        [(
            id.as_str(),
            flare_core::notify::native_id(&id),
            "Missed call"
        )]
    );
    assert!(reopened.active_call().await.is_none());
    assert!(matches!(
        lines(&reopened, &b_id).await.as_slice(),
        [(_, SystemLine::CallMissed { .. })]
    ));
}

#[tokio::test]
async fn authenticated_sibling_decline_consumes_a_row_from_a_previous_drain() {
    let chat = Chat::new(None).await;
    let sibling = link_device(&chat.cell, &chat.b, "Tablet").await;
    assert!(sibling.core.server_info().await.calls());
    let sibling_id = only_chat(&sibling.core).await.unwrap().id;
    let Chat {
        a,
        a_id,
        b,
        b_id,
        phone,
        ..
    } = chat;
    b.stop().await;
    let (id, _) = dial(&a.core, &a_id).await;
    let reopened = phone.open().0;
    assert_eq!(
        call_notices(&complete(reopened.drain_once(DRAIN).await).1).len(),
        1
    );
    state(&sibling.core, &id, CallStateView::RingingIn).await;
    assert_eq!(
        sibling.core.end_call(&id, EndReason::Declined).await,
        EndCall::Ended
    );
    sent(&sibling.core, &sibling_id).await;
    let (_, notices) = complete(reopened.drain_once(DRAIN).await);
    assert!(dismissed(&notices, &b_id, &id));
    assert!(call_notices(&notices).is_empty());
    assert!(reopened.active_call().await.is_none());
    assert!(matches!(
        lines(&reopened, &b_id).await.as_slice(),
        [(_, SystemLine::CallDeclined { by_me: true })]
    ));
}

#[tokio::test]
async fn a_reopened_ring_uses_the_original_deadline_without_a_remote_hangup() {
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
    let (id, _) = dial(&a.core, &a_id).await;
    a.stop().await;
    let isolated = phone.open().0;
    assert_eq!(
        call_notices(&complete(isolated.drain_once(DRAIN).await).1).len(),
        1
    );
    let clock = clock.unwrap();
    clock.advance(Duration::from_secs(49));
    assert_eq!(isolated.active_call().await.as_deref(), Some(id.as_str()));
    clock.advance(Duration::from_secs(1));
    assert_eq!(
        state(&isolated, &id, CallStateView::Ended).await.reason,
        Some(EndReason::Missed)
    );
    assert!(matches!(
        lines(&isolated, &b_id).await.as_slice(),
        [(_, SystemLine::CallMissed { .. })]
    ));
}

#[tokio::test]
async fn ordinary_pause_releases_the_timer_but_not_the_offer() {
    let chat = Chat::new(Some(TestClock::new())).await;
    let Chat {
        a,
        a_id,
        b,
        phone,
        clock,
        ..
    } = chat;
    let (id, _) = dial(&a.core, &a_id).await;
    state(&b.core, &id, CallStateView::RingingIn).await;
    a.stop().await;
    b.core.pause().await;
    let clock = clock.unwrap();
    clock.advance(Duration::from_secs(50));
    let (_, notices) = complete(b.core.drain_once(DRAIN).await);
    assert_eq!(
        call_notices(&notices),
        [(
            id.as_str(),
            flare_core::notify::native_id(&id),
            "Missed call"
        )]
    );
    let reopened = phone.open().0;
    assert!(reopened.active_call().await.is_none());
}

#[tokio::test]
async fn expired_exact_readmission_dismisses_before_the_idle_disposition() {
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
    let (id, _) = dial(&a.core, &a_id).await;
    a.stop().await;
    let reader = phone.open().0;
    let (_, ring) = complete(reader.drain_once(DRAIN).await);
    assert_eq!(call_notices(&ring).len(), 1);
    clock.unwrap().advance(Duration::from_secs(50));

    let reopened = phone.open().0;
    let notices = Arc::new(Mutex::new(Vec::new()));
    let received = Arc::clone(&notices);
    reopened.set_notifier(Box::new(move |notice| {
        received.lock().unwrap().push(notice)
    }));
    assert!(matches!(reopened.answer_call(&id).await, AnswerCall::Gone));
    eventually("expired readmission dismisses the exact ring", || async {
        dismissed(&notices.lock().unwrap(), &b_id, &id).then_some(())
    })
    .await;
    assert!(
        lines(&reopened, &b_id).await.is_empty(),
        "an unread sibling disposition can still win"
    );
    reopened.pause().await;
    let (_, missed) = complete(reader.drain_once(DRAIN).await);
    assert_eq!(
        call_notices(&missed),
        [(
            id.as_str(),
            flare_core::notify::native_id(&id),
            "Missed call"
        )]
    );
}

#[tokio::test]
async fn native_ring_callback_can_reenter_core_and_dismiss_follows_it() {
    let chat = Chat::new(None).await;
    let callback_core = chat.b.core.clone();
    let runtime = tokio::runtime::Handle::current();
    let output = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&output);
    let (entered, inside) = tokio::sync::oneshot::channel();
    let entered = Mutex::new(Some(entered));
    let (release, held) = std::sync::mpsc::sync_channel(1);
    let held = Mutex::new(held);
    chat.b.core.set_notifier(Box::new(move |notice| {
        if let NotificationKind::Call {
            call_id,
            expires_at: Some(_),
            ..
        } = &notice.kind
        {
            let current = runtime.block_on(callback_core.call_state(call_id));
            captured.lock().unwrap().push(notice);
            let signal = entered.lock().unwrap().take().unwrap();
            assert!(signal.send(current).is_ok());
            let _ = held.lock().unwrap().recv_timeout(DRAIN);
        } else {
            captured.lock().unwrap().push(notice);
        }
    }));
    let (id, _) = chat.dial().await;
    let current = tokio::time::timeout(DRAIN, inside).await.unwrap().unwrap();
    assert!(
        matches!(current, CallStateResult::Ok { call, .. } if call.state == CallStateView::RingingIn)
    );
    assert_eq!(
        chat.b.core.end_call(&id, EndReason::Declined).await,
        EndCall::Ended
    );
    assert_eq!(
        output.lock().unwrap().len(),
        1,
        "dismiss cannot overtake the callback"
    );
    release.send(()).unwrap();
    eventually("ring precedes exact dismissal", || async {
        let notices = output.lock().unwrap();
        (notices.len() == 2 && dismissed(&notices[1..], &chat.b_id, &id)).then_some(())
    })
    .await;
    chat.b.core.set_notifier(Box::new(drop));
}
