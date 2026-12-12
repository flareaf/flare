//! Seal the next outbox entry under the verified current epoch
//! (docs/guidelines/delivery.md D15–D17; docs/guidelines/agents.md A4, A10).

use super::{Prepared, Ready};
use crate::agents::{consent_gate, proposal_delivery};
use crate::net::Body;
use crate::session::{Failure, Session};
use crate::store::{
    chats,
    outbox::{self, Kind},
    outbox_trees,
};
use crate::sync::commit::{self, Built, BuiltCommit, TreeMode};
use crate::sync::stage;

#[cfg(all(test, feature = "private-link-previews"))]
#[path = "preview_tests.rs"]
mod previews;

/// Makes new bytes only on an entry's turn; a retry uses what was sealed.
pub(super) fn prepare(
    session: &mut Session,
    seq: i64,
    retry_now: u64,
    inline_max: usize,
    media_enabled: bool,
    calls: (&crate::calls::Calls, bool),
    #[cfg(feature = "private-link-previews")] preview: (Option<bool>, bool),
) -> Result<Prepared, Failure> {
    let (calls, calls_enabled) = calls;
    let Some(mut entry) = outbox::get(session.store.conn(), seq)? else {
        return Ok(Prepared::Gone);
    };
    if entry.parked {
        return Ok(if entry.not_before <= retry_now {
            Prepared::Expired
        } else {
            Prepared::Wait
        });
    }
    let delayed = entry.not_before > retry_now;
    if delayed && entry.kind != Kind::Message {
        return Ok(Prepared::Wait);
    }
    if entry.not_before != 0 && !delayed {
        // An elapsed deadline should not wake the loop repeatedly while
        // the chat is waiting for MLS state from the mailbox.
        session.save(|tx| outbox::clear_wait(tx, seq, retry_now))?;
    }
    if entry.kind == Kind::Commit
        && entry.body.is_some()
        && let Some(held) = outbox_trees::get(session.store.conn(), seq)?
    {
        return Ok(Prepared::Uploading(held));
    }
    let chat = chats::target_by_id(session.store.conn(), &entry.chat_id)?.ok_or(Failure::State)?;
    if let Some(id) = &entry.message_id
        && crate::store::timer::message_due(
            session.store.conn(),
            &chat.id,
            id,
            crate::clock::unix_millis(),
        )?
    {
        session.save(|tx| outbox::remove(tx, seq))?;
        return Ok(Prepared::Gone);
    }
    if !media_enabled
        && let Some(id) = &entry.message_id
        && crate::store::attachments::has_any(session.store.conn(), &chat.id, id)?
    {
        return Ok(Prepared::Wait);
    }
    let host_application =
        session.agent.is_some() && matches!(entry.kind, Kind::Message | Kind::Control);
    if host_application {
        let host = session.agent.as_ref().ok_or(Failure::State)?;
        if !host.can_list(&chat) {
            return Err(Failure::Policy);
        }
        if !session.net.agent_online() {
            return Ok(Prepared::Wait);
        }
    }
    if delayed
        && (chat.internal || chat.kind != crate::outcome::ChatKind::Group && chat.agents == 0)
    {
        return Ok(Prepared::Wait);
    }
    if chat.internal
        && entry.kind == Kind::Message
        && let Some(subject) =
            crate::store::history::outgoing::restricted_target(session.store.conn(), seq)?
    {
        session.save(|tx| crate::store::history::outgoing::hold_or_retire(tx, &subject))?;
        return Ok(Prepared::Gone);
    }
    let group_id = chat.group_id.as_deref().ok_or(Failure::State)?;
    let mut group = session
        .mls
        .load_group(&chat.mls_group_id)?
        .filter(|group| group.is_active())
        .ok_or(Failure::Mls)?;
    let epoch = group.epoch().as_u64();
    if entry.kind == Kind::Message
        && entry.message_id.is_none()
        && let Some(plaintext) = entry.plaintext.as_deref()
        && (!calls.keep_queued(session, &chat, &group, plaintext, calls_enabled)
            || crate::messages::receipts::disallowed_outbox(
                session.store.conn(),
                &chat,
                plaintext,
            )?)
    {
        session.save(|tx| outbox::remove(tx, seq))?;
        return Ok(Prepared::Gone);
    }
    // No authority from a stale menu: a pin that could reach the cell for the
    // first time is rechecked, and sealed only by a known cell clock; a
    // refused one settles as a failure.
    match crate::messages::references::before_seal(session, &chat, &mut entry)? {
        crate::messages::references::Seal::Go => {}
        crate::messages::references::Seal::Wait => return Ok(Prepared::Wait),
        crate::messages::references::Seal::Refuse => return Err(Failure::Policy),
    }
    if entry.message_id.is_some()
        && crate::messages::requires_agent_free(session.store.conn(), seq)?
    {
        for member in crate::mls::members(&group) {
            if member?.1.kind == crate::credential::Kind::Agent {
                return Err(Failure::Policy);
            }
        }
    }
    if host_application
        && !crate::agents::host::hold::can_transmit(
            session,
            &chat,
            &group,
            entry.plaintext.as_deref().ok_or(Failure::State)?,
        )?
    {
        return Err(Failure::Policy);
    }
    // A10: a closed engagement room takes nothing more, reactions included.
    if matches!(entry.kind, Kind::Message | Kind::Control)
        && crate::mls::group_state(&group)
            .and_then(|state| state.engagement)
            .is_some_and(|engagement| engagement.closed)
    {
        return Err(Failure::Policy);
    }
    if entry.kind == Kind::Message
        && (crate::handles::gate::held_in(session, &chat, &group)?
            || consent_gate::held_in(session, &chat, &group)?)
    {
        return Ok(Prepared::HeldUser);
    }
    if delayed {
        return Ok(Prepared::Wait);
    }
    let stale_control = entry.kind == Kind::Control
        && !outbox::control_is_current(entry.plaintext.as_deref().ok_or(Failure::State)?, epoch)?;
    let stale_proposal =
        entry.kind == Kind::Proposal && entry.epoch.is_some_and(|sent| sent != epoch);
    if stale_control || stale_proposal {
        session.save(|tx| outbox::remove(tx, seq))?;
        return Ok(Prepared::Gone);
    }
    let (key, token, body) =
        if let (Some(token), Some(body)) = (entry.token.take(), entry.body.take()) {
            // An older sealed commit may no longer be pending locally. Its
            // original bytes can still settle against the cell or its echo.
            if entry.kind == Kind::Commit
                && chat.internal
                && entry.epoch == Some(group.epoch().as_u64())
            {
                session.mls.check_pending_own(&group)?;
            }
            (entry.key, token, body)
        } else {
            // A person's text that may be at the cell always keeps its frame,
            // and an upgraded frameless one is never dispatched (drafts.rs), so
            // this is only a damaged store: new bytes could deliver it twice,
            // so it is failed closed, never sealed again.
            if outbox::dispatch::replays(session.store.conn(), seq)? {
                return Err(Failure::State);
            }
            if outbox::commit_before(session.store.conn(), &entry.chat_id, seq)? {
                return Ok(Prepared::Wait);
            }
            let built = match entry.kind {
                Kind::Message | Kind::Control => {
                    let plaintext = entry.plaintext.as_deref().ok_or(Failure::State)?;
                    if !host_application
                        && !chat.can_post
                        && (entry.message_id.is_some()
                            || entry.kind == Kind::Message
                                && matches!(
                                    crate::content::Envelope::from_bytes(plaintext)
                                        .map(|value| value.body),
                                    Ok(crate::content::Body::AskAnswer { .. }
                                        | crate::content::Body::Edit { .. })
                                ))
                    {
                        return Err(Failure::Policy);
                    }
                    #[cfg(feature = "private-link-previews")]
                    let plaintext = {
                        if crate::previews::seal::carries_preview(plaintext) {
                            let Some(offered) = preview.0 else {
                                return Ok(Prepared::NeedsPreviewOffer(session.identity));
                            };
                            // The flusher holds the registry through this check,
                            // the MLS seal below and the final outbox write.
                            crate::previews::seal::fence(session, &mut entry, offered, preview.1)?;
                        }
                        entry.plaintext.as_deref().ok_or(Failure::State)?
                    };
                    Built {
                        token: session.mls.token(&group)?,
                        body: stage(session, |session| {
                            Ok(session.mls.encrypt(&mut group, plaintext)?)
                        })?,
                        epoch,
                    }
                }
                Kind::Proposal => {
                    let plaintext = entry.plaintext.as_deref().ok_or(Failure::State)?;
                    let body = stage(session, |session| {
                        proposal_delivery::prepare(session, &chat, &mut group, plaintext)
                    })?;
                    let Some(body) = body else {
                        session.save(|tx| outbox::remove(tx, seq))?;
                        return Ok(Prepared::Gone);
                    };
                    Built {
                        token: session.mls.token(&group)?,
                        body,
                        epoch,
                    }
                }
                Kind::Commit => {
                    let intent = entry
                        .intent
                        .as_ref()
                        .and_then(|intent| intent.build_for(&chat))
                        .ok_or(Failure::State)?;
                    match commit::build_sized(
                        session,
                        &mut group,
                        intent,
                        TreeMode::Inline(inline_max),
                    )? {
                        BuiltCommit::Empty => {
                            let resumed = session
                                .save(|tx| outbox::finish_intent(tx, seq, entry.intent.as_ref()))?;
                            return Ok(if resumed {
                                Prepared::Rescan
                            } else {
                                Prepared::Gone
                            });
                        }
                        BuiltCommit::Ready(built) => {
                            if chat.internal {
                                stage(session, |session| {
                                    Ok(session.mls.check_pending_own(&group)?)
                                })?;
                            }
                            built
                        }
                        BuiltCommit::NeedsTree(plan) => {
                            return Ok(Prepared::NeedsTree(group_id.to_owned(), plan));
                        }
                    }
                }
            };
            let key = session
                .save(|tx| outbox::sealed(tx, seq, &built.token, &built.body, built.epoch))?;
            (key, built.token, built.body)
        };
    let (path, media_type) = match entry.kind {
        Kind::Message | Kind::Control | Kind::Proposal => {
            (format!("/v1/groups/{group_id}/messages"), "message/mls")
        }
        Kind::Commit => (format!("/v1/groups/{group_id}/commits"), "application/json"),
    };
    Ok(Prepared::Ready(Ready {
        path,
        token,
        host_application,
        body: Body {
            bytes: body,
            media_type,
        },
        key,
        is_commit: entry.kind == Kind::Commit,
        is_removal: matches!(
            &entry.intent,
            Some(commit::CommitIntent::MaintainLeaves { .. })
        ),
    }))
}
