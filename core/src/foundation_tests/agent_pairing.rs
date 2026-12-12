//! Sponsor pairing, exact MLS admission, renewal and revocation against a
//! disposable cell (ARCHITECTURE.md §6, D12; docs/guidelines/agents.md A2–A5).

#[path = "agent_pairing/guards.rs"]
mod guards;

#[path = "agent_pairing/renewal.rs"]
mod renewal;
use renewal::assert_renewal;

use std::collections::BTreeSet;

use openmls::prelude::MlsGroup;
use reqwest::Method;
use serde::Deserialize;

use super::agent_host::{ClaimedHost, HostPairing, LABEL, MACHINE, MODEL, VENDOR};
use super::{Cell, Registered, Run, direct, eventually, own_group};
use crate::Core;
use crate::agent_card::{self, Role};
use crate::clock::{rfc3339, unix_millis};
use crate::codec::{b64url, new_id, unb64url};
use crate::content::{Body, Envelope};
use crate::credential::Kind;
use crate::mls;
use crate::net::mailbox;
use crate::outcome::{
    AiLine, AnswerPairing, ChatKind, DecidePairing, FindPairing, NoticeKind, Notices,
    PairingDecision, PairingDetails, RenewAgent, RevokeAgent, Roles, Scope,
};
use crate::store::agents::{self, State, StoredAgent};
use crate::store::chats;
use crate::support::proxy::Proxy;

#[tokio::test]
async fn agent_pairing_joins_both_sponsor_devices_and_renews_then_revokes_exactly() {
    let mut cell = Cell::start().await;
    let host_addr = cell.addr.clone(); // The proxy only sees sponsor traffic, never the host claim.
    let proxy = Proxy::start_streaming_mailbox(cell.port).await;
    cell.addr.base.clone_from(&proxy.base);
    let sponsor = Registered::original(&cell, "Sponsor", false).await;
    let laptop = Registered::sibling(&cell, &sponsor).await;
    own_group::admit(&sponsor.core, &laptop.core).await;
    let contact = Registered::original(&cell, "Teammate", false).await;
    let (person_group, person_chat) = direct(&sponsor, &contact, Some(&laptop), false).await;
    let mut pairing = HostPairing::open(&host_addr).await;
    check_words(&sponsor.core, &mut pairing).await;

    let DecidePairing::Approved {
        agent_id,
        chat_id: None,
    } = sponsor
        .core
        .decide_pairing(&pairing.id, approve(vec![person_chat]))
        .await
    else {
        panic!("valid pairing was not approved before the host published");
    };
    let host = pairing.claim().await;
    assert_eq!(host.id, agent_id);
    let signed = agent_card::verify(&host.card).unwrap();
    assert_eq!(signed.label, LABEL);
    assert_eq!(signed.host, MACHINE);
    assert_eq!(
        (signed.ai.name.as_str(), signed.ai.vendor.as_str()),
        (MODEL, VENDOR)
    );
    assert_eq!(signed.agent_key(), Ok(host.key));
    assert_eq!(signed.sponsor_key(), Ok(sponsor.identity));
    assert_eq!(
        signed.chats,
        [b64url(
            sponsor.group(&person_group).await.group_id().as_slice()
        )]
    );
    assert!(signed.allows(Role::Read) && signed.allows(Role::Send));
    assert!(!signed.allows(Role::React) && !signed.allows(Role::Ask));

    // Prove the sibling learns the binding from the private account notice,
    // not by adopting names or keys from a server roster or the later Welcome.
    sponsor.core.flush().await.unwrap();
    laptop.core.drain().await.unwrap();
    assert_notice(&laptop.core, &agent_id, NoticeKind::AgentPaired).await;
    let announced = local_agent(&laptop.core, &agent_id).await.unwrap();
    assert_eq!(announced.key, host.key);
    assert!(announced.chat_id.is_none());
    assert_eq!(announced.card.as_deref(), Some(host.card.as_slice()));

    let _run = Run::start(&sponsor.core);
    // The worker sees the offline host before its first mailbox read. Its
    // readiness probe must not spend the key-package claim cooldown.
    eventually("worker checks for the still-offline host", || async {
        proxy
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|entry| {
                entry.request.starts_with("GET /v1/agents ")
                    && entry.signed
                    && entry.status.contains(" 200 ")
            })
            .then_some(())
    })
    .await;
    let pending = local_agent(&sponsor.core, &agent_id).await.unwrap();
    assert_eq!(pending.state, State::Joining);
    assert!(pending.chat_id.is_none());
    host.publish().await;
    let group_id = eventually("sponsor admits the newly online agent", || async {
        active_group(&sponsor.core, &agent_id).await
    })
    .await;
    laptop.core.drain().await.unwrap();
    assert_eq!(
        active_group(&laptop.core, &agent_id).await.as_deref(),
        Some(group_id.as_str())
    );
    let mut agent_group = join_direct(&host, &group_id).await;
    let siblings = BTreeSet::from([sponsor.subject, laptop.subject]);
    let before = agent_group.epoch().as_u64();
    let peers = subjects(&agent_group, sponsor.identity);
    assert_eq!(peers, (siblings.clone(), BTreeSet::from([host.key])));
    assert_eq!(
        subjects(&laptop.group(&group_id).await, sponsor.identity),
        peers
    );

    // Lose an accepted sibling renewal. Its signed re-read must find the
    // exact key and expiry, and the agent must decrypt the matching material.
    let renew = format!("PUT /v1/agents/{agent_id}/credential ");
    *proxy.lose.lock().unwrap() = Some(renew.clone());
    let RenewAgent::Renewed { expires_at } = laptop.core.renew_agent(&agent_id, 7).await else {
        panic!("sibling could not reconcile the lost renewal");
    };
    assert_lost_once(&proxy, &renew, 200);
    let expires = u64::try_from(expires_at).unwrap();
    assert!(expires > signed.expires_at);
    let fresh = cell_agent(&laptop, &agent_id).await;
    assert_eq!(fresh.key(), host.key);
    assert_eq!(rfc3339(&fresh.expires_at), Some(expires));
    assert!(fresh.revoked_at.is_none());
    laptop.core.flush().await.unwrap();
    assert_renewal(&host, &mut agent_group, &group_id, &laptop, expires).await;

    let text = Envelope::new(
        new_id(),
        unix_millis(),
        Body::Text {
            body: "Agent can still reach its sponsor".into(),
            reply_to: None,
            mentions: vec![],
            forwarded: false,
        },
    );
    let encrypted = host
        .mls
        .encrypt(&mut agent_group, &text.to_bytes().unwrap())
        .unwrap();
    assert_eq!(
        host.token_send_status(&group_id, encrypted.clone()).await,
        202
    );

    // Lose a successful DELETE as well. The exact revoked key must be
    // observed on the cell, then disappear from both sponsor MLS epochs.
    let revoke = format!("DELETE /v1/agents/{agent_id} ");
    *proxy.lose.lock().unwrap() = Some(revoke.clone());
    assert_eq!(
        sponsor.core.revoke_agent(&agent_id).await,
        RevokeAgent::Revoked { chats_left: 1 }
    );
    assert_lost_once(&proxy, &revoke, 204);
    let revoked = cell_agent(&laptop, &agent_id).await;
    assert_eq!(revoked.key(), host.key);
    assert!(revoked.revoked_at.is_some());
    assert_eq!(host.mailbox_status().await, 401);
    assert_eq!(host.token_send_status(&group_id, encrypted).await, 403);
    // Drain the sibling only once the sponsor has submitted both the own
    // notice and the Remove (the MLS epoch can advance before the notice).
    sponsor.core.flush().await.unwrap();
    let after = eventually("the Remove is merged on the sponsor", || async {
        let group = sponsor.group(&group_id).await;
        (group.epoch().as_u64() > before && subjects(&group, sponsor.identity).1.is_empty())
            .then_some(group)
    })
    .await;
    laptop.core.drain().await.unwrap();
    assert_notice(&laptop.core, &agent_id, NoticeKind::AgentRevoked).await;
    let other = laptop.group(&group_id).await;
    assert_eq!(other.epoch(), after.epoch());
    for group in [&after, &other] {
        assert_eq!(
            subjects(group, sponsor.identity),
            (siblings.clone(), BTreeSet::new())
        );
        assert!(
            mls::card_bytes(group.extensions(), &host.key)
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(
        local_agent(&laptop.core, &agent_id).await.unwrap().state,
        State::Revoked
    );
}

async fn answer(core: &Core, id: &str, code: &str) {
    assert_eq!(
        core.find_pairing(code).await,
        FindPairing::Found {
            pairing_id: id.to_owned()
        }
    );
    assert!(matches!(
        core.pairing_details(id).await,
        PairingDetails::Waiting
    ));
    assert_eq!(core.answer_pairing(id).await, AnswerPairing::Answered);
}

async fn check_words(core: &Core, host: &mut HostPairing) {
    answer(core, &host.id, &host.code).await;
    let words = host.details().await;
    let PairingDetails::Ready { view } = core.pairing_details(&host.id).await else {
        panic!("no authenticated pairing display");
    };
    assert!(
        view.check_words == words,
        "host and sponsor check words differ"
    );
    assert_eq!(
        (view.label.as_str(), view.machine.as_str(), view.os.as_str()),
        (LABEL, MACHINE, "macOS")
    );
}

fn approve(chats: Vec<String>) -> PairingDecision {
    PairingDecision::Approve(Scope {
        label: LABEL.into(),
        ai: AiLine {
            name: MODEL.into(),
            vendor: VENDOR.into(),
        },
        roles: Roles {
            read: true,
            send: true,
            ..Roles::default()
        },
        chats,
        days: 1,
    })
}

async fn assert_notice(core: &Core, agent: &str, kind: NoticeKind) {
    let Notices::Ok { notices } = core.notices().await else {
        panic!("notices unavailable")
    };
    assert_eq!(
        notices
            .iter()
            .filter(|notice| notice.device_id.as_deref() == Some(agent)
                && notice.event == kind
                && notice.name == LABEL)
            .count(),
        1
    );
}

async fn local_agent(core: &Core, id: &str) -> Option<StoredAgent> {
    core.with_session(|session| Ok(agents::by_id(session.store.conn(), id)?))
        .await
        .unwrap()
}

pub(super) async fn active_group(core: &Core, id: &str) -> Option<String> {
    core.with_session(|session| {
        let conn = session.store.conn();
        let Some(agent) = agents::by_id(conn, id)?.filter(|held| held.state == State::Active)
        else {
            return Ok(None);
        };
        let Some(chat_id) = agent.chat_id else {
            return Ok(None);
        };
        let chat = chats::by_id(conn, &chat_id)?.unwrap();
        assert_eq!(chat.kind, ChatKind::Agent);
        assert_eq!(chat.peer_identity.as_deref(), Some(agent.key.as_slice()));
        Ok(chat.group_id)
    })
    .await
    .unwrap()
}

pub(super) async fn join_direct(host: &ClaimedHost, group: &str) -> MlsGroup {
    let items = host.mailbox().await;
    let mut welcomes = items
        .iter()
        .filter(|item| item.kind == mailbox::Kind::Welcome);
    let welcome = welcomes.next().unwrap();
    assert!(welcomes.next().is_none());
    assert_eq!(welcome.group_id.as_deref(), Some(group));
    let (joined, _, state) = host.mls.join(&welcome.bytes, None).unwrap();
    assert_eq!(
        state.unwrap().agent_chat.as_deref(),
        Some(b64url(&host.key).as_str())
    );
    assert_eq!(
        mls::card_bytes(joined.extensions(), &host.key).unwrap(),
        Some(host.card.as_slice())
    );
    joined
}

fn subjects(group: &MlsGroup, identity: [u8; 32]) -> (BTreeSet<[u8; 32]>, BTreeSet<[u8; 32]>) {
    let (mut devices, mut agents) = (BTreeSet::new(), BTreeSet::new());
    for leaf in mls::members(group).map(|member| member.unwrap().1) {
        assert_eq!(leaf.identity, identity);
        let added = match leaf.kind {
            Kind::Device => devices.insert(leaf.subject_key),
            Kind::Agent => agents.insert(leaf.subject_key),
        };
        assert!(added, "duplicate subject in agent direct");
    }
    (devices, agents)
}

#[derive(Deserialize)]
struct CellAgent {
    agent_id: String,
    agent_key: String,
    expires_at: String,
    revoked_at: Option<String>,
}

impl CellAgent {
    fn key(&self) -> [u8; 32] {
        unb64url(&self.agent_key).unwrap().try_into().unwrap()
    }
}

async fn cell_agent(on: &Registered, id: &str) -> CellAgent {
    let reply = on
        .net()
        .await
        .signed(Method::GET, "/v1/agents", None, &[])
        .await
        .unwrap();
    assert_eq!(reply.status, 200);
    let listed: Vec<CellAgent> = reply.json().unwrap();
    listed
        .into_iter()
        .find(|agent| agent.agent_id == id)
        .unwrap()
}

fn assert_lost_once(proxy: &Proxy, path: &str, status: u16) {
    let seen = proxy.seen.lock().unwrap();
    let mut target = seen.iter().filter(|entry| entry.request.starts_with(path));
    let acted = target.next().unwrap();
    assert!(acted.signed && acted.lost && acted.status.contains(&format!(" {status} ")));
    assert!(target.next().is_none(), "mutating request was repeated");
}
