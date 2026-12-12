//! Real-cell call history, finite drain and writer handoff (F5; E2/E4; D2).

#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "call_timeouts/deadlines.rs"]
mod deadlines;
#[path = "call_timeouts/handoff.rs"]
mod handoff;
mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use flare_core::notify::{Drained, Notification, NotificationKind, drain_headless};
use flare_core::outcome::{
    AnswerCall, CallSignalSent, CallStateResult, CallStateView, CallView, EndCall, MarkCall,
    MarkRead, Messages, StartCall, SystemLine,
};
use flare_core::secrets::SecretStore;
use flare_core::{CallStep, Core, EndReason, TestClock};
use support::devices::link_device;
use support::people::{connect, create_account, only_chat};
use support::{Cell, Device, Running, eventually, turn::Stub};

const DRAIN: Duration = Duration::from_secs(3);

struct Chat {
    a: Running,
    a_id: String,
    b: Running,
    b_id: String,
    phone: Device,
    clock: Option<TestClock>,
    cell: Cell,
    _provider: Stub,
    _caller_install: Device,
}

impl Chat {
    async fn new(clock: Option<TestClock>) -> Self {
        let provider = Stub::start().await;
        let cell = provider.cell().await;
        let caller = Device::new(&cell.addr);
        let phone = Device::new(&cell.addr);
        let (caller, phone) = if let Some(clock) = &clock {
            (
                caller.with_call_clock(clock.clone()),
                phone.with_call_clock(clock.clone()),
            )
        } else {
            (caller, phone)
        };
        let a = caller.start();
        create_account(&a.core, "Ana").await;
        let b = phone.start();
        create_account(&b.core, "Ben").await;
        let (a_id, b_id) = connect(&a, &b).await;
        assert!(a.core.server_info().await.calls() && b.core.server_info().await.calls());
        assert_eq!(b.core.mark_read(&b_id).await, MarkRead::Ok);
        Self {
            a,
            a_id,
            b,
            b_id,
            phone,
            clock,
            cell,
            _provider: provider,
            _caller_install: caller,
        }
    }

    async fn dial(&self) -> (String, String) {
        dial(&self.a.core, &self.a_id).await
    }

    fn advance(&self, secs: u64) {
        self.clock
            .as_ref()
            .unwrap()
            .advance(Duration::from_secs(secs));
    }
}

fn sdp(ufrag: &str) -> String {
    let fingerprint = std::iter::repeat_n("AB", 32).collect::<Vec<_>>().join(":");
    format!("v=0\r\na=ice-ufrag:{ufrag}\r\na=fingerprint:sha-256 {fingerprint}\r\n")
}

async fn dial(core: &Core, chat: &str) -> (String, String) {
    dial_as(core, chat, false).await
}

async fn dial_as(core: &Core, chat: &str, video: bool) -> (String, String) {
    let StartCall::Ok { call_id, .. } = core.start_call(chat, video).await else {
        panic!("direct call starts");
    };
    let mut offer = sdp("exact-offer");
    if video {
        offer.push_str("m=video 9 UDP/TLS/RTP/SAVPF 96\r\n");
    }
    assert_eq!(
        core.send_call_signal(&call_id, CallStep::Offer, Some(offer.clone()))
            .await,
        CallSignalSent::Queued
    );
    sent(core, chat).await;
    (call_id, offer)
}

async fn sent(core: &Core, chat: &str) {
    eventually("local outbox clears after cell accepts", || async {
        (!core.sending(chat).await).then_some(())
    })
    .await;
}

async fn state(core: &Core, id: &str, state: CallStateView) -> CallView {
    eventually("call reaches expected state", || async {
        match core.call_state(id).await {
            CallStateResult::Ok { call, .. } if call.state == state => Some(call),
            _ => None,
        }
    })
    .await
}

async fn answer(core: &Core, id: &str, offer: &str) {
    let AnswerCall::Ok { offer: actual, .. } = core.answer_call(id).await else {
        panic!("callee accepts");
    };
    assert!(
        actual == offer,
        "only the exact consented offer is returned"
    );
    assert_eq!(
        core.send_call_signal(id, CallStep::Answer, Some(sdp("answer")))
            .await,
        CallSignalSent::Queued
    );
}

async fn lines(core: &Core, chat: &str) -> Vec<(u64, SystemLine)> {
    let Messages::Ok { messages, .. } = core.messages(chat, None, None).await else {
        panic!("timeline accessible");
    };
    messages
        .into_iter()
        .filter_map(|message| {
            message.system.and_then(|line| {
                matches!(
                    *line,
                    SystemLine::CallMissed { .. }
                        | SystemLine::CallNoAnswer { .. }
                        | SystemLine::CallDeclined { .. }
                        | SystemLine::CallEnded { .. }
                        | SystemLine::CallFailed
                )
                .then_some((message.at, *line))
            })
        })
        .collect()
}

fn complete(result: Drained) -> (u32, Vec<Notification>) {
    let Drained::Ok {
        complete: true,
        unread,
        notifications,
    } = result
    else {
        panic!("finite signed drain completed");
    };
    (unread, notifications)
}

fn call_notices(notifications: &[Notification]) -> Vec<(&str, i32, &str)> {
    notifications
        .iter()
        .filter_map(|notice| match &notice.kind {
            NotificationKind::Call { call_id, .. } => {
                Some((call_id.as_str(), notice.native_id, notice.body.as_str()))
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn ring_survives_a_signed_headless_drain() {
    let chat = Chat::new(None).await;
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
    let vault = || phone.secrets.get("account").unwrap().unwrap();
    let (_, notices) = complete(drain_headless(phone.dir.path().to_owned(), vault(), DRAIN).await);
    assert_eq!(
        call_notices(&notices),
        [(
            id.as_str(),
            flare_core::notify::native_id(&id),
            "Incoming call"
        )]
    );
    let notice = &notices[0];
    let json = serde_json::to_value(notice).unwrap();
    let expires = json["expiresAt"].as_u64().unwrap();
    assert!(
        json.get("sdp").is_none()
            && json.get("signals").is_none()
            && json.get("iceServers").is_none()
            && json.get("offer").is_none()
    );
    assert!(expires > 0 && notice.chat_id == b_id && json["video"] == false);
    assert_eq!(stored_call(&phone, &b_id, &id), (Some(expires), false));
    let (_, replay) = complete(drain_headless(phone.dir.path().to_owned(), vault(), DRAIN).await);
    assert!(
        call_notices(&replay).is_empty(),
        "the acknowledged offer is not notified again"
    );

    let running = phone.start();
    let notices = Arc::new(Mutex::new(Vec::new()));
    let received = Arc::clone(&notices);
    running.core.set_notifier(Box::new(move |notice| {
        received.lock().unwrap().push(notice)
    }));
    assert_eq!(
        running.core.active_call().await.as_deref(),
        Some(id.as_str())
    );
    let CallStateResult::Ok { call, signals } = running.core.call_state(&id).await else {
        panic!("ring restored");
    };
    assert!(
        call.state == CallStateView::RingingIn && call.ice_servers.is_empty() && signals.is_empty()
    );
    answer(&running.core, &id, &offer).await;
    assert_eq!(stored_call(&phone, &b_id, &id), (None, true));
    eventually("accepted call dismisses the exact native ring", || async {
        dismissed(&notices.lock().unwrap(), &b_id, &id).then_some(())
    })
    .await;
    state(&a.core, &id, CallStateView::Connecting).await;
}

#[tokio::test]
async fn missed_after_a_drain_replaces_notification_and_is_unread_once() {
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
    let isolated = phone.open().0;
    let (unread, ring) = complete(isolated.drain_once(DRAIN).await);
    let native = flare_core::notify::native_id(&id);
    assert_eq!(
        call_notices(&ring),
        [(id.as_str(), native, "Incoming call")]
    );
    clock.unwrap().advance(Duration::from_secs(45));
    let ended = state(&a.core, &id, CallStateView::Ended).await;
    assert_eq!(ended.reason, Some(EndReason::Missed));
    sent(&a.core, &a_id).await;
    let (after, missed) = complete(isolated.drain_once(DRAIN).await);
    assert_eq!(after, unread + 1);
    assert_eq!(
        call_notices(&missed),
        [(id.as_str(), native, "Missed call")]
    );
    assert!(
        serde_json::to_value(&missed[0])
            .unwrap()
            .get("expiresAt")
            .is_none()
    );
    assert_eq!(stored_call(&phone, &b_id, &id), (None, true));
    assert!(call_notices(&complete(isolated.drain_once(DRAIN).await).1).is_empty());
    assert!(isolated.active_call().await.is_none());
    assert!(matches!(
        lines(&isolated, &b_id).await.as_slice(),
        [(_, SystemLine::CallMissed { video: false })]
    ));
    assert_eq!(isolated.mark_read(&b_id).await, MarkRead::Ok);
    assert_eq!(only_chat(&isolated).await.unwrap().unread, 0);
}

fn dismissed(notices: &[Notification], chat: &str, id: &str) -> bool {
    notices.iter().any(|notice| {
        notice.chat_id == chat
            && notice.native_id == flare_core::notify::native_id(id)
            && notice.title.is_empty()
            && notice.body.is_empty()
            && matches!(&notice.kind, NotificationKind::CallDismiss { call_id } if call_id == id)
    })
}

fn stored_call(device: &Device, chat: &str, id: &str) -> (Option<u64>, bool) {
    use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
    use std::fmt::Write;
    use zeroize::Zeroizing;

    let secret = Zeroizing::new(device.secrets.get("account").unwrap().unwrap());
    let db = Connection::open_with_flags(
        device.dir.path().join("flare.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let mut pragma = Zeroizing::new(String::from("PRAGMA key = \"x'"));
    for byte in &secret[1..33] {
        write!(pragma, "{byte:02x}").unwrap();
    }
    pragma.push_str("'\";");
    db.execute_batch(&pragma).unwrap();
    let pending = db
        .query_row(
            "SELECT ring_until FROM pending_calls WHERE chat_id = ?1 AND call_id = ?2",
            params![chat, id],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .unwrap();
    let closed = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM closed_calls WHERE chat_id = ?1 AND call_id = ?2)",
            params![chat, id],
            |row| row.get(0),
        )
        .unwrap();
    (pending.map(|at| u64::try_from(at).unwrap()), closed)
}
