//! Keep every open seat's sealed bundle at the room's newest epoch, and
//! finish the room this device made once its agent is in it
//! (docs/guidelines/envelopes.md E9; docs/guidelines/agents.md A8, A9;
//! docs/guidelines/keys.md K13). Every device that holds a link (the
//! sponsor's devices and the agent) seals again after the room moves on; the
//! cell keeps the highest epoch and refuses a lower one, which the loser
//! ignores. Run at the end of each outbox turn, so a missed refresh heals on
//! the next one; so does the lifecycle's own turn (lifecycle.rs, A10).

use std::sync::Arc;

use openmls::prelude::MlsGroup;

use super::{Bundle, EngagementToken, link, open, seal};
use crate::agents::outcome::{AgentChatSetting, SetAgentSetting};
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::{b64url, new_id};
use crate::content::{Body, EngagementReady, Envelope};
use crate::engine::Core;
use crate::net::engagements::{self as cell, BundlePut};
use crate::session::{Failure, Net, Session};
use crate::store::agent_activity::visible_chat_id;
use crate::store::engagements::{self, Held, RequestState};
use crate::store::{agents, outbox};

struct Work {
    held: Held,
    chat_id: String,
    /// The epoch to seal at and its GroupInfo and tree, when the cell is behind.
    material: Option<(u64, Vec<u8>, Vec<u8>)>,
    /// The agent is in the room this device made: send its setting and link.
    announce: Option<Announce>,
}

struct Announce {
    agent_id: String,
    sponsor_room: String,
    reply_without_asking: bool,
    server: String,
}

impl Core {
    /// `true` when it queued messages for the outbox.
    pub(crate) async fn refresh_engagements(&self) -> Result<bool, Failure> {
        let (net, work) = self
            .with_session(|session| Ok((Arc::clone(&session.net), plan(session)?)))
            .await?;
        let mut queued = false;
        for item in work {
            if let Some((epoch, info, tree)) = &item.material
                && !self.reseal(&net, &item.held, *epoch, info, tree).await?
            {
                continue;
            }
            if let Some(announce) = &item.announce {
                queued |= self.announce_engagement(&item, announce).await?;
            }
        }
        // A10: close what is due, and withdraw the seats of closed rooms.
        queued |= self.settle_engagements(&net).await?;
        Ok(queued)
    }

    /// `false` when the seat is gone and nothing more is owed for it.
    async fn reseal(
        &self,
        net: &Net,
        held: &Held,
        epoch: u64,
        group_info: &[u8],
        tree: &[u8],
    ) -> Result<bool, Failure> {
        let lander = match &held.lander {
            Some(lander) => lander.clone(),
            None => match self.learn_lander(net, held).await? {
                Some(lander) => lander,
                None => return Ok(false),
            },
        };
        let bundle = Bundle {
            lander,
            group_info: group_info.to_vec(),
            tree: tree.to_vec(),
        };
        let sealed = seal(&held.key, &held.selector, &bundle).map_err(|_| Failure::State)?;
        let stored = cell::put_bundle(net, &held.selector, epoch, &sealed).await?;
        self.with_session(|session| {
            Ok(session.store.tx(|tx| match stored {
                BundlePut::Stored | BundlePut::Stale => {
                    engagements::set_bundle_epoch(tx, &held.mls_id, epoch)
                }
                BundlePut::Gone => engagements::seat_gone(tx, &held.mls_id),
            })?)
        })
        .await?;
        if stored == BundlePut::Gone {
            self.emit(crate::outcome::Event::EngagementsChanged);
        }
        Ok(stored != BundlePut::Gone)
    }

    /// A device that did not make the room learns the lander from the
    /// bundle, checked against the room's own `lander_digest` (E8).
    async fn learn_lander(&self, net: &Net, held: &Held) -> Result<Option<Vec<u8>>, Failure> {
        let token = EngagementToken {
            selector: held.selector.clone(),
            host: held.host.clone(),
            secret: held.secret,
        };
        let Some(sealed) = cell::fetch(&net.client, &token).await? else {
            self.with_session(|session| {
                Ok(session
                    .store
                    .tx(|tx| engagements::seat_gone(tx, &held.mls_id))?)
            })
            .await?;
            self.emit(crate::outcome::Event::EngagementsChanged);
            return Ok(None);
        };
        let Ok(bundle) = open(&held.key, &held.selector, &sealed.bundle) else {
            return Ok(None);
        };
        let digest = b64url(&super::lander_digest(&bundle.lander));
        self.with_session(|session| {
            let room = engagements::room(session.store.conn(), &held.mls_id)?;
            if room.is_none_or(|room| room.lander_digest != digest) {
                return Ok(None);
            }
            session
                .store
                .tx(|tx| engagements::set_lander(tx, &held.mls_id, &bundle.lander))?;
            Ok(Some(bundle.lander))
        })
        .await
    }

    /// The agent's setting for the room first, then the link (A9).
    async fn announce_engagement(&self, item: &Work, announce: &Announce) -> Result<bool, Failure> {
        let setting = AgentChatSetting {
            send_without_asking: announce.reply_without_asking,
            without_asking_until: None,
            mentions_only: false,
        };
        if self
            .set_agent_setting(&announce.agent_id, &item.chat_id, setting)
            .await
            != SetAgentSetting::Sent
        {
            return Ok(false);
        }
        let held = &item.held;
        let request_id = held.request_id.clone().ok_or(Failure::State)?;
        let token = EngagementToken {
            selector: held.selector.clone(),
            host: held.host.clone(),
            secret: held.secret,
        };
        let wire = Envelope::new(
            new_id(),
            unix_millis(),
            Body::EngagementReady(EngagementReady {
                request_id: request_id.clone(),
                room: b64url(&held.mls_id),
                link: link(&announce.server, &token, &held.key),
            }),
        );
        self.with_session(|session| {
            Ok(session.store.tx(|tx| {
                outbox::queue_control(tx, &announce.sponsor_room, &wire, unix_seconds())?;
                engagements::settle_request(
                    tx,
                    &request_id,
                    &[RequestState::Pending, RequestState::Confirmed],
                    RequestState::Ready,
                    None,
                )?;
                engagements::announced(tx, &held.mls_id)
            })?)
        })
        .await?;
        self.emit(crate::outcome::Event::NeedsYouChanged);
        Ok(true)
    }
}

fn plan(session: &mut Session) -> Result<Vec<Work>, Failure> {
    let conn = session.store.conn();
    let mut work = Vec::new();
    for held in engagements::open_seats(conn)? {
        let chat_id = match held.room_chat_id.clone() {
            Some(chat_id) => Some(chat_id),
            None => visible_chat_id(conn, &held.mls_id)?,
        };
        let Some(chat_id) = chat_id else {
            continue;
        };
        let Some(group) = session
            .mls
            .load_group(&held.mls_id)?
            .filter(MlsGroup::is_active)
        else {
            continue;
        };
        let epoch = group.epoch().as_u64();
        let material = if held.bundle_epoch.is_none_or(|stored| stored < epoch) {
            let (info, tree) = session.mls.join_material(&group)?;
            Some((epoch, info, tree))
        } else {
            None
        };
        let announce = if held.announce {
            announcement(session, &held, &group)?
        } else {
            None
        };
        if material.is_some() || announce.is_some() {
            work.push(Work {
                held,
                chat_id,
                material,
                announce,
            });
        }
    }
    Ok(work)
}

fn announcement(
    session: &Session,
    held: &Held,
    group: &MlsGroup,
) -> Result<Option<Announce>, Failure> {
    let conn = session.store.conn();
    let Some(request) = held
        .request_id
        .as_deref()
        .map(|id| engagements::request(conn, id))
        .transpose()?
        .flatten()
    else {
        return Ok(None);
    };
    let Some(agent) = agents::by_id(conn, &request.agent_id)? else {
        return Ok(None);
    };
    if !group
        .members()
        .any(|member| member.signature_key.as_slice() == agent.key.as_slice())
    {
        return Ok(None);
    }
    let account = session.account()?;
    Ok(Some(Announce {
        agent_id: agent.id,
        sponsor_room: request.chat_id,
        reply_without_asking: request.body.reply_without_asking,
        server: account.server.unwrap_or(account.cell_host),
    }))
}
