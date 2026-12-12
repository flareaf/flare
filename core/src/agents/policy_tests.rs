//! Scoped admission and voter-policy cases (ARCHITECTURE.md §6; Q9, Q10, Q21).

use super::*;
use crate::agent_card::{AiLine, Role};
use crate::codec::b64url;
use crate::store::chats::ChatState;

const SPONSOR: [u8; 32] = [1; 32];
const PEER: [u8; 32] = [2; 32];
const AGENT: [u8; 32] = [3; 32];

fn chat(kind: ChatKind) -> Chat {
    Chat {
        kind,
        id: "local".into(),
        group_id: Some("delivery".into()),
        mls_group_id: b"signed MLS id".to_vec(),
        state: ChatState::Active,
        internal: false,
        can_post: true,
        people: 0,
        agents: 0,
        contact_id: None,
        verified: false,
        auto_verified: false,
        key_changed: false,
        key_change_seen: false,
        peer_identity: match kind {
            ChatKind::Agent => Some(AGENT.to_vec()),
            ChatKind::Person => Some(PEER.to_vec()),
            ChatKind::Group => None,
        },
        name: None,
        group_photo: None,
        name_from_invite: None,
        unread: 0,
        unread_mention: false,
        has_draft: false,
        timer: None,
        updated_at: 1,
        last: None,
    }
}

fn card(chat: &Chat) -> AgentCard {
    AgentCard {
        v: 1,
        sponsor: b64url(&SPONSOR),
        agent_key: b64url(&AGENT),
        label: "Reporter".into(),
        host: "office".into(),
        ai: AiLine {
            name: "Local model".into(),
            vendor: "self-hosted".into(),
            proven_url: None,
        },
        roles: vec![Role::Read],
        chats: vec![b64url(&chat.mls_group_id)],
        expires_at: 150,
    }
}

fn person(identity: [u8; 32], admin: bool) -> Member {
    Member {
        identity,
        name: None,
        kind: MemberKind::Person,
        admin,
    }
}

#[test]
fn forbid_refuses_and_allow_commits() {
    let chat = chat(ChatKind::Group);
    let card = card(&chat);
    let mut state = GroupState::new("Team", &SPONSOR, 2);
    assert_eq!(
        may_add(Some(&state), &chat, &card, &SPONSOR),
        Ok(AddPath::Propose)
    );
    state.agents = AgentPolicy::Allow;
    assert_eq!(
        may_add(Some(&state), &chat, &card, &SPONSOR),
        Ok(AddPath::CommitNow)
    );
    state.agents = AgentPolicy::Forbid;
    assert_eq!(
        may_add(Some(&state), &chat, &card, &SPONSOR),
        Err(AddAgent::Forbidden)
    );
}

#[test]
fn a_chat_outside_the_card_is_refused() {
    let mut chat = chat(ChatKind::Group);
    let mut card = card(&chat);
    let state = GroupState::new("Team", &SPONSOR, 3);
    let supplied = [8; 32];
    assert_eq!(
        may_add(Some(&state), &chat, &card, &supplied),
        Err(AddAgent::NotSponsor)
    );
    card.chats = vec![b64url(chat.id.as_bytes()), b64url(b"delivery")];
    assert_eq!(
        may_add(Some(&state), &chat, &card, &SPONSOR),
        Err(AddAgent::NotInCard)
    );
    card.chats.push(b64url(&chat.mls_group_id));
    chat.internal = true;
    assert_eq!(
        may_add(Some(&state), &chat, &card, &SPONSOR),
        Err(AddAgent::Forbidden)
    );
}

#[test]
fn a_person_direct_always_asks_the_other_account() {
    let mut chat = chat(ChatKind::Person);
    let card = card(&chat);
    let mut state = GroupState::new("Direct", &SPONSOR, 2);
    state.agents = AgentPolicy::Allow;
    assert_eq!(
        may_add(Some(&state), &chat, &card, &SPONSOR),
        Ok(AddPath::Propose)
    );
    assert_eq!(may_add(None, &chat, &card, &SPONSOR), Ok(AddPath::Propose));
    let members = [person(SPONSOR, true), person(PEER, false)];
    assert_eq!(voters(&chat, &members, &SPONSOR), [PEER]);
    chat.peer_identity = Some(SPONSOR.to_vec());
    let voters = voters(&chat, &members, &SPONSOR);
    assert_eq!(voters, [PEER]);
    assert_eq!(
        tally(&voters, &HashMap::from([(SPONSOR, true)])).1,
        Settled::Open
    );
    assert_eq!(
        tally(&voters, &HashMap::from([(PEER, true)])).1,
        Settled::Add
    );
    assert_eq!(
        tally(&voters, &HashMap::from([(PEER, false)])).1,
        Settled::Refused
    );
}

#[test]
fn a_private_sponsor_room_only_admits_the_signed_subject() {
    let chat = chat(ChatKind::Agent);
    let mut card = card(&chat);
    let mut state = GroupState::new("Private", &SPONSOR, 1);
    state.agents = AgentPolicy::Allow;
    state.agent_chat = Some(b64url(&AGENT));
    card.chats.clear();
    assert_eq!(
        may_add(Some(&state), &chat, &card, &SPONSOR),
        Ok(AddPath::CommitNow)
    );
    card.agent_key = b64url(&PEER);
    card.chats.push(b64url(&chat.mls_group_id));
    assert_eq!(
        may_add(Some(&state), &chat, &card, &SPONSOR),
        Err(AddAgent::NotInCard)
    );
}

#[test]
fn a_majority_settles_and_half_refusing_closes() {
    let voters = [[2; 32], [3; 32], [4; 32], [5; 32]];
    let allows = HashMap::from([(voters[0], true), (voters[1], true), (SPONSOR, true)]);
    assert_eq!(tally(&voters[..3], &allows).1, Settled::Add);
    let (count, settled) = tally(&voters, &allows);
    assert_eq!(
        (count.allow, count.refuse, count.voters, settled),
        (2, 0, 4, Settled::Open)
    );
    let refuses = HashMap::from([(voters[0], false), (voters[1], false)]);
    assert_eq!(tally(&voters, &refuses).1, Settled::Refused);
    let voters = self::voters(&chat(ChatKind::Group), &[person(SPONSOR, true)], &SPONSOR);
    assert_eq!(tally(&voters, &HashMap::new()).1, Settled::Add);
}

#[test]
fn only_large_groups_restrict_voting_to_admins() {
    let chat = chat(ChatKind::Group);
    let mut people: Vec<_> = (1..=12).map(|i| person([i; 32], i <= 2)).collect();
    people.push(Member {
        kind: MemberKind::Agent,
        ..person([14; 32], true)
    });
    let small = voters(&chat, &people, &SPONSOR);
    assert_eq!(small.len(), 11);
    assert!(small.contains(&[12; 32]));
    assert!(!small.contains(&[14; 32]));
    people.push(person([13; 32], false));
    assert_eq!(voters(&chat, &people, &SPONSOR), [PEER]);
}
