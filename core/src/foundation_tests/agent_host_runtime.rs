//! Task 27: the production host, two real MLS rooms and a durable renewal
//! (ARCHITECTURE.md §6; docs/guidelines/agents.md A3, A5; envelopes.md E4).

#[path = "agent_host_runtime/app.rs"]
mod app;
#[path = "agent_host_runtime/holds.rs"]
mod holds;
#[path = "agent_host_runtime/human.rs"]
mod human;

use super::agent_conversation::named;
use super::agent_pairing::active_group;
use super::fixture::verified_peer;
use super::{Cell, Registered, Run};
use crate::credential::Kind;
use crate::outcome::{
    AddAgent, Agents, AiLine, AnswerPairing, ChatKind, Chats, DecidePairing, FindPairing,
    MessageState, Messages, PairAnswered, PairApproved, PairOpen, PairingDecision, PairingDetails,
    RenewAgent, Roles, Scope, Send,
};
use crate::store::{agent_self, chats, outbox};
use crate::support::{Device, eventually};
use crate::sync::commit::CommitIntent;

#[tokio::test]
async fn real_agent_host_recovers_renewal_in_private_and_scoped_rooms_after_restart() {
    let cell = Cell::start().await;
    let sponsor = Registered::original(&cell, "Ana", false).await;
    let peer = Registered::original(&cell, "Ben", false).await;
    let peer_id = verified_peer(&sponsor, &peer).await;
    let scoped = named(&sponsor.core, &peer_id, "Launch crew").await;
    let delivery = sponsor
        .core
        .with_session(|s| {
            Ok(chats::by_id(s.store.conn(), &scoped)?
                .unwrap()
                .group_id
                .unwrap())
        })
        .await
        .unwrap();
    peer.core.drain().await.unwrap();

    let mut disk = Device::new(&cell.addr);
    let (host, _) = disk.open();
    let ai = AiLine {
        name: "Paired model".into(),
        vendor: "Model vendor".into(),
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
    let PairAnswered::Words { words } = host.agent_pair_answered().await else {
        panic!("confirm host details");
    };
    let PairingDetails::Ready { view } = sponsor.core.pairing_details(&pairing_id).await else {
        panic!("open signed details");
    };
    assert_eq!(view.check_words, words.each_ref().map(String::as_str));
    assert!(view.proven_url.is_none());
    let approval = PairingDecision::Approve(Scope {
        label: "Deploybot".into(),
        ai,
        roles: Roles {
            read: true,
            send: true,
            ..Roles::default()
        },
        chats: vec![scoped.clone()],
        days: 1,
    });
    let DecidePairing::Approved { agent_id, .. } =
        sponsor.core.decide_pairing(&pairing_id, approval).await
    else {
        panic!("approve known subject");
    };
    assert!(matches!(
        host.agent_pair_approved().await,
        PairApproved::Approved { .. }
    ));

    let worker = Run::start(&sponsor.core);
    // A signed mailbox read makes this agent eligible for its first Welcome.
    host.drain().await.unwrap();
    let private = eventually("exact sponsor room", || {
        active_group(&sponsor.core, &agent_id)
    })
    .await;
    drop(worker);
    host.drain().await.unwrap();
    let private_sponsor = sponsor.chat(&private).await;
    let private_host = host
        .with_session(|s| {
            let agent = s.agent.as_ref().unwrap();
            assert_eq!(s.me(), agent.key);
            assert_ne!(s.me(), s.identity);
            let row = chats::by_group(s.store.conn(), &private)?.unwrap();
            assert_eq!(row.kind, ChatKind::Agent);
            assert_eq!(
                row.peer_identity.as_deref(),
                Some(sponsor.identity.as_slice())
            );
            Ok(row.id)
        })
        .await
        .unwrap();
    assert!(matches!(
        host.agent_pair_open("Another", None).await,
        PairOpen::Exists
    ));

    assert_eq!(
        sponsor.core.add_agent(&scoped, &agent_id).await,
        AddAgent::Queued
    );
    sponsor.core.flush().await.unwrap();
    host.drain().await.unwrap();
    peer.core.drain().await.unwrap();
    let hosted_chat = host
        .with_session(|s| Ok(chats::by_group(s.store.conn(), &delivery)?.unwrap().id))
        .await
        .unwrap();
    let old = expiry(&host).await;
    let RenewAgent::Renewed { expires_at } = sponsor.core.renew_agent(&agent_id, 7).await else {
        panic!("sign monotonic replacement");
    };
    let expires_at = u64::try_from(expires_at).unwrap();
    assert!(expires_at > old);
    sponsor.core.flush().await.unwrap();
    host.drain().await.unwrap();
    host.with_session(|s| {
        let conn = s.store.conn();
        let mut targets = Vec::new();
        for due in outbox::due(conn, u64::MAX >> 1)? {
            let entry = outbox::get(conn, due.seq)?.unwrap();
            if matches!(entry.intent, Some(CommitIntent::Update)) {
                targets.push(entry.chat_id);
            }
        }
        targets.sort();
        let mut rooms = vec![private_host.clone(), hosted_chat.clone()];
        rooms.sort();
        assert_eq!(targets, rooms);
        Ok(())
    })
    .await
    .unwrap();
    drop(host);
    let (reopened, _) = disk.open();
    assert_eq!(expiry(&reopened).await, expires_at);
    assert!(matches!(reopened.chats().await, Chats::Ok {chats} if chats.len()==2));
    reopened.flush().await.unwrap();
    sponsor.core.drain().await.unwrap();
    peer.core.drain().await.unwrap();

    let member = reopened.with_session(|s| Ok(s.me())).await.unwrap();
    for (on, room) in [
        (&sponsor, private.as_str()),
        (&sponsor, delivery.as_str()),
        (&peer, delivery.as_str()),
    ] {
        let group = on.group(room).await;
        let leaf = crate::mls::members(&group)
            .filter_map(|leaf| leaf.ok().map(|(_, leaf)| leaf))
            .find(|leaf| leaf.subject_key == member)
            .unwrap();
        assert_eq!(
            (leaf.kind, leaf.identity, leaf.not_after),
            (Kind::Agent, sponsor.identity, Some(expires_at))
        );
        let card = crate::mls::card_bytes(group.extensions(), &member)
            .unwrap()
            .unwrap();
        assert_eq!(
            crate::agent_card::verify(card).unwrap().expires_at,
            expires_at
        );
    }
    assert!(
        matches!(sponsor.core.agents().await, Agents::List {agents} if agents[0].expires_at as u64 == expires_at)
    );
    assert!(matches!(
        sponsor
            .core
            .send(&private_sponsor, "The sponsor wrote this".into())
            .await,
        Send::Queued { .. }
    ));
    sponsor.core.flush().await.unwrap();
    reopened.drain().await.unwrap();
    assert!(
        matches!(reopened.messages(&private_host, None, None).await, Messages::Ok {messages,..}
        if messages.iter().any(|m| m.text == "The sponsor wrote this" && !m.mine
            && m.state==MessageState::Received && m.sender.as_ref().and_then(|sender| sender.name.as_deref()) == Some("Ana")))
    );
    assert_eq!(
        reopened
            .send(&private_host, "People's CLI must not send as a host".into())
            .await,
        Send::NotAllowed
    );
    drop(reopened);
    // Observe only the enrolled host's mailbox and deliveries, never a
    // pairing response carrying the one-use token.
    let proxy = crate::support::proxy::Proxy::start_streaming_mailbox(cell.port).await;
    disk.addr.base.clone_from(&proxy.base);
    let (reopened, _) = disk.open();
    prove_attachment(
        &sponsor.core,
        &reopened,
        &private_sponsor,
        &private_host,
        &hosted_chat,
        &proxy,
        &private,
    )
    .await;
    let peer_group = peer.chat(&delivery).await;
    holds::prove(
        holds::Rooms {
            sponsor: (&sponsor.core, &scoped),
            peer: (&peer.core, &peer_group),
            host: (&reopened, &hosted_chat),
            group: &delivery,
        },
        &proxy,
    )
    .await;
}

async fn expiry(core: &crate::Core) -> u64 {
    core.with_session(|s| Ok(agent_self::get(s.store.conn())?.unwrap().expires_at))
        .await
        .unwrap()
}

/// A real cell releases its encrypted blob only behind the agent bearer and
/// this conversation. The host API accepts no raw blob id or file key.
async fn prove_attachment(
    sponsor: &crate::Core,
    host: &crate::Core,
    sponsor_chat: &str,
    host_chat: &str,
    other_chat: &str,
    relay: &crate::support::proxy::Proxy,
    delivery: &str,
) {
    use crate::agents::host::{HostError, HostSend};
    use crate::blob::{Upload, crypto::seal_bytes};
    use crate::clock::{unix_millis, unix_seconds};
    use crate::codec::{b64url, new_id};
    use crate::content::{Attachment, Body, Envelope, Media};

    assert!(matches!(
        host.host_conversations().await,
        Err(HostError::Unavailable)
    ));
    let worker = Run::start(host);
    eventually("the host authenticates its followed mailbox", || async {
        host.host_preflight().await.ok()
    })
    .await;
    let route = format!("POST /v1/groups/{delivery}/messages ");
    relay.fault(
        &route,
        crate::support::proxy::BlobFault::Refuse {
            status: 403,
            code: "agent_not_for_group",
            retry_after: None,
            after_forward: false,
        },
    );
    assert_eq!(
        host.host_send(host_chat, "This attempt is refused", None)
            .await,
        HostSend::Refused
    );
    assert!(host.host_preflight().await.is_ok());
    assert!(matches!(
        host.host_send(host_chat, "The next attempt leaves", None)
            .await,
        HostSend::Sent { .. }
    ));
    let requests: Vec<_> = relay
        .seen
        .lock()
        .unwrap()
        .iter()
        .filter(|seen| seen.request.starts_with(&route))
        .map(|seen| (seen.agent_bearer, seen.status.clone()))
        .collect();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|(agent, _)| *agent));
    assert!(requests[0].1.contains(" 403 "));
    assert!(requests[1].1.contains(" 202 "));
    sponsor.drain().await.unwrap();
    assert!(
        matches!(sponsor.messages(sponsor_chat, None, None).await, Messages::Ok {messages,..}
        if messages.iter().any(|m| m.text=="The next attempt leaves") &&
           messages.iter().all(|m| m.text!="This attempt is refused"))
    );

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ciphertext");
    let plain = b"release notes from the sponsor\n";
    let (sealed, bytes) = seal_bytes(plain).unwrap();
    std::fs::write(&path, bytes).unwrap();
    let Upload::Done { blob, .. } = sponsor
        .upload_sealed(sponsor_chat, &new_id(), &path, &sealed)
        .await
    else {
        panic!("scoped ciphertext upload");
    };
    let id = new_id();
    let envelope = Envelope::new(
        id.clone(),
        unix_millis(),
        Body::Media(Media {
            attachments: vec![Attachment {
                blob_id: blob.blob_id.clone(),
                key: b64url(&sealed.key),
                digest: b64url(&sealed.digest),
                size: sealed.plain_len,
                media_type: "text/plain".into(),
                name: Some("Release notes.txt".into()),
                width: None,
                height: None,
                duration_ms: None,
                waveform: None,
                thumbnail: None,
                alt: None,
                document: None,
                // An agent-made pointer stays the legacy one (E12).
                progressive_v1: None,
            }],
            caption: Some("For the launch".into()),
            reply_to: None,
            forwarded: false,
            mentions: Vec::new(),
        }),
    );
    sponsor
        .with_session(|s| {
            let bytes = envelope.to_bytes().unwrap();
            s.save(|tx| outbox::queue_message(tx, sponsor_chat, None, &bytes, unix_seconds()))
        })
        .await
        .unwrap();
    sponsor.flush().await.unwrap();
    eventually("the host has a verified attachment row", || async {
        host.host_messages(host_chat, None, 20)
            .await
            .ok()?
            .iter()
            .any(|message| message.message_id == id && message.attachments.len() == 1)
            .then_some(())
    })
    .await;
    let (file, opened) = host.host_attachment(host_chat, &id, 0).await.unwrap();
    assert_eq!(
        (
            file.name.as_str(),
            file.media_type.as_str(),
            opened.as_slice()
        ),
        ("Release notes.txt", "text/plain", plain.as_slice())
    );
    assert!(matches!(
        host.host_attachment(other_chat, &id, 0).await,
        Err(HostError::NoSuchMessage)
    ));
    assert!(matches!(
        host.host_attachment(host_chat, &id, 1).await,
        Err(HostError::NoAttachment)
    ));
    drop(worker);
}
