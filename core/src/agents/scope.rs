//! The one answer to "may this agent be in this room?": the sponsor room
//! it was made for, a room its card names, or the engagement room whose
//! grant admits it (ARCHITECTURE.md §6; docs/guidelines/agents.md A3, A8,
//! A10; docs/guidelines/envelopes.md E4). Every admission check asks here.

use openmls::prelude::MlsGroup;

use crate::agent_card::{self, AgentCard, Role};
use crate::clock::unix_seconds;
use crate::codec::{b64url, unb64url};
use crate::engagement::{Grant, verify_grant};
use crate::mls::{EngagementState, GroupState, MlsError, card_bytes, group_state};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Admit {
    /// The sponsor room, or a room the card names: the card's roles.
    Card,
    /// The room's grant: only its roles, which are within the card's.
    Grant(Grant),
    No,
}

/// `room` is the authenticated state of the MLS group `mls_id`; a direct
/// chat has none. The card has already been bound to its agent leaf.
pub(crate) fn admits(card: &AgentCard, room: Option<&GroupState>, mls_id: &[u8]) -> Admit {
    if let Some(expected) = room.and_then(|room| room.agent_chat.as_deref()) {
        return if card.agent_key == expected {
            Admit::Card
        } else {
            Admit::No
        };
    }
    admits_remembered(card, room.and_then(|room| room.engagement.as_ref()), mls_id)
}

/// The same rule where the group is not at hand: `engagement` is what this
/// device remembers of the room's authenticated state (store/engagements.rs),
/// `None` for a room without one. Never for a sponsor room.
pub(crate) fn admits_remembered(
    card: &AgentCard,
    engagement: Option<&EngagementState>,
    mls_id: &[u8],
) -> Admit {
    if card.chats.contains(&b64url(mls_id)) {
        return Admit::Card;
    }
    engagement
        .and_then(|engagement| granted(card, engagement, mls_id, unix_seconds()))
        .map_or(Admit::No, Admit::Grant)
}

/// Whether the agent `agent`, a member of `group`, may act in `role` there:
/// its installed card allows it and, in an engagement room, so does the grant.
pub(crate) fn room_allows(
    group: &MlsGroup,
    agent: &[u8; 32],
    role: Role,
) -> Result<bool, MlsError> {
    let Some(card) =
        card_bytes(group.extensions(), agent)?.and_then(|bytes| agent_card::verify(bytes).ok())
    else {
        return Ok(false);
    };
    let state = group_state(group);
    Ok(card.allows(role)
        && match admits(&card, state.as_ref(), group.group_id().as_slice()) {
            Admit::Card => true,
            Admit::Grant(grant) => grant.roles.contains(&role),
            Admit::No => false,
        })
}

/// A8: the sponsor signed it for this agent and this room, within the
/// card's roles, and it is neither past `closes_at` nor closed (A10).
fn granted(
    card: &AgentCard,
    engagement: &EngagementState,
    mls_id: &[u8],
    now: u64,
) -> Option<Grant> {
    if engagement.closed {
        return None;
    }
    let (grant, _) = verify_grant(&unb64url(&engagement.grant)?).ok()?;
    let fits = grant.agent_key == card.agent_key
        && grant.sponsor == card.sponsor
        && grant.group_id().as_deref() == Some(mls_id)
        && grant.roles.iter().all(|role| card.allows(*role))
        && grant.check_open(now).is_ok();
    fits.then_some(grant)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use ed25519_dalek::SigningKey;

    use super::*;
    use crate::agent_card::{AiLine, Role};
    use crate::engagement::sign_grant;

    const ROOM: &[u8] = b"engagement room";

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn public(seed: u8) -> String {
        b64url(key(seed).verifying_key().as_bytes())
    }

    fn card(chats: Vec<String>) -> AgentCard {
        AgentCard {
            v: 1,
            agent_key: public(2),
            sponsor: public(1),
            label: "Deploybot".into(),
            host: "jordan-mbp".into(),
            ai: AiLine {
                name: "Claude".into(),
                vendor: "Anthropic".into(),
                proven_url: None,
            },
            roles: vec![Role::Read, Role::Send, Role::React],
            chats,
            expires_at: unix_seconds() + 3600,
        }
    }

    fn grant() -> Grant {
        Grant {
            v: 1,
            agent_key: public(2),
            sponsor: public(1),
            group: b64url(ROOM),
            roles: vec![Role::Read, Role::Send],
            closes_at: unix_seconds() + 3600,
        }
    }

    fn room(signer: u8, grant: &Grant, closed: bool) -> GroupState {
        let mut state = GroupState::new("Kitchen", &[1; 32], 2);
        state.engagement = Some(EngagementState {
            grant: b64url(&sign_grant(&key(signer), grant).unwrap()),
            seat: b64url(&[3; 32]),
            lander_digest: b64url(&[4; 32]),
            closed,
        });
        state
    }

    #[test]
    fn a_card_admits_the_rooms_it_names() {
        let state = GroupState::new("Team", &[1; 32], 3);
        let card = card(vec![b64url(ROOM)]);
        assert_eq!(admits(&card, Some(&state), ROOM), Admit::Card);
        assert_eq!(admits(&card, None, ROOM), Admit::Card);
    }

    #[test]
    fn a_grant_admits_its_agent_to_its_room_with_its_roles() {
        let grant = grant();
        let state = room(1, &grant, false);
        assert_eq!(
            admits(&card(Vec::new()), Some(&state), ROOM),
            Admit::Grant(grant)
        );
    }

    #[test]
    fn a_grant_admits_nothing_else() {
        let card = card(Vec::new());
        let refused = |grant: Grant| {
            let state = room(1, &grant, false);
            admits(&card, Some(&state), ROOM)
        };
        let another_room = Grant {
            group: b64url(b"another room"),
            ..grant()
        };
        assert_eq!(refused(another_room), Admit::No);
        let another_agent = Grant {
            agent_key: public(5),
            ..grant()
        };
        assert_eq!(refused(another_agent), Admit::No);
        let wider = Grant {
            roles: vec![Role::Read, Role::Ask],
            ..grant()
        };
        assert_eq!(refused(wider), Admit::No);
        let expired = Grant {
            closes_at: unix_seconds(),
            ..grant()
        };
        assert_eq!(refused(expired), Admit::No);

        // Another sponsor signed a grant naming themselves.
        let another_sponsor = Grant {
            sponsor: public(6),
            ..grant()
        };
        let state = room(6, &another_sponsor, false);
        assert_eq!(admits(&card, Some(&state), ROOM), Admit::No);

        let closed = room(1, &grant(), true);
        assert_eq!(admits(&card, Some(&closed), ROOM), Admit::No);
    }

    #[test]
    fn no_card_scope_and_no_grant_admits_nothing() {
        let state = GroupState::new("Team", &[1; 32], 3);
        let card = card(vec![b64url(b"elsewhere")]);
        assert_eq!(admits(&card, Some(&state), ROOM), Admit::No);
        assert_eq!(admits(&card, None, ROOM), Admit::No);
    }
}
