//! Task 07: the agent host asks for an engagement and hears each step of
//! it through the host API `messages_wait` reads, once and in order, a
//! restart between steps included (docs/guidelines/agents.md A8–A10;
//! ARCHITECTURE.md §6).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use flare_core::Core;
use flare_core::agents::host::{
    HostClose, HostCreate, HostCursor, HostEngagementAsk, HostEngagementEvent,
    HostEngagementState as State, HostSend,
};
use flare_core::engagement::{
    AcceptEngagement, ConfirmEngagement, DeclineEngagement, EngagementDone, EngagementEdits,
    PendingEngagements, RefuseEngagement,
};
use flare_core::outcome::{
    AiLine, AnswerPairing, ChatKind, ChatState, Chats, DecidePairing, FindPairing, PairAnswered,
    PairApproved, PairOpen, PairingDecision, PairingDetails, Roles, Scope, Send,
};

use support::people::make_account;
use support::{Cell, Device, Running, eventually};

/// A host paired to `sponsor` for no room but its sponsor's, running.
async fn paired(cell: &Cell, sponsor: &Core) -> (Device, Running) {
    let device = Device::new(&cell.addr);
    let (host, _) = device.open();
    let ai = AiLine {
        name: "Claude".into(),
        vendor: "Anthropic".into(),
    };
    let PairOpen::Opened { code, .. } = host.agent_pair_open("Deploybot", Some(ai.clone())).await
    else {
        panic!("open the pairing");
    };
    let FindPairing::Found { pairing_id } = sponsor.find_pairing(&code).await else {
        panic!("find the pairing");
    };
    assert_eq!(
        sponsor.answer_pairing(&pairing_id).await,
        AnswerPairing::Answered
    );
    let PairAnswered::Words { .. } = host.agent_pair_answered().await else {
        panic!("confirm the details");
    };
    let PairingDetails::Ready { .. } = sponsor.pairing_details(&pairing_id).await else {
        panic!("open the details");
    };
    let scope = Scope {
        label: "Deploybot".into(),
        ai,
        roles: Roles {
            read: true,
            send: true,
            react: true,
            ..Roles::default()
        },
        chats: Vec::new(),
        days: 3,
    };
    let DecidePairing::Approved { .. } = sponsor
        .decide_pairing(&pairing_id, PairingDecision::Approve(scope))
        .await
    else {
        panic!("approve the host");
    };
    assert!(matches!(
        host.agent_pair_approved().await,
        PairApproved::Approved { .. }
    ));
    drop(host);
    let running = started(&device).await;
    (device, running)
}

async fn started(device: &Device) -> Running {
    let running = device.start();
    eventually("the host is live in its sponsor room", || async {
        running.core.host_preflight().await.ok()?;
        matches!(running.core.chats().await, Chats::Ok { chats }
            if chats.iter().any(|chat| chat.kind == ChatKind::Agent && chat.state == ChatState::Active))
        .then_some(())
    })
    .await;
    running
}

fn ask() -> HostEngagementAsk {
    HostEngagementAsk {
        title: "Kitchen remodel quote".into(),
        purpose: "Gather dates and a budget for the quote.".into(),
        opener: "Hi! Jordan asked me to collect **two things**.".into(),
        opener_format: Some(1),
        recipient_handle: None,
        lifetime_days: 14,
        reply_without_asking: true,
    }
}

async fn create(host: &Core) -> String {
    let HostCreate::Requested { engagement_id } = host.host_engagement_create(ask()).await else {
        panic!("ask for an engagement");
    };
    engagement_id
}

/// The sponsor's device sees the request and confirms it: the link.
async fn confirm(sponsor: &Core, id: &str) -> String {
    eventually("the sponsor sees the request", || async {
        let PendingEngagements::List { items } = sponsor.pending_engagements().await else {
            return None;
        };
        items.iter().any(|item| item.request_id == id).then_some(())
    })
    .await;
    let edits = EngagementEdits {
        title: "Kitchen remodel quote".into(),
        purpose: "Dates and a budget, please.".into(),
        opener: "Hi! Jordan asked me to collect two things.".into(),
        reply_without_asking: true,
    };
    let ConfirmEngagement::Started { link, .. } = sponsor.confirm_engagement(id, edits).await
    else {
        panic!("confirm the request");
    };
    link
}

/// Reads on from `cursor` as `messages_wait` does, until the host has
/// heard the engagement reach `state`; returns every step heard.
async fn until(host: &Core, cursor: &mut HostCursor, state: State) -> Vec<HostEngagementEvent> {
    let mut heard = Vec::new();
    for _ in 0..200 {
        if let Ok((page, next)) = host
            .host_new_since(*cursor, flare_core::agents::host::STDIO_CONSUMER)
            .await
        {
            *cursor = next;
            heard.extend(page.into_iter().filter_map(|message| message.engagement));
            if heard.iter().any(|event| event.state == state) {
                return heard;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("the host never heard {state:?}; it heard {heard:?}");
}

fn states(events: &[HostEngagementEvent]) -> Vec<State> {
    events.iter().map(|event| event.state).collect()
}

#[tokio::test]
async fn ready_joined_done_and_closed_each_reach_the_host_once_across_a_restart() {
    let cell = Cell::start().await;
    let sponsor = make_account(&cell, "Jordan").await;
    let (device, host) = paired(&cell, &sponsor.core).await;
    let mut cursor = host.core.host_cursor().await.unwrap();

    let id = create(&host.core).await;
    let list = host.core.host_engagements().await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!((list[0].id.as_str(), list[0].state), (id.as_str(), None));
    let link = confirm(&sponsor.core, &id).await;
    let heard = until(&host.core, &mut cursor, State::Ready).await;
    assert_eq!(states(&heard), [State::Ready]);
    assert_eq!(heard[0].id, id);
    assert_eq!(heard[0].link.as_deref(), Some(link.as_str()));
    let list = host.core.host_engagements().await.unwrap();
    assert_eq!(list[0].state, Some(State::Ready));
    assert_eq!(list[0].link.as_deref(), Some(link.as_str()));

    // The harness was handed `ready`; then the host stops, and the seat is
    // taken while it is down.
    host.core.host_engagements_seen(cursor.engagement).await;
    host.stop().await;
    let client = make_account(&cell, "Rae").await;
    let AcceptEngagement::Joined { chat_id } = client.core.accept_engagement(&link).await else {
        panic!("take the seat");
    };
    let host = started(&device).await;
    let mut cursor = host.core.host_cursor().await.unwrap();
    let joined = until(&host.core, &mut cursor, State::Joined).await;
    assert_eq!(
        states(&joined),
        [State::Joined],
        "ready is not handed out again"
    );
    assert_eq!(joined[0].by.as_deref(), Some("Rae"));
    let room = host.core.host_engagements().await.unwrap()[0]
        .chat_id
        .clone()
        .unwrap();

    assert!(matches!(
        client.core.send(&chat_id, "My budget is 500.".into()).await,
        Send::Queued { .. }
    ));
    eventually("the host reads the person", || async {
        let messages = host.core.host_messages(&room, None, 50).await.ok()?;
        messages
            .iter()
            .any(|message| message.text.as_deref() == Some("My budget is 500."))
            .then_some(())
    })
    .await;
    assert!(matches!(
        host.core.host_send(&room, "Thanks, Rae.", None).await,
        HostSend::Sent { .. }
    ));

    assert_eq!(
        client.core.engagement_done(&chat_id).await,
        EngagementDone::Sent
    );
    let done = until(&host.core, &mut cursor, State::Done).await;
    assert_eq!(states(&done), [State::Done]);
    assert_eq!(done[0].by.as_deref(), Some("Rae"));

    assert_eq!(host.core.host_engagement_close(&id).await, HostClose::Sent);
    let closed = until(&host.core, &mut cursor, State::Closed).await;
    assert_eq!(states(&closed), [State::Closed]);
    assert_eq!(
        host.core.host_engagements().await.unwrap()[0].state,
        Some(State::Closed)
    );
    assert_eq!(
        host.core.host_engagement_close(&id).await,
        HostClose::Closed
    );
    assert_eq!(
        host.core.host_engagement_close("no-such-engagement").await,
        HostClose::NotFound
    );
}

#[tokio::test]
async fn a_refused_request_and_a_declined_invite_reach_the_host() {
    let cell = Cell::start().await;
    let sponsor = make_account(&cell, "Jordan").await;
    let (_device, host) = paired(&cell, &sponsor.core).await;
    let mut cursor = host.core.host_cursor().await.unwrap();

    let refused = create(&host.core).await;
    eventually("the sponsor sees the request", || async {
        let PendingEngagements::List { items } = sponsor.core.pending_engagements().await else {
            return None;
        };
        items
            .iter()
            .any(|item| item.request_id == refused)
            .then_some(())
    })
    .await;
    assert_eq!(
        sponsor.core.refuse_engagement(&refused).await,
        RefuseEngagement::Sent
    );
    let heard = until(&host.core, &mut cursor, State::Refused).await;
    assert_eq!(states(&heard), [State::Refused]);
    assert_eq!(heard[0].id, refused);
    assert_eq!(
        host.core.host_engagement_close(&refused).await,
        HostClose::NotReady
    );

    let declined = create(&host.core).await;
    let link = confirm(&sponsor.core, &declined).await;
    let client = make_account(&cell, "Sam").await;
    assert_eq!(
        client.core.decline_engagement(&link).await,
        DeclineEngagement::Declined
    );
    let heard = until(&host.core, &mut cursor, State::Closed).await;
    assert_eq!(
        states(&heard),
        [State::Ready, State::Declined, State::Closed]
    );
    assert!(
        heard
            .iter()
            .all(|event| event.id == declined && event.by.is_none())
    );
}
