//! Draw proposal and admission/removal audit lines, without using the
//! display cache as membership authority (ARCHITECTURE.md §6; wireframes 4.4–4.8;
//! docs/guidelines/agents.md A10).

use openmls::prelude::MlsGroup;

use crate::agent_card::{self, AgentCard};
use crate::mls;
use crate::store::{
    StoreError,
    members::{Member, MemberKind},
    messages::{AgentLine, System},
};

fn line(card: &AgentCard) -> Result<AgentLine, StoreError> {
    Ok(AgentLine {
        key: card.agent_key().map_err(|_| StoreError::Db)?,
        label: card.shown_label(),
    })
}

pub(crate) fn proposed(card: &AgentCard, by: [u8; 32]) -> Result<System, StoreError> {
    Ok(System::AgentProposed {
        by,
        agent: line(card)?,
        until: i64::try_from(card.expires_at).map_err(|_| StoreError::Db)?,
    })
}

/// How agents that left the tree are told: one line each, all in the line
/// that set agents to Forbid, or all in the line that closed an engagement
/// room (agents.md A10), which is said even when no agent was left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Removal {
    Each,
    Forbid,
    Close,
}

pub(crate) fn membership_lines(
    group: &MlsGroup,
    previous: &[Member],
    current: &[Member],
    by: [u8; 32],
    removal: Removal,
) -> Result<Vec<System>, StoreError> {
    let agent_members = |member: &&Member| member.kind == MemberKind::Agent;
    let mut lines = Vec::new();
    for member in current.iter().filter(agent_members) {
        if previous
            .binary_search_by_key(&member.identity, |row| row.identity)
            .is_ok()
        {
            continue;
        }
        let bytes = mls::card_bytes(group.extensions(), &member.identity)
            .map_err(|_| StoreError::Db)?
            .ok_or(StoreError::Db)?;
        let card = agent_card::verify(bytes).map_err(|_| StoreError::Db)?;
        lines.push(System::AgentAdded {
            by,
            agent: line(&card)?,
            until: i64::try_from(card.expires_at).map_err(|_| StoreError::Db)?,
        });
    }
    let mut left = Vec::new();
    for member in previous.iter().filter(agent_members) {
        if current
            .binary_search_by_key(&member.identity, |row| row.identity)
            .is_ok()
        {
            continue;
        }
        let agent = AgentLine {
            key: member.identity,
            label: member.name.as_deref().unwrap_or("Agent").to_owned(),
        };
        if removal == Removal::Each {
            lines.push(System::AgentRemoved { by, agent });
        } else {
            left.push(agent);
        }
    }
    match removal {
        Removal::Each => {}
        Removal::Forbid if left.is_empty() => {}
        Removal::Forbid => lines.push(System::AgentsForbidden { by, removed: left }),
        Removal::Close => lines.push(System::EngagementClosed { agents: left }),
    }
    Ok(lines)
}
