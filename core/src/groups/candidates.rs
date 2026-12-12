//! Presentation facts before an add or settings change: verification,
//! shared history, and the active roster (ARCHITECTURE.md §4; wireframes
//! 4.2, 4.4, 11.2; docs/guidelines/envelopes.md E3, E8; docs/guidelines/text.md T1;
//! docs/guidelines/agents.md A8).

use std::collections::HashSet;

use rusqlite::Connection;

use super::{claim::label, group_chat, load_group};
use crate::codec::unb64url;
use crate::contacts::member_id;
use crate::engagement::verify_grant;
use crate::engine::Core;
use crate::mls::{GroupState, group_state};
use crate::outcome::{
    Candidate, Candidates, GroupInfo, GroupInfoResult, GroupMember, MemberKindOut, MyPermissions,
    Verification,
};
use crate::session::{Failure, Session};
use crate::store::members::{Member, MemberKind};
use crate::store::{StoreError, chats, contacts, engagements, members};
use crate::verify::verification;

impl Core {
    /// Only listed, unblocked contacts, with devices and reach tokens hidden.
    pub async fn group_candidates(&self, chat_id: Option<&str>) -> Candidates {
        self.with_session(|session| candidates(session, chat_id))
            .await
            .unwrap_or(Candidates::Failed)
    }

    pub async fn group_info(&self, chat_id: &str) -> GroupInfoResult {
        self.with_session(|session| info(session, chat_id))
            .await
            .unwrap_or(GroupInfoResult::Failed)
    }
}

fn candidates(session: &Session, chat_id: Option<&str>) -> Result<Candidates, Failure> {
    let conn = session.store.conn();
    let present: HashSet<_> = match chat_id {
        Some(chat_id) => {
            let Some(chat) = group_chat(conn, chat_id)? else {
                return Ok(Candidates::NotFound);
            };
            if chat.state == chats::ChatState::Removed {
                return Ok(Candidates::NotFound);
            }
            members::list(conn, chat_id)?
                .into_iter()
                .map(|member| member.identity)
                .collect()
        }
        None => HashSet::new(),
    };
    let mut history = contacts::SharedHistory::prepare(conn)?;
    let mut candidates = Vec::new();
    for row in contacts::rows(conn)?.into_iter().filter(|row| !row.blocked) {
        let facts = history.read(&row.identity, row.chat_id.as_deref())?;
        candidates.push(Candidate {
            verification: verification(&row),
            contact_id: row.id,
            name: row.name,
            reachable: row.reach.is_some(),
            talked_since: facts.talked_since,
            groups_in_common: facts.groups_in_common,
            member: present.contains(&row.identity),
        });
    }
    Ok(Candidates::Ok { candidates })
}

fn info(session: &Session, chat_id: &str) -> Result<GroupInfoResult, Failure> {
    let conn = session.store.conn();
    let Some(chat) = group_chat(conn, chat_id)? else {
        return Ok(GroupInfoResult::NotFound);
    };
    let group = load_group(session, &chat)?;
    let state = group_state(&group).ok_or(Failure::Mls)?;
    let roster = members::list(conn, chat_id)?;
    let can_act = chat.state == chats::ChatState::Active && group.is_active();
    let me = if can_act {
        permissions(&state, &session.identity)
    } else {
        MyPermissions::default()
    };
    // An engagement room's sponsor: whose grant the room's own state holds.
    let sponsor = state
        .engagement
        .as_ref()
        .and_then(|engagement| verify_grant(&unb64url(&engagement.grant)?).ok())
        .map(|(_, sponsor)| sponsor);
    let mut members = Vec::with_capacity(roster.len());
    for member in roster {
        let id = member_id(&member.identity);
        let is_me = member.identity == session.identity;
        let kind = match member.kind {
            MemberKind::Person => MemberKindOut::Person,
            MemberKind::Agent => MemberKindOut::Agent,
        };
        let mut verification = if !is_me && member.kind == MemberKind::Person {
            member_verification(conn, &member.identity)?
        } else {
            None
        };
        // Not a contact: the link named them, and the key log may vouch.
        let by_link = !is_me && verification.is_none() && sponsor == Some(member.identity);
        if by_link && engagements::sponsor_verified(conn, &chat.mls_group_id)? {
            verification = Some(Verification::Automatic);
        }
        members.push(GroupMember {
            id,
            name: member.name,
            kind,
            admin: member.admin,
            me: is_me,
            verification,
            sponsor: by_link,
        });
    }
    members.sort_by(|a, b| {
        b.me.cmp(&a.me)
            .then(a.name.cmp(&b.name))
            .then(a.id.cmp(&b.id))
    });
    Ok(GroupInfoResult::Ok {
        info: GroupInfo {
            chat_id: chat.id,
            name: chat.name.unwrap_or_default(),
            group_photo: state.photo,
            people: chat.people,
            agents: chat.agents,
            sensitive: state.sensitive,
            agent_policy: state.agents,
            add_members: state.add_members,
            change_settings: state.change_settings,
            send_messages: state.send_messages,
            agents_answer_people_only: state.agents_answer_people_only,
            members,
            me,
        },
    })
}

fn permissions(state: &GroupState, me: &[u8; 32]) -> MyPermissions {
    MyPermissions {
        admin: state.is_admin(me),
        can_add: state.may_add(me),
        can_change_settings: state.may_change_settings(me),
        can_send: state.may_post(me),
        can_manage_permissions: state.may_manage_permissions(me),
    }
}

pub(super) fn member_verification(
    conn: &Connection,
    identity: &[u8; 32],
) -> Result<Option<Verification>, StoreError> {
    Ok(contacts::row_by_identity(conn, identity)?
        .filter(|row| !row.blocked)
        .as_ref()
        .map(verification))
}

pub(super) fn unverified_members(
    conn: &Connection,
    roster: &[Member],
    me: &[u8; 32],
) -> Result<Vec<String>, StoreError> {
    let mut names = Vec::new();
    for member in roster {
        if member.kind == MemberKind::Person
            && &member.identity != me
            && member_verification(conn, &member.identity)? != Some(Verification::Verified)
        {
            names.push(label(member.name.as_deref()));
        }
    }
    Ok(names)
}
