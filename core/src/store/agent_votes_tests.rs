//! Proposal and consent persistence cases (docs/guidelines/envelopes.md E2, E4; Q10, Q31).

#![allow(clippy::unwrap_used)]

use super::*;
use crate::outcome::ChatKind;
use crate::store::{Store, chats, members};

fn chat(conn: &Connection, id: &str) -> Result<(), StoreError> {
    chats::insert(
        conn,
        &chats::NewChat {
            id,
            mls_group_id: id.as_bytes(),
            group_id: Some(id),
            peer_identity: None,
            name_from_invite: None,
            kind: ChatKind::Group,
        },
        1,
    )
}

const BINDING: Binding = Binding {
    agent_key: [1; 32],
    sponsor: [2; 32],
    proposer: [3; 32],
    package_digest: [4; 32],
    expires_at: 600,
    epoch: 6,
};

#[test]
fn disclosure_requires_the_current_exact_proposal_and_cannot_relabel_it() -> Result<(), StoreError>
{
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("flare.db"), &[42; 32])?;
    let conn = store.conn();
    chat(conn, "group")?;
    chat(conn, "other")?;
    assert!(!attach_card(conn, "group", &BINDING, b"too early")?);
    assert!(propose(conn, "group", &BINDING, None)?);
    assert!(!attach_card(conn, "other", &BINDING, b"different room")?);
    for unrelated in [
        Binding {
            proposer: [9; 32],
            ..BINDING
        },
        Binding {
            sponsor: [9; 32],
            ..BINDING
        },
        Binding {
            expires_at: 500,
            ..BINDING
        },
        Binding {
            epoch: 5,
            ..BINDING
        },
    ] {
        assert!(!attach_card(conn, "group", &unrelated, b"not bound")?);
    }
    assert!(attach_card(conn, "group", &BINDING, b"original")?);
    assert!(!attach_card(conn, "group", &BINDING, b"rewritten")?);
    assert_eq!(
        list(conn, "group")?[0].card.as_deref(),
        Some(&b"original"[..])
    );

    let rebind = Binding {
        sponsor: [9; 32],
        package_digest: [9; 32],
        ..BINDING
    };
    assert!(!propose(conn, "group", &rebind, None)?);
    assert!(!replay(conn, "group", &BINDING, 7)?);
    let newer = Binding {
        package_digest: [8; 32],
        ..BINDING
    };
    assert!(propose(conn, "group", &newer, None)?);
    assert!(!attach_card(conn, "group", &BINDING, b"delayed")?);
    assert!(
        get(conn, "group", &BINDING.agent_key)?
            .unwrap()
            .card
            .is_none()
    );
    assert!(attach_card(conn, "group", &newer, b"new proposal's card")?);
    assert!(!transition(
        conn,
        "group",
        &newer,
        State::Open,
        State::Adding
    )?);
    Ok(())
}

#[test]
fn a_terminal_add_refusal_reopens_only_the_exact_ticket_for_retry() -> Result<(), StoreError> {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("flare.db"), &[3; 32])?;
    let conn = store.conn();
    let ticket = AgentPackage {
        bytes: "requested".into(),
        server_ref: "ref".into(),
    };
    let next_ticket = AgentPackage {
        bytes: "fresh".into(),
        server_ref: "different".into(),
    };
    let card = b"accepted card";
    chat(conn, "group")?;
    propose(conn, "group", &BINDING, Some(&ticket))?;
    attach_card(conn, "group", &BINDING, card)?;
    transition(conn, "group", &BINDING, State::Open, State::Adding)?;
    assert!(!fail_add(conn, "group", &next_ticket, card)?);
    assert!(!fail_add(conn, "group", &ticket, b"other card")?);
    assert_eq!(
        get(conn, "group", &BINDING.agent_key)?.unwrap().state,
        State::Adding
    );
    assert!(fail_add(conn, "group", &ticket, card)?);
    let fresh = Binding {
        package_digest: [7; 32],
        ..BINDING
    };
    assert!(propose(conn, "group", &fresh, Some(&next_ticket))?);
    attach_card(conn, "group", &fresh, card)?;
    transition(conn, "group", &fresh, State::Open, State::Adding)?;
    assert!(!fail_add(conn, "group", &ticket, card)?);
    assert_eq!(
        get(conn, "group", &BINDING.agent_key)?.unwrap().key_package,
        Some(next_ticket)
    );
    Ok(())
}

#[test]
fn originating_device_can_claim_each_replay_and_settle_only_once() -> Result<(), StoreError> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("flare.db");
    let key = [42; 32];
    let package = AgentPackage {
        bytes: "public package".into(),
        server_ref: "ref".into(),
    };
    let next = Binding {
        epoch: 7,
        ..BINDING
    };
    {
        let store = Store::open(&path, &key)?;
        let conn = store.conn();
        chat(conn, "group")?;
        assert!(propose(conn, "group", &BINDING, Some(&package))?);
        assert!(!transition(
            conn,
            "group",
            &BINDING,
            State::Open,
            State::Adding
        )?);
        assert!(attach_card(conn, "group", &BINDING, b"disclosed")?);
        assert!(replay(conn, "group", &BINDING, 7)?);
        assert!(!replay(conn, "group", &BINDING, 8)?);
        assert!(!transition(
            conn,
            "group",
            &BINDING,
            State::Open,
            State::Adding
        )?);
    }
    let store = Store::open(&path, &key)?;
    let conn = store.conn();
    let stored = get(conn, "group", &BINDING.agent_key)?.unwrap();
    assert_eq!(stored.binding, next);
    assert_eq!(stored.key_package.as_ref(), Some(&package));
    assert!(transition(
        conn,
        "group",
        &next,
        State::Open,
        State::Adding
    )?);
    assert!(!transition(
        conn,
        "group",
        &next,
        State::Open,
        State::Adding
    )?);
    assert!(!replay(conn, "group", &next, 8)?);
    assert!(transition(
        conn,
        "group",
        &next,
        State::Adding,
        State::Added
    )?);
    assert!(!propose(conn, "group", &next, None)?);
    assert!(
        get(conn, "group", &BINDING.agent_key)?
            .unwrap()
            .key_package
            .is_none()
    );
    Ok(())
}

#[test]
fn vote_survives_renewal_and_only_allows_active_agents() -> Result<(), StoreError> {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("flare.db"), &[42; 32])?;
    let conn = store.conn();
    chat(conn, "group")?;
    chat(conn, "other")?;
    let key = BINDING.agent_key;
    let voter = [7; 32];
    assert!(propose(conn, "group", &BINDING, None)?);
    assert!(attach_card(conn, "group", &BINDING, b"disclosed")?);
    assert!(answer(conn, "group", &key, &voter, false, 100, "b")?);
    assert!(!answer(conn, "group", &key, &voter, true, 99, "z")?);
    assert!(!answer(conn, "group", &key, &voter, true, 100, "a")?);
    assert!(answer(conn, "group", &key, &voter, true, 100, "c")?);
    assert!(!answer(conn, "group", &key, &voter, false, 100, "c")?);
    assert_eq!(next_answer_at(conn, "group", &key, &voter, 95)?, 101);
    assert_eq!(next_answer_at(conn, "other", &key, &voter, 95)?, 95);
    assert!(!allowed(conn, "group", &key, &voter)?);

    assert!(transition(
        conn,
        "group",
        &BINDING,
        State::Open,
        State::Refused
    )?);
    let renewed = Binding {
        expires_at: 900,
        package_digest: [8; 32],
        epoch: 8,
        ..BINDING
    };
    assert!(propose(conn, "group", &renewed, None)?);
    assert_eq!(answers(conn, "group", &key)?.get(&voter), Some(&true));
    assert_eq!(answers(conn, "other", &key)?.get(&voter), None);
    let agent = members::Member {
        identity: key,
        name: None,
        kind: members::MemberKind::Agent,
        admin: false,
    };
    let active = std::slice::from_ref(&agent);
    members::replace_all(conn, "group", &[], active, 1)?;
    assert!(allowed(conn, "group", &key, &voter)?);
    members::replace_all(conn, "group", active, &[], 2)?;
    assert!(!allowed(conn, "group", &key, &voter)?);
    Ok(())
}
