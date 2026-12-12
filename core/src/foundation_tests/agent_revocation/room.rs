//! Set up a real named group and an authenticated agent leaf without Task 25's
//! group admission UI (ARCHITECTURE.md §6; agents.md A4–A5; envelopes.md E4).

use openmls::prelude::MlsGroup;
use reqwest::Method;
use serde_json::json;

use super::super::agent_host::{ClaimedHost, HostPairing, LABEL, MODEL, VENDOR};
use super::super::fixture::{Registered, verified_peer};
use crate::agents::outcome::{
    AiLine, AnswerPairing, DecidePairing, FindPairing, PairingDecision, PairingDetails, Roles,
    Scope,
};
use crate::clock::unix_seconds;
use crate::codec::{b64url, new_id, unb64url};
use crate::groups::{apply, signed_claim};
use crate::mls::Change;
use crate::net::{Body, mailbox};
use crate::outcome::{AgentConsentOutcome, AgentPolicy, CreateGroup, GroupChange, GroupSettings};
use crate::store::{
    chats,
    outbox::{self, Entry, Kind},
};
use crate::support::Cell;
use crate::support::proxy::Proxy;
use crate::tokens::{delivery_token_hash, key_package_ref};
use crate::{CellAddr, Core};

pub(super) const NAME: &str = "Launch crew";

pub(super) struct Room {
    pub sponsor: Registered,
    pub member: Registered,
    pub host: ClaimedHost,
    pub sponsor_chat: String,
    pub member_chat: String,
    pub group_id: String,
}

impl Room {
    pub async fn open(cell: &mut Cell, proxy: &Proxy) -> Self {
        // Do not route the host claim (which reads a token) through an observer.
        let host_addr = cell.addr.clone();
        cell.addr.base.clone_from(&proxy.base);
        let sponsor = Registered::original(cell, "Ana", false).await;
        let member = Registered::original(cell, "Ben", false).await;
        let member_id = verified_peer(&sponsor, &member).await;

        let created = sponsor.core.create_group(NAME, &[member_id], false).await;
        let CreateGroup::Started {
            chat_id: sponsor_chat,
        } = created
        else {
            panic!("named group: {created:?}");
        };
        assert_eq!(
            sponsor
                .core
                .set_group_settings(
                    &sponsor_chat,
                    GroupSettings {
                        agent_policy: Some(AgentPolicy::Allow),
                        ..GroupSettings::default()
                    }
                )
                .await,
            GroupChange::Done,
        );
        sponsor.core.flush().await.unwrap();
        let group_id = sponsor
            .core
            .with_session(|session| {
                Ok(chats::by_id(session.store.conn(), &sponsor_chat)?
                    .unwrap()
                    .group_id
                    .unwrap())
            })
            .await
            .unwrap();
        member.core.drain().await.unwrap();
        let member_chat = member.chat(&group_id).await;
        member.core.flush().await.unwrap();
        sponsor.core.drain().await.unwrap();

        let host = pair(&host_addr, &sponsor.core, &sponsor_chat).await;
        admit(&sponsor, &sponsor_chat, &group_id, &host).await;
        member.core.drain().await.unwrap();
        // This fixture tests a blocked commit, not withholding consent.
        // A previously unapproved agent now correctly holds user traffic.
        assert_eq!(
            member
                .core
                .agent_consent(&member_chat, &crate::member_id(&host.key), true)
                .await,
            AgentConsentOutcome::Sent
        );
        member.core.flush().await.unwrap();
        sponsor.core.drain().await.unwrap();
        Self {
            sponsor,
            member,
            host,
            sponsor_chat,
            member_chat,
            group_id,
        }
    }

    pub fn commit_request(&self) -> String {
        format!("POST /v1/groups/{}/commits ", self.group_id)
    }
}

async fn pair(addr: &CellAddr, sponsor: &Core, chat: &str) -> ClaimedHost {
    let mut pairing = HostPairing::open(addr).await;
    assert_eq!(
        sponsor.find_pairing(&pairing.code).await,
        FindPairing::Found {
            pairing_id: pairing.id.clone(),
        }
    );
    assert_eq!(
        sponsor.answer_pairing(&pairing.id).await,
        AnswerPairing::Answered
    );
    let words = pairing.details().await;
    let PairingDetails::Ready { view } = sponsor.pairing_details(&pairing.id).await else {
        panic!("sponsor did not receive signed host details");
    };
    assert!(
        view.check_words == words,
        "sponsor and host saw different check words"
    );
    let decision = sponsor
        .decide_pairing(
            &pairing.id,
            PairingDecision::Approve(Scope {
                label: LABEL.into(),
                ai: AiLine {
                    name: MODEL.into(),
                    vendor: VENDOR.into(),
                },
                roles: Roles {
                    read: true,
                    ..Roles::default()
                },
                chats: vec![chat.to_owned()],
                days: 5,
            }),
        )
        .await;
    let DecidePairing::Approved { agent_id, .. } = decision else {
        panic!("sponsor did not approve host: {decision:?}");
    };
    let host = pairing.claim().await;
    assert_eq!(agent_id, host.id);
    host.publish().await;
    host
}

async fn admit(sponsor: &Registered, chat_id: &str, group_id: &str, host: &ClaimedHost) {
    let net = sponsor.net().await;
    let claimed = signed_claim(&net).await.unwrap();
    assert_eq!(claimed.identity_key, b64url(&sponsor.identity));
    let (mut group, token, body) = sponsor
        .core
        .with_session(|session| {
            let chat = chats::by_id(session.store.conn(), chat_id)?.unwrap();
            let mut group = session.mls.load_group(&chat.mls_group_id)?.unwrap();
            let (package, reference) = claimed
                .key_packages
                .iter()
                .find_map(|text| {
                    let wire = unb64url(text)?;
                    let package = session
                        .mls
                        .claimed_agent_package(&wire, &sponsor.identity, &host.key, &host.card)
                        .ok()?;
                    Some((package, key_package_ref(&wire, &net.client.cell().host)))
                })
                .unwrap();
            let token = session.mls.token(&group)?;
            let epoch = group.epoch().as_u64();
            let commit = session.mls.commit(
                &mut group,
                &Change {
                    adds: vec![(package, reference.clone())],
                    agent_cards: vec![host.card.clone()],
                    ..Change::default()
                },
            )?;
            let body = json!({
                "epoch": epoch,
                "commit": b64url(&commit.commit),
                "removed": commit.removed_refs,
                "next_delivery_token_hash": delivery_token_hash(&session.mls.next_token(&group)?),
                "welcomes": [{
                    "key_package_refs": [reference],
                    "welcome": b64url(&commit.welcome.unwrap()),
                }],
            });
            session.save(|_| Ok(()))?;
            Ok((group, token, body))
        })
        .await
        .unwrap();
    let reply = net
        .bearer(
            Method::POST,
            &format!("/v1/groups/{group_id}/commits"),
            &b64url(&token),
            Some(Body::json(&body).unwrap()),
            &[("idempotency-key", new_id())],
        )
        .await
        .unwrap();
    assert_eq!(reply.status, 200);
    sponsor
        .core
        .with_session(|session| {
            let chat = chats::by_id(session.store.conn(), chat_id)?.unwrap();
            session.mls.merge(&mut group)?;
            session
                .save(|tx| apply::refresh(tx, &sponsor.identity, &chat, &group, None, &[], None))?;
            Ok(())
        })
        .await
        .unwrap();

    let welcome = host
        .mailbox()
        .await
        .into_iter()
        .find(|item| {
            item.kind == mailbox::Kind::Welcome && item.group_id.as_deref() == Some(group_id)
        })
        .unwrap();
    let (joined, _, _) = host.mls.join(&welcome.bytes, None).unwrap();
    assert_eq!(joined.epoch(), group.epoch());
    assert!(
        joined
            .members()
            .any(|leaf| leaf.signature_key.as_slice() == host.key.as_slice())
    );
}

pub(super) async fn due_commits(core: &Core, chat: &str) -> Vec<Entry> {
    core.with_session(|session| {
        let conn = session.store.conn();
        let mut commits = Vec::new();
        for due in outbox::due(conn, unix_seconds())?
            .into_iter()
            .filter(|due| due.chat_id == chat)
        {
            if let Some(row) = outbox::get(conn, due.seq)?
                && row.kind == Kind::Commit
            {
                commits.push(row);
            }
        }
        Ok(commits)
    })
    .await
    .unwrap()
}

pub(super) async fn entry(core: &Core, seq: i64) -> Option<Entry> {
    core.with_session(|session| Ok(outbox::get(session.store.conn(), seq)?))
        .await
        .unwrap()
}

pub(super) async fn group(core: &Core, chat: &str) -> MlsGroup {
    core.with_session(|session| {
        let chat = chats::by_id(session.store.conn(), chat)?.unwrap();
        Ok(session.mls.load_group(&chat.mls_group_id)?.unwrap())
    })
    .await
    .unwrap()
}
