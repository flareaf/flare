//! Opening an engagement link: the bundle fetched with the link's token and
//! opened with its key, the lander checked against the room it seals, and
//! the sponsor's key against the key log (docs/guidelines/envelopes.md
//! E7–E9; docs/guidelines/agents.md A8; docs/guidelines/keys.md K6, K13;
//! docs/guidelines/app.md F2). With no account yet the token alone reads
//! the bundle, and the sponsor's name stays what the link says. The bridge
//! keeps the link's text behind its own handle, as for a contact's invite;
//! nothing here hands back the secret or the key.

use std::sync::Arc;

use super::outcome::{EngagementPreview, OpenEngagement};
use super::{Bundle, EngagementToken, Lander, lander_digest, open, verify_grant, verify_lander};
use crate::agents::outcome::AiLine;
use crate::clock::unix_seconds;
use crate::codec::{b64url, unb64url};
use crate::engine::{Core, Loaded};
use crate::invite::{self, Code};
use crate::mls::{EngagementRoom, Mls};
use crate::net::engagements as cell;
use crate::net::{Client, NetError};
use crate::session::{Failure, Net};
use crate::store::contacts::handles;

/// A link's bundle, opened and checked whole.
pub(crate) struct Opened {
    pub bundle: Bundle,
    /// Cleaned per T1 and T2.
    pub lander: Lander,
    pub sponsor: [u8; 32],
    pub agent: [u8; 32],
    /// The one account that may accept, if the sponsor named one.
    pub recipient: Option<[u8; 32]>,
    pub room: EngagementRoom,
    /// The grant's `closes_at` (A8): the room closes then.
    pub closes_at: u64,
}

/// Why an opened bundle is not shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// Closed or past its time: the link is spent either way.
    Gone,
    /// The seal, a signature or the room does not check.
    Invalid,
}

/// The account a link is opened from: a person's, published.
pub(super) struct Holder {
    pub net: Arc<Net>,
    pub identity: [u8; 32],
}

impl Core {
    /// What an `/e` link offers, checked before anything is shown (E8).
    /// Needs no account.
    pub async fn open_engagement(&self, code: &str) -> OpenEngagement {
        let Code::Engagement { token, key } = invite::read(code) else {
            return OpenEngagement::Invalid;
        };
        match self.preview(&token, &key).await {
            Ok(outcome) => outcome,
            Err(Failure::Net(NetError::Unreachable)) => OpenEngagement::Unreachable,
            Err(_) => OpenEngagement::Failed,
        }
    }

    async fn preview(
        &self,
        token: &EngagementToken,
        key: &[u8; 32],
    ) -> Result<OpenEngagement, Failure> {
        let holder = self.holder().await;
        let client = self.bearer_client(holder.as_ref())?;
        let Some(sealed) = cell::fetch(&client, token).await? else {
            return Ok(OpenEngagement::Gone);
        };
        let opened = match checked(token, key, &sealed.bundle, unix_seconds()) {
            Ok(opened) => opened,
            Err(Refused::Gone) => return Ok(OpenEngagement::Gone),
            Err(Refused::Invalid) => return Ok(OpenEngagement::Invalid),
        };
        let (sponsor_verified, handle, recipient_is_me) = match &holder {
            None => (false, None, opened.recipient.map(|_| false)),
            Some(holder) => {
                // E8: a proof that does not check leaves the name unverified.
                let verified = crate::handles::account::verified(self, &holder.net, opened.sponsor)
                    .await
                    .unwrap_or(false);
                let handle = self
                    .with_session(|session| {
                        Ok(handles::by_identity(session.store.conn(), &opened.sponsor)?
                            .filter(|contact| contact.binding.is_some())
                            .and_then(|contact| contact.handle))
                    })
                    .await?;
                let mine = opened.recipient.map(|key| key == holder.identity);
                (verified, handle, mine)
            }
        };
        let lander = opened.lander;
        Ok(OpenEngagement::Ready {
            preview: Box::new(EngagementPreview {
                sponsor_name: lander.sponsor_name,
                sponsor_verified,
                handle,
                agent_label: lander.agent_label,
                ai: AiLine {
                    name: lander.ai.name,
                    vendor: lander.ai.vendor,
                },
                title: lander.title,
                purpose: lander.purpose,
                opener: lander.opener,
                opener_format: lander.opener_format,
                expires_at: lander.expires_at,
                recipient_is_me,
            }),
        })
    }

    /// This device's account when it is a person's, published, and may
    /// take a seat; `None` before any account exists.
    pub(super) async fn holder(&self) -> Option<Holder> {
        let (guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_ref()) else {
            return None;
        };
        (session.agent.is_none() && session.net.registered()).then(|| Holder {
            net: Arc::clone(&session.net),
            identity: session.identity,
        })
    }

    /// A client for the link's bearer calls: through the account's cell, or
    /// the configured one before an account exists. Either forwards the
    /// call by the token's host.
    pub(super) fn bearer_client(&self, holder: Option<&Holder>) -> Result<Client, Failure> {
        let cell = holder.map_or_else(
            || self.inner.settings.cell.clone(),
            |holder| holder.net.client.cell().clone(),
        );
        Ok(Client::new(cell)?)
    }
}

/// Opens what the cell served for `token` and checks it whole before
/// anything is shown: the seal, the lander's signature, the room's GroupInfo
/// and tree, that the room's own state names this lander, this seat and the
/// lander's agent under the same sponsor, and that the room holds only that
/// sponsor's devices and that agent. Then whether it is still open at `now`.
pub(crate) fn checked(
    token: &EngagementToken,
    key: &[u8; 32],
    sealed: &[u8],
    now: u64,
) -> Result<Opened, Refused> {
    let bundle = open(key, &token.selector, sealed).map_err(|_| Refused::Invalid)?;
    let (lander, sponsor) = verify_lander(&bundle.lander).map_err(|_| Refused::Invalid)?;
    let agent = lander.agent_key().map_err(|_| Refused::Invalid)?;
    let recipient = lander.recipient_key().map_err(|_| Refused::Invalid)?;
    let room =
        Mls::engagement_room(&bundle.group_info, &bundle.tree).map_err(|_| Refused::Invalid)?;
    let engagement = &room.engagement;
    let grant = unb64url(&engagement.grant).ok_or(Refused::Invalid)?;
    let (grant, granted_by) = verify_grant(&grant).map_err(|_| Refused::Invalid)?;
    let names = engagement.lander_digest == b64url(&lander_digest(&bundle.lander))
        && engagement.seat == b64url(&token.seat())
        && granted_by == sponsor
        && grant.agent_key() == Ok(agent)
        && grant.group_id().as_deref() == Some(room.id.as_slice())
        && !room.people.is_empty()
        && room.people.iter().all(|person| *person == sponsor)
        && room.agents.iter().all(|key| *key == agent);
    if !names {
        return Err(Refused::Invalid);
    }
    if engagement.closed || grant.check_open(now).is_err() || lander.expires_at <= now {
        return Err(Refused::Gone);
    }
    Ok(Opened {
        bundle,
        lander,
        sponsor,
        agent,
        recipient,
        closes_at: grant.closes_at,
        room,
    })
}
