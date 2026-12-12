//! Revalidate dynamic removals and every application post before replay. A
//! durable submission may already have won; a known refusal has not
//! (delivery.md D16–D17; envelopes.md E1).

use reqwest::Method;

use super::{Core, Ready};
use crate::codec::b64url;
use crate::device_book::maintenance::build_removals;
use crate::messages::references::{self, Handoff};
use crate::session::{Failure, Net, Session};
use crate::store::{chats, outbox};
use crate::sync::commit::CommitIntent;
use crate::sync::settle::{Next, Recovery, Settled, settle};
use crate::sync::stage;

impl Core {
    pub(super) async fn post_ready(
        &self,
        seq: i64,
        net: &Net,
        ready: Ready,
    ) -> Result<Settled, Failure> {
        if net.access_lost() {
            return Ok(Settled::next(Next::PassChat));
        }
        let first = if ready.is_removal {
            match self
                .with_session(|session| before_removal(session, seq))
                .await?
            {
                Post::Send { first } => first,
                Post::Rebuild => {
                    self.inner.wake.notify_one();
                    return Ok(Settled::next(Next::Continue));
                }
                Post::Reconcile => {
                    return Ok(Settled::next(Next::Drain(Recovery::UnconfirmedCommit)));
                }
            }
        } else {
            false
        };
        // Every post of an application entry is checked again right before
        // it goes, under the session lock: an entry gone, resealed, or a pin
        // no longer allowed is not posted. A pin that goes is marked in flight,
        // and a person's text possibly submitted, in that same step.
        let mut pin_was_exposed = None;
        if !ready.is_commit && !ready.host_application {
            #[cfg(any(test, feature = "test-clock"))]
            self.post_gate().await;
            let key = &ready.key;
            match self
                .with_session(|session| {
                    let handoff = references::handoff(session, seq, key)?;
                    if matches!(handoff, Handoff::Post { .. }) {
                        crate::sync::settle::dispatch::before_post(session, seq)?;
                    }
                    Ok(handoff)
                })
                .await?
            {
                Handoff::Post { was_exposed } => pin_was_exposed = was_exposed,
                Handoff::Skip(events) => {
                    return Ok(Settled {
                        events,
                        queued: true,
                        next: Next::Continue,
                    });
                }
            }
        }
        let group_token;
        let bearer = if ready.host_application {
            if !net.agent_online() {
                return Ok(Settled::next(Next::PassChat));
            }
            net.agent_token().ok_or(Failure::Policy)?
        } else {
            group_token = zeroize::Zeroizing::new(b64url(&ready.token));
            &group_token
        };
        let result = net
            .bearer(
                Method::POST,
                &ready.path,
                bearer,
                Some(ready.body),
                &[("idempotency-key", ready.key)],
            )
            .await
            .map(|reply| reply.status);
        let settled = self
            .with_session(|session| {
                if first
                    && result.as_ref().is_err_and(|error| {
                        error.status() == Some(429) && error.code() == Some("rate_limited")
                    })
                {
                    // The bound cell said it refused its first submission,
                    // before committing. Keep its intent and release the MLS
                    // pending bytes; the normal Retry-After still applies.
                    if ready.is_removal {
                        discard_removal(session, seq)?;
                    }
                }
                // A refusal of the cell for this key proves an attempt that
                // started with nothing there left nothing there, so the pin
                // may still be cancelled or rechecked. Acceptance is recorded
                // by settlement, with the entry's removal, in one transaction.
                let refused = result
                    .as_ref()
                    .err()
                    .and_then(|error| error.status())
                    .is_some_and(|status| status < 500);
                if pin_was_exposed == Some(false) && refused {
                    session.save(|tx| crate::store::references::expose(tx, seq, false))?;
                }
                let mut settled = settle(session, seq, result, self.inner.retry_clock.seconds())?;
                if ready.is_commit && session.owns_active_net(net) {
                    let changes = self.recheck_call_authority(session)?;
                    settled
                        .events
                        .extend(self.queue_call_changes(session, changes));
                }
                Ok(settled)
            })
            .await;
        if ready.host_application {
            self.inner.host_settled.notify_waiters();
        }
        if ready.is_commit {
            self.deliver_call_notifications();
        }
        settled
    }
}

enum Post {
    Send { first: bool },
    Rebuild,
    Reconcile,
}

fn before_removal(session: &mut Session, seq: i64) -> Result<Post, Failure> {
    let conn = session.store.conn();
    let entry = outbox::get(conn, seq)?.ok_or(Failure::State)?;
    let Some(CommitIntent::MaintainLeaves { leaves }) = &entry.intent else {
        return Err(Failure::State);
    };
    let chat = chats::target_by_id(conn, &entry.chat_id)?.ok_or(Failure::State)?;
    let group = session
        .mls
        .load_group(&chat.mls_group_id)?
        .ok_or(Failure::Mls)?;
    if entry.epoch == Some(group.epoch().as_u64())
        && let Some(staged) = group.pending_commit()
    {
        let eligible = build_removals(session, &chat, &group, leaves)?;
        if eligible.is_some_and(|(change, _)| {
            staged.remove_proposals().all(|pending| {
                change
                    .removes
                    .contains(&pending.remove_proposal().removed())
            })
        }) {
            return Ok(Post::Send {
                first: session.save(|tx| outbox::first_removal_post(tx, seq))?,
            });
        }
    }
    if outbox::removal_posted(conn, seq)? {
        // Never submit an ineligible version just to learn its result. An
        // ordered echo settles it, or a newer authenticated epoch fences it.
        return Ok(Post::Reconcile);
    }
    discard_removal(session, seq)?;
    Ok(Post::Rebuild)
}

fn discard_removal(session: &mut Session, seq: i64) -> Result<(), Failure> {
    let entry = outbox::get(session.store.conn(), seq)?.ok_or(Failure::State)?;
    let chat = chats::target_by_id(session.store.conn(), &entry.chat_id)?.ok_or(Failure::State)?;
    let mut group = session
        .mls
        .load_group(&chat.mls_group_id)?
        .ok_or(Failure::Mls)?;
    if entry.epoch == Some(group.epoch().as_u64()) {
        stage(session, |session| {
            group
                .clear_pending_commit(session.mls.storage())
                .map_err(|_| Failure::Mls)
        })?;
    }
    session.save(|tx| outbox::discard_unaccepted_removal(tx, seq))
}
