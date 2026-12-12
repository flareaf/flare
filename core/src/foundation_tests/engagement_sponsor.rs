//! Task 04: an agent's engagement request becomes a room the sponsor's
//! device builds, and its sealed bundle follows the room's epoch
//! (docs/guidelines/agents.md A8, A9; docs/guidelines/envelopes.md E7–E9;
//! docs/guidelines/keys.md K13).

use super::agent_pairing::active_group;
use super::own_group::admit;
use super::{Cell, Registered, Run};
use crate::Core;
use crate::agents::host::HostSend;
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::{b64url, new_id};
use crate::content::{Body, EngagementRequest, Envelope};
use crate::engagement::{
    self, ConfirmEngagement, EngagementEdits, PendingEngagements, RefuseEngagement, verify_grant,
    verify_lander,
};
use crate::invite::{self, Code};
use crate::mls::group_state;
use crate::outcome::{
    AiLine, AnswerPairing, ChatKind, DecidePairing, FindPairing, NeedsYou, NeedsYouItem,
    PairAnswered, PairApproved, PairOpen, PairingDecision, PairingDetails, RenewAgent, RevokeAgent,
    Roles, Scope,
};
use crate::store::{chats, engagements, outbox};
use crate::support::{Device, eventually};

pub(super) struct Rig {
    pub sponsor: Registered,
    /// A second device of the sponsor's, admitted before the agent was paired.
    pub sibling: Option<Registered>,
    pub host: Core,
    pub agent_id: String,
    /// The host follows its mailbox, as a real one does: it sends only then.
    _host_run: Run,
    _disk: Device,
}

pub(super) async fn rig(cell: &Cell, with_sibling: bool) -> Rig {
    let sponsor = Registered::original(cell, "Jordan", false).await;
    let sibling = if with_sibling {
        let sibling = Registered::sibling(cell, &sponsor).await;
        admit(&sponsor.core, &sibling.core).await;
        Some(sibling)
    } else {
        None
    };
    let disk = Device::new(&cell.addr);
    let (host, _) = disk.open();
    let ai = AiLine {
        name: "Claude".into(),
        vendor: "Anthropic".into(),
    };
    let PairOpen::Opened { code, .. } = host.agent_pair_open("Deploybot", Some(ai.clone())).await
    else {
        panic!("open host pairing");
    };
    let FindPairing::Found { pairing_id } = sponsor.core.find_pairing(&code).await else {
        panic!("find host pairing");
    };
    assert_eq!(
        sponsor.core.answer_pairing(&pairing_id).await,
        AnswerPairing::Answered
    );
    let PairAnswered::Words { .. } = host.agent_pair_answered().await else {
        panic!("confirm host details");
    };
    let PairingDetails::Ready { .. } = sponsor.core.pairing_details(&pairing_id).await else {
        panic!("open signed details");
    };
    let approval = PairingDecision::Approve(Scope {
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
    });
    let DecidePairing::Approved { agent_id, .. } =
        sponsor.core.decide_pairing(&pairing_id, approval).await
    else {
        panic!("approve the host");
    };
    assert!(matches!(
        host.agent_pair_approved().await,
        PairApproved::Approved { .. }
    ));
    let worker = Run::start(&sponsor.core);
    host.drain().await.unwrap();
    eventually("sponsor room", || active_group(&sponsor.core, &agent_id)).await;
    drop(worker);
    host.drain().await.unwrap();
    let host_run = Run::start(&host);
    eventually("host is live", || async {
        host.host_preflight().await.ok()
    })
    .await;
    Rig {
        sponsor,
        sibling,
        host,
        agent_id,
        _host_run: host_run,
        _disk: disk,
    }
}

/// What the host's tool will send (task 07): a request in the sponsor room,
/// its link for `recipient` (an identity key) alone when one is named.
pub(super) async fn request(host: &Core, reply: bool, recipient: Option<String>) -> String {
    let request_id = new_id();
    let body = Body::EngagementRequest(EngagementRequest {
        request_id: request_id.clone(),
        title: "Kitchen remodel quote".into(),
        purpose: "Gather dates and a budget for the quote.".into(),
        opener: "Hi! Jordan asked me to collect **two things**.".into(),
        opener_format: Some(1),
        recipient,
        lifetime_days: 14,
        reply_without_asking: reply,
    });
    let wire = Envelope::new(new_id(), unix_millis(), body);
    host.with_session(|s| {
        let room = chats::list(s.store.conn())?
            .into_iter()
            .find(|chat| chat.kind == ChatKind::Agent)
            .unwrap();
        s.save(|tx| outbox::queue_control(tx, &room.id, &wire, unix_seconds()))
    })
    .await
    .unwrap();
    host.flush().await.unwrap();
    request_id
}

async fn pending(core: &Core) -> Vec<String> {
    let PendingEngagements::List { items } = core.pending_engagements().await else {
        panic!("pending list");
    };
    items.into_iter().map(|item| item.request_id).collect()
}

fn edits(reply_without_asking: bool) -> EngagementEdits {
    EngagementEdits {
        title: "Kitchen remodel quote".into(),
        purpose: "Dates and a budget, please.".into(),
        opener: "Hi! Jordan asked me to collect two things.".into(),
        reply_without_asking,
    }
}

pub(super) async fn confirm(rig: &Rig, request_id: &str, reply: bool) -> (String, String) {
    let ConfirmEngagement::Started { chat_id, link } = rig
        .sponsor
        .core
        .confirm_engagement(request_id, edits(reply))
        .await
    else {
        panic!("confirm the request");
    };
    // The Add, then the bundle at its epoch, the setting and the link.
    rig.sponsor.core.flush().await.unwrap();
    (chat_id, link)
}

/// The room the host was engaged for, once its Welcome and link arrived.
async fn hosted(host: &Core) -> (Vec<u8>, String) {
    eventually("host holds the link and the room", || async {
        host.with_session(|s| {
            let conn = s.store.conn();
            let Some(seat) = engagements::open_seats(conn)?.into_iter().last() else {
                return Ok(None);
            };
            let chat = crate::store::agent_activity::visible_chat_id(conn, &seat.mls_id)?;
            Ok(chat.map(|chat| (seat.mls_id, chat)))
        })
        .await
        .unwrap()
    })
    .await
}

pub(super) async fn room_epoch(core: &Core, chat_id: &str) -> u64 {
    core.with_session(|s| {
        let chat = chats::by_id(s.store.conn(), chat_id)?.unwrap();
        Ok(s.mls
            .load_group(&chat.mls_group_id)?
            .unwrap()
            .epoch()
            .as_u64())
    })
    .await
    .unwrap()
}

/// The cell's copy of the bundle, opened with the link's key.
async fn bundle_epoch(core: &Core, link: &str) -> u64 {
    let Code::Engagement { token, key } = invite::read(link) else {
        panic!("an engagement link");
    };
    let net = core.with_session(|s| Ok(s.net.clone())).await.unwrap();
    let sealed = crate::net::engagements::fetch(&net.client, &token)
        .await
        .unwrap()
        .unwrap();
    let bundle = engagement::open(&key, &token.selector, &sealed.bundle).unwrap();
    verify_lander(&bundle.lander).unwrap();
    assert!(!bundle.group_info.is_empty() && !bundle.tree.is_empty());
    sealed.epoch
}

#[tokio::test]
async fn a_confirmed_request_builds_the_room_and_its_bundle_follows_every_commit() {
    let cell = Cell::start().await;
    let rig = rig(&cell, true).await;
    let sibling = rig.sibling.as_ref().unwrap();
    sibling.core.drain().await.unwrap();

    let request_id = request(&rig.host, true, None).await;
    rig.sponsor.core.drain().await.unwrap();
    sibling.core.drain().await.unwrap();
    let expected = std::slice::from_ref(&request_id);
    assert_eq!(pending(&rig.sponsor.core).await, expected);
    assert_eq!(pending(&sibling.core).await, expected);
    let NeedsYou::List { items } = rig.sponsor.core.needs_you().await else {
        panic!("needs you");
    };
    assert!(items.iter().any(|item| matches!(item,
        NeedsYouItem::Engagement { request_id: id, agent_label, .. }
            if *id == request_id && agent_label == "Deploybot")));

    let (chat_id, link) = confirm(&rig, &request_id, true).await;
    assert!(pending(&rig.sponsor.core).await.is_empty());
    let (mls_id, host_key) = rig
        .sponsor
        .core
        .with_session(|s| {
            let chat = chats::by_id(s.store.conn(), &chat_id)?.unwrap();
            let group = s.mls.load_group(&chat.mls_group_id)?.unwrap();
            let state = group_state(&group).unwrap();
            let engagement = state.engagement.unwrap();
            let wire = crate::codec::unb64url(&engagement.grant).unwrap();
            let (grant, sponsor) = verify_grant(&wire).unwrap();
            assert_eq!(sponsor, s.identity);
            assert_eq!(grant.group_id().unwrap(), chat.mls_group_id);
            assert!(!engagement.closed);
            let agent = crate::store::agents::by_id(s.store.conn(), &rig.agent_id)?.unwrap();
            assert!(
                group
                    .members()
                    .any(|m| m.signature_key.as_slice() == agent.key.as_slice())
            );
            Ok((chat.mls_group_id, agent.key))
        })
        .await
        .unwrap();
    assert_eq!(
        bundle_epoch(&rig.sponsor.core, &link).await,
        room_epoch(&rig.sponsor.core, &chat_id).await
    );

    // The host is in the room by its grant and holds the same link.
    let (held_room, hosted) = hosted(&rig.host).await;
    assert_eq!(held_room, mls_id);
    let held = rig
        .host
        .with_session(|s| {
            assert_eq!(s.me(), host_key);
            Ok(engagements::open_seats(s.store.conn())?)
        })
        .await
        .unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].request_id.as_deref(), Some(request_id.as_str()));

    // The second sponsor device hears the answer and keeps the link too.
    sibling.core.drain().await.unwrap();
    assert!(pending(&sibling.core).await.is_empty());
    let kept = sibling
        .core
        .with_session(|s| Ok(engagements::open_seats(s.store.conn())?))
        .await
        .unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].mls_id, mls_id);

    // A key update while the seat is open seals the bundle again.
    let before = room_epoch(&rig.sponsor.core, &chat_id).await;
    assert_eq!(
        rig.sponsor.core.update_keys(&chat_id).await,
        crate::outcome::UpdateKeys::Queued
    );
    let after = room_epoch(&rig.sponsor.core, &chat_id).await;
    assert!(after > before);
    assert_eq!(bundle_epoch(&rig.sponsor.core, &link).await, after);

    // So does the agent's own renewal commit in the room.
    assert!(matches!(
        rig.sponsor.core.renew_agent(&rig.agent_id, 3).await,
        RenewAgent::Renewed { .. } | RenewAgent::NotExtended { .. }
    ));
    rig.sponsor.core.flush().await.unwrap();
    let renewed = eventually("the agent's renewal resealed", || async {
        // Under the cell's mailbox and fetch limits; a refused drain is
        // tried again on the next turn.
        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
        rig.sponsor.core.drain().await.ok()?;
        let epoch = room_epoch(&rig.sponsor.core, &chat_id).await;
        (epoch > after && bundle_epoch(&rig.sponsor.core, &link).await == epoch).then_some(epoch)
    })
    .await;
    assert!(renewed > after);

    // `reply_without_asking`: the agent's first send goes out unheld.
    assert!(matches!(
        rig.host.host_send(&hosted, "When suits you?", None).await,
        HostSend::Sent { .. }
    ));
    assert_eq!(b64url(&mls_id).len(), 22);
}

#[tokio::test]
async fn refused_held_and_revoked_requests() {
    let cell = Cell::start().await;
    let rig = rig(&cell, false).await;

    // Refused: the agent hears it and nothing is built.
    let refused = request(&rig.host, false, None).await;
    rig.sponsor.core.drain().await.unwrap();
    assert_eq!(
        rig.sponsor.core.refuse_engagement(&refused).await,
        RefuseEngagement::Sent
    );
    assert!(pending(&rig.sponsor.core).await.is_empty());
    assert_eq!(
        rig.sponsor.core.refuse_engagement(&refused).await,
        RefuseEngagement::Gone
    );
    assert!(matches!(
        rig.sponsor
            .core
            .confirm_engagement(&refused, edits(false))
            .await,
        ConfirmEngagement::Gone
    ));
    let invalid = request(&rig.host, false, None).await;
    rig.sponsor.core.drain().await.unwrap();
    let mut bad = edits(false);
    bad.title = "  ".into();
    assert!(matches!(
        rig.sponsor.core.confirm_engagement(&invalid, bad).await,
        ConfirmEngagement::Invalid
    ));

    // No package for the agent: nothing is built and Confirm can be retried.
    let count = |core: &Core| {
        let core = core.clone();
        async move {
            core.with_session(|s| Ok(chats::list(s.store.conn())?.len()))
                .await
                .unwrap()
        }
    };
    let chats_before = count(&rig.sponsor.core).await;
    let empty = crate::groups::claim::ClaimReply {
        identity_key: b64url(&rig.sponsor.identity),
        key_packages: Vec::new(),
    };
    assert!(matches!(
        rig.sponsor
            .core
            .confirm_engagement_claimed(&invalid, edits(false), empty)
            .await,
        ConfirmEngagement::NoPackage
    ));
    assert_eq!(count(&rig.sponsor.core).await, chats_before);
    assert!(pending(&rig.sponsor.core).await.contains(&invalid));

    // Without `reply_without_asking` the agent's first send is held.
    let (_, _) = confirm(&rig, &invalid, false).await;
    let (_, hosted) = hosted(&rig.host).await;
    assert!(matches!(
        rig.host.host_send(&hosted, "When suits you?", None).await,
        HostSend::Held { .. }
    ));

    // A request that arrives after the agent was revoked is dropped.
    let late = request(&rig.host, false, None).await;
    assert!(matches!(
        rig.sponsor.core.revoke_agent(&rig.agent_id).await,
        RevokeAgent::Revoked { .. }
    ));
    rig.sponsor.core.drain().await.unwrap();
    assert!(!pending(&rig.sponsor.core).await.contains(&late));
}
