//! Call authority is the live MLS tree, not cached presentation membership
//! or a reusable leaf slot (envelopes.md E4; app.md F2–F4).

use openmls::prelude::MlsGroup;

use super::wire::Subject;
use crate::credential::Kind;
use crate::mls;
use crate::outcome::ChatKind;
use crate::session::{Failure, Session};
use crate::store::chats::{self, Chat, ChatState};

pub(super) struct Direct<'a> {
    group: &'a MlsGroup,
    own: Subject,
    me: Subject,
    peer: Subject,
}

impl<'a> Direct<'a> {
    pub fn inspect(session: &Session, chat: &Chat, group: &'a MlsGroup) -> Result<Self, Failure> {
        let me = session.identity;
        let own = session.net.subject_key();
        let peer: Subject = chat
            .peer_identity
            .as_deref()
            .and_then(|raw| raw.try_into().ok())
            .filter(|peer| *peer != me)
            .ok_or(Failure::Policy)?;
        if session.agent.is_some()
            || !session.net.registered()
            || chat.internal
            || chat.kind != ChatKind::Person
            || chat.state != ChatState::Active
            || chat.group_id.is_none()
            || !group.is_active()
            || crate::store::contacts::requests::reject(session.store.conn(), &peer)?
        {
            return Err(Failure::Policy);
        }
        let node = group.own_leaf_node().ok_or(Failure::Policy)?;
        let active = mls::admitted_leaf(node.credential(), node.signature_key().as_slice())?;
        if active.kind != Kind::Device || active.identity != me || active.subject_key != own {
            return Err(Failure::Policy);
        }
        let mut sees_peer = false;
        for leaf in mls::members(group) {
            let (_, leaf) = leaf?;
            if leaf.kind != Kind::Device || (leaf.identity != me && leaf.identity != peer) {
                return Err(Failure::Policy);
            }
            sees_peer |= leaf.identity == peer;
        }
        if !sees_peer {
            return Err(Failure::Policy);
        }
        Ok(Self {
            group,
            own,
            me,
            peer,
        })
    }

    pub fn current_sender(&self, identity: Subject, subject: Subject, kind: Kind) -> Option<bool> {
        if kind != Kind::Device
            || (identity != self.me && identity != self.peer)
            || !self.admits(identity, subject)
        {
            return None;
        }
        Some(identity == self.me)
    }

    pub fn admits_peer(&self, subject: Subject) -> bool {
        self.admits(self.peer, subject)
    }

    pub fn admits_own(&self, subject: Subject) -> bool {
        self.admits(self.me, subject)
    }

    pub fn own(&self) -> Subject {
        self.own
    }

    fn admits(&self, identity: Subject, subject: Subject) -> bool {
        self.group
            .members()
            .find(|leaf| leaf.signature_key == subject.as_slice())
            .and_then(|leaf| mls::admitted_leaf(&leaf.credential, &leaf.signature_key).ok())
            .is_some_and(|leaf| leaf.kind == Kind::Device && leaf.identity == identity)
    }
}

pub(super) fn own_chat(session: &Session, chat_id: &str) -> Result<Option<Chat>, Failure> {
    Ok(chats::by_id(session.store.conn(), chat_id)?)
}

pub(super) fn group_for(session: &Session, chat: &Chat) -> Result<MlsGroup, Failure> {
    session
        .mls
        .load_group(&chat.mls_group_id)?
        .ok_or(Failure::Policy)
}

pub(super) fn validate(
    session: &Session,
    chat_id: &str,
    peer: Option<Subject>,
) -> Result<(), Failure> {
    let chat = own_chat(session, chat_id)?.ok_or(Failure::Policy)?;
    let group = group_for(session, &chat)?;
    let direct = Direct::inspect(session, &chat, &group)?;
    if peer.is_some_and(|peer| !direct.admits_peer(peer)) {
        return Err(Failure::Policy);
    }
    Ok(())
}
