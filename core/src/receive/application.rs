//! Apply decrypted application content (docs/guidelines/delivery.md D2;
//! docs/guidelines/envelopes.md E1, E4, E6; docs/guidelines/text.md T1–T3, T5;
//! docs/guidelines/agents.md A8, A10).

mod profile;
mod text_message;

use openmls::prelude::MlsGroup;

use super::{Author, Effects};
use crate::agent_account::renewal::{self, Renewal};
use crate::agent_card::Role;
use crate::agents::host::hold as host_hold;
use crate::agents::scope::room_allows;
use crate::agents::{activity, asks, conversation_consent, held, offers, timeline};
use crate::clock::unix_millis;
use crate::content::{Body, Envelope};
use crate::credential::Kind;
use crate::groups::apply::{reach_counts, system_events};
use crate::groups::legacy;
use crate::outcome::Event;
use crate::session::{Failure, Session};
use crate::store::account;
use crate::store::chats::Chat;
use crate::store::messages::State;

pub(super) fn apply(
    session: &mut Session,
    chat: Chat,
    group: &MlsGroup,
    seq: u64,
    envelope: Envelope,
    Author {
        sender,
        subject_key,
        may_post,
        kind,
        epoch,
    }: Author,
    effects: &mut Effects,
) -> Result<Vec<Event>, Failure> {
    let current_epoch = epoch == group.epoch().as_u64();
    let host = session.agent.as_ref();
    let person = host.is_none();
    let peer = person && kind == Kind::Device && reach_counts(&chat, &sender);
    let me = session.me();
    let can_read = host.is_none_or(|host| host.can_read(&chat));
    let mut outgoing = false;
    let events = match envelope.body {
        Body::Text {
            body,
            reply_to,
            mentions,
            forwarded,
        } if can_read && may_post => {
            let incoming = text_message::Incoming {
                sender,
                kind,
                id: envelope.id,
                at: envelope.sent_at,
                body,
                reply_to,
                mentions,
                forwarded,
                text_format: envelope.text_format,
                #[cfg(feature = "private-link-previews")]
                link_preview: (envelope.link_preview, effects.media),
            };
            return text_message::receive(session, chat, seq, incoming);
        }
        Body::ContactCard {
            name,
            contact_token,
        } if can_read && may_post && kind == Kind::Device => {
            return crate::cards::receive(
                session,
                chat,
                seq,
                crate::cards::Incoming {
                    sender,
                    id: envelope.id,
                    at: envelope.sent_at,
                    name,
                    contact_token,
                },
            );
        }
        Body::Reaction {
            target,
            emoji,
            remove,
        } if can_read
            && (kind == Kind::Device
                || current_epoch && room_allows(group, &subject_key, Role::React)?) =>
        {
            return crate::messages::receive_reaction(
                session,
                &chat,
                &sender,
                seq,
                crate::messages::IncomingReaction {
                    target: &target,
                    emoji: &emoji,
                    remove,
                    at: envelope.sent_at,
                    id: &envelope.id,
                },
            );
        }
        body @ (Body::Edit { .. } | Body::Retract { .. }) if can_read && kind == Kind::Device => {
            effects.edited_message = matches!(&body, Body::Edit { .. });
            return crate::messages::receive_mutation(
                session,
                &chat,
                &sender,
                seq,
                Envelope { body, ..envelope },
                may_post,
            );
        }
        Body::Pin { .. } if person && may_post && kind == Kind::Device => {
            return crate::messages::receive_pin(session, &chat, &sender, seq, envelope);
        }
        Body::Receipt { read_through } if can_read && kind == Kind::Device => {
            return crate::messages::receipts::receive(
                session,
                &chat,
                seq,
                &sender,
                &read_through,
                envelope.sent_at,
            );
        }
        body @ Body::Timer { .. } if kind == Kind::Device && can_read && current_epoch => {
            return crate::messages::timer::receive(
                session,
                &chat,
                group,
                &sender,
                seq,
                Envelope { body, ..envelope },
            );
        }
        // Profile and reach are authenticated housekeeping, not posts.
        Body::Profile(value) if kind == Kind::Device => {
            let (events, queued) = profile::receive(
                session,
                chat,
                seq,
                &sender,
                &envelope.id,
                envelope.sent_at,
                value,
            )?;
            outgoing = queued;
            Ok(events)
        }
        Body::Reach {
            contact_token,
            generation,
        } => {
            let (events, queued) = profile::receive_reach(
                session,
                &chat,
                peer.then_some(&sender),
                seq,
                &contact_token,
                generation,
            )?;
            outgoing = queued;
            Ok(events)
        }
        Body::DeliveryRef { member_ref, pair } if peer && current_epoch => {
            let recorded = legacy::accept_offer(
                session,
                &chat,
                &subject_key,
                &member_ref,
                pair.as_deref(),
                seq,
            )?;
            effects.upgrade = recorded;
            effects.queued |= recorded;
            return Ok(Vec::new());
        }
        Body::AgentOffer(offer) if kind == Kind::Device => session.save(|tx| {
            account::set_since(tx, seq)?;
            let Some(card) =
                offers::attach(tx, &chat.id, group, epoch, &subject_key, &sender, &offer)?
            else {
                return Ok(Vec::new());
            };
            let line = timeline::proposed(&card, sender)?;
            let mut events = vec![Event::MembersChanged {
                chat_id: chat.id.clone(),
            }];
            events.extend(system_events(tx, &chat.id, &me, [line], unix_millis())?);
            Ok(events)
        }),
        Body::AgentConsent { agent, allow } if kind == Kind::Device => {
            let ballot = conversation_consent::Ballot {
                by: &sender,
                allow,
                at: envelope.sent_at,
                id: &envelope.id,
            };
            let vote = conversation_consent::ReceivedVote {
                agent: &agent,
                ballot,
            };
            let (events, queued) = conversation_consent::receive(session, &chat, group, vote, seq)?;
            outgoing = queued;
            Ok(events)
        }
        // A8, A9: an agent's request and its sponsor's answers.
        body @ (Body::EngagementRequest(_)
        | Body::EngagementReady(_)
        | Body::EngagementRefused(_))
            if current_epoch =>
        {
            let from = crate::engagement::From {
                sender,
                subject: subject_key,
                kind,
                seq,
            };
            crate::engagement::receive(session, &chat, group, &from, body, effects)
        }
        body @ (Body::Ask { .. } | Body::AskAnswer { .. }) if may_post && can_read => {
            let permitted = kind == Kind::Device
                || current_epoch && asks::agent_can_ask(session, &chat, group, &sender, &body)?;
            session.save(|tx| {
                account::set_since(tx, seq)?;
                if permitted {
                    asks::receive(
                        tx,
                        &chat,
                        asks::Author {
                            key: &sender,
                            is_agent: kind == Kind::Agent,
                            on_host: !person,
                            me: &me,
                            id: envelope.id,
                            at: envelope.sent_at,
                        },
                        body,
                    )
                } else {
                    Ok(Vec::new())
                }
            })
        }
        body @ (Body::SendVerdict { .. } | Body::AgentSetting { .. } | Body::AppSignOut {})
            if !person =>
        {
            host_hold::receive(
                session,
                &chat,
                group,
                host_hold::Control {
                    seq,
                    sender: &sender,
                    subject: &subject_key,
                    kind,
                    event_id: &envelope.id,
                    at: envelope.sent_at,
                },
                body,
                effects,
            )
        }
        body @ (Body::HeldSend { .. } | Body::SendVerdict { .. } | Body::AgentSetting { .. }) => {
            session.save(|tx| {
                account::set_since(tx, seq)?;
                held::receive(
                    tx,
                    &chat,
                    group,
                    held::Author {
                        key: &subject_key,
                        kind,
                        me: &me,
                        id: &envelope.id,
                        at: envelope.sent_at,
                    },
                    body,
                )
            })
        }
        Body::AgentStatus { working, app } if kind == Kind::Agent && current_epoch => {
            session.save(|tx| {
                account::set_since(tx, seq)?;
                let events = activity::receive(
                    tx,
                    &chat,
                    group,
                    activity::Status {
                        author: &sender,
                        me: &me,
                        id: &envelope.id,
                        at: envelope.sent_at,
                        working,
                        app,
                    },
                )?;
                effects.agent_activity |= events
                    .iter()
                    .any(|event| matches!(event, Event::MembersChanged { .. }));
                Ok(events)
            })
        }
        Body::EngagementDone {} => {
            let author = (subject_key, kind, sender);
            crate::engagement::done_received(session, &chat, group, author, seq, effects)
        }
        Body::AgentRenewal { credential, card } if kind == Kind::Device => {
            let queued = renewal::receive(
                session,
                &chat,
                group,
                Renewal {
                    sender: &sender,
                    subject: &subject_key,
                    seq,
                    credential,
                    card,
                },
            )?;
            effects.queued |= queued;
            effects.host_refill |= queued;
            Ok(Vec::new())
        }
        Body::Media(media) if may_post && can_read => {
            let permitted = kind == Kind::Device
                || current_epoch && room_allows(group, &sender, Role::SendFiles)?;
            let review = held::claim(kind, &subject_key, &envelope.id, envelope.review_of, &media);
            session.save(|tx| {
                account::set_since(tx, seq)?;
                if !permitted {
                    return Ok(Vec::new());
                }
                crate::media::receive::notice(
                    tx,
                    &chat,
                    &me,
                    crate::media::receive::Author {
                        id: envelope.id,
                        sender: &sender,
                        state: if sender == me {
                            State::Sent
                        } else {
                            State::Received
                        },
                        at: envelope.sent_at.min(unix_millis()),
                        text_format: envelope.text_format,
                    },
                    media,
                )
                .and_then(|events| held::arrived(tx, &chat, group, &me, review, events))
            })
        }
        Body::AccountNotice(_)
        | Body::AgentOffer(_)
        | Body::AgentConsent { .. }
        | Body::Profile(_)
        | Body::AgentRenewal { .. }
        | Body::AppSignOut {}
        | Body::Sync(_)
        | Body::History(_)
        | Body::HistoryReceipt(_)
        | Body::DeliveryRef { .. }
        | Body::Ask { .. }
        | Body::AskAnswer { .. }
        | Body::AgentStatus { .. }
        | Body::Media(_)
        | Body::ContactCard { .. }
        | Body::Text { .. }
        | Body::DeleteForMe { .. }
        | Body::Reaction { .. }
        | Body::Edit { .. }
        | Body::Retract { .. }
        | Body::Pin { .. }
        | Body::Receipt { .. }
        | Body::Timer { .. }
        | Body::CallSignal(_)
        | Body::EngagementRequest(_)
        | Body::EngagementReady(_)
        | Body::EngagementRefused(_)
        | Body::Unsupported => {
            session.save(|tx| account::set_since(tx, seq))?;
            Ok(Vec::new())
        }
    }?;
    effects.queued |= outgoing;
    Ok(events)
}
