//! Q31 is a local send decision: only exact actively admitted foreign agents
//! can hold a person's traffic (ARCHITECTURE.md §6; docs/guidelines/envelopes.md E4).

use openmls::prelude::MlsGroup;

use crate::credential::Kind;
use crate::member_id;
use crate::mls;
use crate::session::{Failure, Session};
use crate::store::{agent_votes, chats::Chat};

/// Does not read the display-card cache. An agent's issuer comes from the
/// credential already accepted into this device's current MLS epoch.
fn unallowed<'a>(
    session: &'a Session,
    chat: &'a Chat,
    group: &'a MlsGroup,
) -> impl Iterator<Item = Result<[u8; 32], Failure>> + 'a {
    mls::members(group).filter_map(move |member| match member {
        Ok((_, leaf)) if leaf.kind == Kind::Agent && leaf.identity != session.identity => {
            match agent_votes::allowed(
                session.store.conn(),
                &chat.id,
                &leaf.subject_key,
                &session.identity,
            ) {
                Ok(true) => None,
                Ok(false) => Some(Ok(leaf.subject_key)),
                Err(error) => Some(Err(error.into())),
            }
        }
        Ok(_) => None,
        Err(error) => Some(Err(error.into())),
    })
}

pub(crate) fn held_in(session: &Session, chat: &Chat, group: &MlsGroup) -> Result<bool, Failure> {
    if session.agent.is_some() || chat.internal || chat.agents == 0 {
        return Ok(false);
    }
    Ok(unallowed(session, chat, group)
        .next()
        .transpose()?
        .is_some())
}

/// The bridge receives only stable opaque member ids to act on. No keys,
/// package refs, card bytes or routing information leave the native core.
pub(crate) fn waiting(session: &Session, chat: &Chat) -> Result<Vec<String>, Failure> {
    if session.agent.is_some() || chat.internal || chat.agents == 0 {
        return Ok(Vec::new());
    }
    let group = session
        .mls
        .load_group(&chat.mls_group_id)?
        .filter(MlsGroup::is_active)
        .ok_or(Failure::Mls)?;
    unallowed(session, chat, &group)
        .map(|subject| subject.map(|key| member_id(&key)))
        .collect()
}
