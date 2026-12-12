//! Exercise the cell's revoked-agent fence and recovery through real MLS
//! commits and the encrypted outbox (agents.md A4; delivery.md D15–D17).

#[path = "agent_revocation/room.rs"]
mod room;

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::Notify;

use super::Cell;
use crate::agents::outcome::RevokeAgent;
use crate::codec::b64url;
use crate::net::NetError;
use crate::outcome::{
    GroupChange, GroupInfo, GroupInfoResult, GroupSettings, MemberKindOut, Message, MessageState,
    Messages, Send, SystemLine, Verification,
};
use crate::session::Failure;
use crate::support::proxy::{BlobFault, Proxy, Seen};
use crate::sync::commit::CommitIntent;
use crate::{Core, member_id};
use room::{NAME, Room, due_commits, entry, group};

const RENAMED: &str = "Launch readiness";
const TEXT: &str = "I can still talk while my rename waits";

#[tokio::test]
async fn a_foreign_revocation_parks_the_exact_rename_until_a_verified_newer_epoch() {
    let mut cell = Cell::start().await;
    let proxy = Proxy::start(cell.port).await;
    let room = Room::open(&mut cell, &proxy).await;
    let path = room.commit_request();
    let publisher = member_id(&room.member.identity);
    let removed = member_id(&room.host.key);
    let before = group(&room.member.core, &room.member_chat)
        .await
        .epoch()
        .as_u64();
    assert_live_agent(&room.sponsor.core, &room.sponsor_chat, &publisher, &removed).await;
    assert!(
        !group_info(&room.member.core, &room.member_chat)
            .await
            .me
            .admin
    );

    // Separate the signed server revocation from sending the sponsor's MLS Remove.
    assert_eq!(
        room.sponsor.core.revoke_agent(&room.host.id).await,
        RevokeAgent::Revoked { chats_left: 1 }
    );
    let since = proxy.seen.lock().unwrap().len();
    let (seq, original) = queue_rename(&room.member.core, &room.member_chat).await;
    room.member.core.flush().await.unwrap();
    assert_refused(&posts(&proxy, since, &path));
    assert_parked(&room.member.core, &room.member_chat, seq, &original, before).await;

    drop(room.member.core);
    let (member, _) = room.member.install.open();
    assert_parked(&member, &room.member_chat, seq, &original, before).await;
    member.flush().await.unwrap();
    let Send::Queued { message } = member.send(&room.member_chat, TEXT.into()).await else {
        panic!("the parked rename stranded the ordinary member's message");
    };
    member.flush().await.unwrap();
    member.flush().await.unwrap();
    assert_refused(&posts(&proxy, since, &path));
    assert_eq!(
        proxy.seen.lock().unwrap()[since..]
            .iter()
            .filter(|seen| {
                seen.signed && seen.request.starts_with("GET /v1/agents ") && status(seen) == 200
            })
            .count(),
        1,
        "a parked commit must not keep refreshing the roster"
    );

    room.sponsor.core.drain().await.unwrap();
    let messages = timeline(&room.sponsor.core, &room.sponsor_chat).await;
    let received = messages.iter().find(|m| m.id == message.id).unwrap();
    assert_eq!(received.text, TEXT);
    assert_eq!(received.state, MessageState::Received);
    assert_eq!(
        received.sender.as_ref().map(|sender| sender.id.as_str()),
        Some(publisher.as_str())
    );
    assert_eq!(
        group_info(&room.sponsor.core, &room.sponsor_chat)
            .await
            .name,
        NAME
    );

    room.sponsor.core.flush().await.unwrap();
    // The cell has advanced, but retrying without reading MLS cannot resume the rename.
    member.flush().await.unwrap();
    assert_parked(&member, &room.member_chat, seq, &original, before).await;
    assert_eq!(
        commit_statuses(&proxy, since, &path),
        [(409, false), (200, false)]
    );
    member.drain().await.unwrap();
    assert_eq!(
        group(&member, &room.member_chat).await.epoch().as_u64(),
        before + 1
    );
    assert_entry(&member, seq, &original, false).await;
    assert_eq!(group_info(&member, &room.member_chat).await.name, NAME);

    member.flush().await.unwrap();
    room.sponsor.core.drain().await.unwrap();
    assert_eq!(
        group(&room.sponsor.core, &room.sponsor_chat)
            .await
            .epoch()
            .as_u64(),
        before + 2
    );
    assert_eq!(
        commit_statuses(&proxy, since, &path),
        [(409, false), (200, false), (200, false)]
    );
    assert!(entry(&member, seq).await.is_none());
    assert_final_group(&room.sponsor.core, &room.sponsor_chat, &publisher).await;
    let messages = timeline(&room.sponsor.core, &room.sponsor_chat).await;
    let removal = removal_order(&messages, &removed, None);
    assert!(received.order < removal);
    assert!(removal < rename_order(&messages, &publisher));
}

#[tokio::test]
async fn a_known_revocation_keeps_the_original_rename_durable_until_its_removal_echo() {
    let mut cell = Cell::start().await;
    let proxy = Proxy::start(cell.port).await;
    let room = Room::open(&mut cell, &proxy).await;
    let path = room.commit_request();
    let publisher = member_id(&room.sponsor.identity);
    let removed = member_id(&room.host.key);
    let before = group(&room.member.core, &room.member_chat)
        .await
        .epoch()
        .as_u64();
    assert_live_agent(&room.member.core, &room.member_chat, &publisher, &removed).await;

    let (seq, original) = queue_rename(&room.sponsor.core, &room.sponsor_chat).await;
    assert_eq!(
        room.sponsor.core.revoke_agent(&room.host.id).await,
        RevokeAgent::Revoked { chats_left: 1 }
    );
    let key = b64url(&room.host.key);
    let commits = due_commits(&room.sponsor.core, &room.sponsor_chat).await;
    assert_eq!(commits.len(), 2);
    let duplicate = &commits[1];
    assert_eq!(
        duplicate.intent,
        Some(CommitIntent::RemoveAgents {
            agents: vec![key.clone()]
        })
    );
    let duplicate_seq = duplicate.seq;

    // Let the first refusal come from the cell. Lose only the accepted Remove's
    // HTTP answer; its MLS echo remains in the sponsor's authenticated mailbox.
    let since = proxy.seen.lock().unwrap().len();
    proxy.fault(&path, BlobFault::Pass);
    let release = Arc::new(Notify::new());
    release.notify_one();
    proxy.fault(
        &path,
        BlobFault::HoldAndLose {
            arrived: Arc::new(Notify::new()),
            release,
        },
    );
    assert!(matches!(
        room.sponsor.core.flush().await,
        Err(Failure::Net(NetError::Unreachable))
    ));
    let requests = posts(&proxy, since, &path);
    let [fenced, removal] = requests.as_slice() else {
        panic!("wanted the fenced rename followed by the removal");
    };
    assert_refused(std::slice::from_ref(fenced));
    assert_eq!((status(removal), removal.lost), (200, true));

    drop(room.sponsor.core);
    let (sponsor, _) = room.sponsor.install.open();
    let widened = CommitIntent::ClearRevocations {
        agents: vec![key],
        resume: Box::new(original.clone()),
    };
    assert_entry(&sponsor, seq, &widened, false).await;
    assert_eq!(
        group(&sponsor, &room.sponsor_chat).await.epoch().as_u64(),
        before
    );

    room.member.core.drain().await.unwrap();
    let intermediate = group_info(&room.member.core, &room.member_chat).await;
    assert_eq!(
        intermediate.name, NAME,
        "the accepted Remove must not also apply the rename"
    );
    assert_eq!(intermediate.agents, 0);
    assert_eq!(
        group(&room.member.core, &room.member_chat)
            .await
            .epoch()
            .as_u64(),
        before + 1
    );

    sponsor.drain().await.unwrap();
    assert_entry(&sponsor, seq, &original, false).await;
    sponsor.flush().await.unwrap();
    room.member.core.drain().await.unwrap();
    assert_final_group(&room.member.core, &room.member_chat, &publisher).await;
    assert_eq!(
        group(&room.member.core, &room.member_chat)
            .await
            .epoch()
            .as_u64(),
        before + 2
    );
    assert!(entry(&sponsor, seq).await.is_none());
    assert!(entry(&sponsor, duplicate_seq).await.is_none());
    // The separately queued RemoveAgents found no leaf: not even a refused POST.
    assert_eq!(
        commit_statuses(&proxy, since, &path),
        [(409, false), (200, true), (200, false)]
    );
    let messages = timeline(&room.member.core, &room.member_chat).await;
    assert!(
        removal_order(&messages, &removed, Some(&publisher)) < rename_order(&messages, &publisher)
    );
}

async fn queue_rename(core: &Core, chat: &str) -> (i64, CommitIntent) {
    let patch = GroupSettings {
        name: Some(RENAMED.into()),
        ..GroupSettings::default()
    };
    assert_eq!(
        core.set_group_settings(chat, patch.clone()).await,
        GroupChange::Done
    );
    let pending = due_commits(core, chat).await;
    assert_eq!(pending.len(), 1);
    let original = CommitIntent::Settings { state: patch };
    assert_eq!(pending[0].intent.as_ref(), Some(&original));
    (pending[0].seq, original)
}

async fn assert_entry(core: &Core, seq: i64, intent: &CommitIntent, parked: bool) {
    let row = entry(core, seq).await.unwrap();
    assert_eq!(row.intent.as_ref(), Some(intent));
    assert_eq!(row.parked, parked);
}

async fn assert_parked(core: &Core, chat: &str, seq: i64, intent: &CommitIntent, epoch: u64) {
    assert_entry(core, seq, intent, true).await;
    let group = group(core, chat).await;
    assert_eq!(group.epoch().as_u64(), epoch);
    assert!(group.pending_commit().is_none());
}

async fn group_info(core: &Core, chat: &str) -> GroupInfo {
    let result = core.group_info(chat).await;
    let GroupInfoResult::Ok { info } = result else {
        panic!("group info: {result:?}");
    };
    info
}

async fn assert_live_agent(core: &Core, chat: &str, peer: &str, agent: &str) {
    let info = group_info(core, chat).await;
    assert_eq!((info.name.as_str(), info.people, info.agents), (NAME, 2, 1));
    assert!(
        info.members
            .iter()
            .any(|row| row.kind == MemberKindOut::Agent && row.id == agent)
    );
    assert_verified_peer(&info, peer);
}

async fn assert_final_group(core: &Core, chat: &str, peer: &str) {
    let info = group_info(core, chat).await;
    assert_eq!(
        (info.name.as_str(), info.people, info.agents),
        (RENAMED, 2, 0)
    );
    assert_verified_peer(&info, peer);
}

fn assert_verified_peer(info: &GroupInfo, peer: &str) {
    let row = info.members.iter().find(|row| row.id == peer).unwrap();
    assert_eq!(row.kind, MemberKindOut::Person);
    assert!(!row.me);
    assert_eq!(row.verification, Some(Verification::Verified));
}

async fn timeline(core: &Core, chat: &str) -> Vec<Message> {
    let result = core.messages(chat, None, None).await;
    let Messages::Ok { messages, .. } = result else {
        panic!("group timeline: {result:?}");
    };
    messages
}

fn removal_order(messages: &[Message], agent: &str, author: Option<&str>) -> i64 {
    let removed: Vec<_> = messages
        .iter()
        .filter_map(|m| match m.system.as_deref() {
            Some(SystemLine::AgentRemoved { by, agent }) => Some((m.order, by, agent)),
            _ => None,
        })
        .collect();
    let [(order, by, member)] = removed.as_slice() else {
        panic!("expected exactly one removal");
    };
    assert_eq!(member.id, agent);
    assert_eq!(by.as_ref().map(|sender| sender.id.as_str()), author);
    *order
}

fn rename_order(messages: &[Message], author: &str) -> i64 {
    let renamed: Vec<_> = messages
        .iter()
        .filter_map(|m| match m.system.as_deref() {
            Some(SystemLine::GroupRenamed { by, name }) => Some((m.order, by, name)),
            _ => None,
        })
        .collect();
    let [(order, by, name)] = renamed.as_slice() else {
        panic!("expected exactly one rename");
    };
    assert_eq!(name.as_str(), RENAMED);
    assert_eq!(by.as_ref().map(|sender| sender.id.as_str()), Some(author));
    *order
}

fn status(seen: &Seen) -> u16 {
    seen.status
        .split_ascii_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap()
}

fn posts(proxy: &Proxy, since: usize, path: &str) -> Vec<Seen> {
    proxy.seen.lock().unwrap()[since..]
        .iter()
        .filter(|seen| seen.request.starts_with(path))
        .cloned()
        .collect()
}

fn commit_statuses(proxy: &Proxy, since: usize, path: &str) -> Vec<(u16, bool)> {
    posts(proxy, since, path)
        .iter()
        .map(|seen| (status(seen), seen.lost))
        .collect()
}

fn assert_refused(posts: &[Seen]) {
    let [post] = posts else {
        panic!("expected one fenced commit POST, got {}", posts.len());
    };
    assert_eq!(status(post), 409);
    assert!(!post.lost);
    assert_eq!(
        serde_json::from_str::<Value>(&post.body).unwrap()["code"],
        "revoked_agent_in_group"
    );
}
