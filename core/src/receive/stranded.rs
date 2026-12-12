//! A Welcome for a direct chat whose peer leaf is gone: only an own sibling
//! or the chat's peer, through a grant this device saved, may introduce its
//! new authenticated tree (docs/guidelines/envelopes.md E2, E4).

use openmls::prelude::StagedWelcome;

use crate::codec::sha256;
use crate::credential::Kind;
use crate::mls;
use crate::session::{Failure, Session};
use crate::store::{chats::Chat, contacts};
use crate::tokens::ContactToken;

/// The Welcome names exactly this device, its sender is a device leaf, and it
/// is our own identity or (for a fresh Welcome) the chat's peer whose current
/// contact grant this device holds. A projected roster is never proof.
pub(super) fn accepts_stranded_welcome(
    session: &Session,
    chat: &Chat,
    staged: &StagedWelcome,
    reusable: bool,
) -> Result<bool, Failure> {
    let signer = staged.welcome_sender().map_err(|_| Failure::Mls)?;
    let leaf = mls::check_leaf(signer.credential(), signer.signature_key().as_slice())?;
    if !exact_welcome_recipient(session, staged) || leaf.kind != Kind::Device {
        return Ok(false);
    }
    if leaf.identity == session.identity {
        return Ok(true);
    }
    Ok(!reusable
        && chat.peer_identity.as_deref() == Some(leaf.identity.as_slice())
        && saved_grant_digest(session, &leaf.identity)?.is_some())
}

fn exact_welcome_recipient(session: &Session, staged: &StagedWelcome) -> bool {
    staged
        .own_leaf_node()
        .is_some_and(|own| own.signature_key().as_slice() == session.net.subject_key())
}

/// The digest of the peer's saved contact grant, if it is usable now: not our
/// own identity, parsable, at our home cell and not awaiting its reach check.
fn saved_grant_digest(session: &Session, peer: &[u8; 32]) -> Result<Option<[u8; 32]>, Failure> {
    if peer == &session.identity {
        return Ok(None);
    }
    let Some((text, checking)) = contacts::saved_grant(session.store.conn(), peer)? else {
        return Ok(None);
    };
    if checking {
        return Ok(None);
    }
    let account = session.account()?;
    let usable = ContactToken::parse(&text)
        .is_some_and(|token| crate::invites::token_at_home(&account, &token));
    Ok(usable.then(|| sha256(text.as_bytes())))
}
