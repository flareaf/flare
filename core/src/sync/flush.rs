//! Ordered outbox turns: one chat's failed entry cannot strand other work
//! (docs/guidelines/delivery.md D9, D15–D17; roadmap task 03).

mod post;
mod prepare;

use prepare::prepare;

use std::collections::HashSet;
use std::sync::Arc;

use super::commit::{self, TreePlan};
use super::settle::{Next, Recovery, Settled, defer, fail_entry, recover_own_message, settle};
use crate::engine::Core;
use crate::groups::apply::CommitFailure;
use crate::net::{Body, NetError};
use crate::session::Failure;
use crate::store::chats;
use crate::store::outbox::{self, Kind};
use crate::store::outbox_trees;

impl Core {
    /// Sends what waits, in order per chat. Holds the outbox turn through
    /// settlement, including any mailbox drain needed after a race.
    pub(crate) async fn flush(&self) -> Result<(), Failure> {
        let _turn = self.inner.flush_lock.lock().await;
        let mut seeded = false;
        loop {
            if !seeded && let Some(more) = self.pump_own_seed().await? {
                seeded = true;
                if more {
                    self.inner.wake.notify_one();
                }
            }
            let due = self
                .with_session(|session| {
                    if session.net.access_lost() {
                        return Ok(Vec::new());
                    }
                    Ok(outbox::due(
                        session.store.conn(),
                        self.inner.retry_clock.seconds(),
                    )?)
                })
                .await?;
            let mut passed = HashSet::new();
            let mut held = HashSet::new();
            let mut queued_more = false;
            for entry in due {
                if passed.contains(&entry.chat_id)
                    || (entry.kind == Kind::Message && held.contains(&entry.chat_id))
                {
                    continue;
                }
                if entry.kind != Kind::Message
                    && entry.not_before > self.inner.retry_clock.seconds()
                {
                    passed.insert(entry.chat_id);
                    continue;
                }
                let next = match self.send_one(entry.seq).await {
                    Ok(settled) => {
                        for event in settled.events {
                            if event == crate::outcome::Event::DevicesChanged {
                                self.inner.own_wake.notify_one();
                                self.inner.maintenance_wake.notify_one();
                                self.inner.history_wake.notify_one();
                            }
                            self.emit(event);
                        }
                        queued_more |= settled.queued;
                        settled.next
                    }
                    Err(Failure::Policy) => {
                        self.mark_failed(entry.seq, CommitFailure::Policy).await?;
                        continue;
                    }
                    Err(Failure::Unverified) => Next::Fail("unverified"),
                    Err(_) => Next::Fail("failed"),
                };
                match next {
                    Next::Continue => {}
                    Next::HeldUser => {
                        held.insert(entry.chat_id);
                    }
                    Next::PassChat => {
                        passed.insert(entry.chat_id);
                    }
                    Next::Fail(code) => {
                        self.mark_failed(entry.seq, CommitFailure::Refused(code))
                            .await?
                    }
                    Next::Stop => return Err(NetError::Unreachable.into()),
                    Next::Drain(recovery) => match self.recover(entry.seq, recovery).await {
                        Ok(true) => {
                            queued_more = true;
                            break;
                        }
                        Ok(false) => {
                            passed.insert(entry.chat_id);
                        }
                        Err(
                            failure @ Failure::Net(NetError::Unreachable | NetError::AccessPaused),
                        ) => {
                            return Err(failure);
                        }
                        Err(error) if matches!(recovery, Recovery::AcceptedOwnAdd) => {
                            return Err(error);
                        }
                        Err(error) => {
                            let cause = if matches!(error, Failure::Policy) {
                                CommitFailure::Policy
                            } else {
                                CommitFailure::Refused("failed")
                            };
                            self.mark_failed(entry.seq, cause).await?;
                            passed.insert(entry.chat_id);
                            queued_more = true;
                        }
                    },
                }
            }
            // E9: a commit this turn may have moved a room with an open seat;
            // a refresh that fails is tried again at the next turn's end.
            if !queued_more && !self.refresh_engagements().await.unwrap_or(false) {
                return Ok(());
            }
            // Settlement can open a new seed cursor after this turn's page.
            if seeded {
                self.inner.wake.notify_one();
            }
        }
    }

    async fn send_one(&self, seq: i64) -> Result<Settled, Failure> {
        #[cfg(feature = "private-link-previews")]
        let mut offer: Option<crate::previews::seal::SealOffer> = None;
        let (net, ready) = loop {
            let (net, prepared) = self
                .with_session(|session| {
                    if session.net.access_lost() {
                        return Ok((Arc::clone(&session.net), Prepared::Wait));
                    }
                    let media = self.media_known();
                    let calls = (
                        &self.inner.calls,
                        !self.calls_disabled() && !*self.inner.lifecycle.borrow(),
                    );
                    #[cfg(feature = "private-link-previews")]
                    let ready = self.inner.previews.sealing(|epoch, recorded_media| {
                        let offered = offer
                            .as_ref()
                            .map(|offer| offer.allows(&session.identity, epoch));
                        // No cell-cache access under the registry. Its recorded
                        // media answer and epoch stay fixed through prepare's
                        // encryption and durable outbox write.
                        prepare(
                            session,
                            seq,
                            self.inner.retry_clock.seconds(),
                            self.inner.tree_inline_max,
                            media,
                            calls,
                            (offered, media && recorded_media),
                        )
                    })?;
                    #[cfg(not(feature = "private-link-previews"))]
                    let ready = prepare(
                        session,
                        seq,
                        self.inner.retry_clock.seconds(),
                        self.inner.tree_inline_max,
                        media,
                        calls,
                    )?;
                    Ok((Arc::clone(&session.net), ready))
                })
                .await?;
            match prepared {
                Prepared::Ready(ready) => break (net, ready),
                Prepared::Gone => return Ok(Settled::next(Next::Continue)),
                Prepared::Rescan => {
                    return Ok(Settled {
                        queued: true,
                        ..Settled::next(Next::Continue)
                    });
                }
                Prepared::Expired => return Ok(Settled::next(Next::Fail("revocation_wait_ended"))),
                Prepared::HeldUser => return Ok(Settled::next(Next::HeldUser)),
                Prepared::Wait => return Ok(Settled::next(Next::PassChat)),
                #[cfg(feature = "private-link-previews")]
                Prepared::NeedsPreviewOffer(identity) => {
                    offer = Some(self.preview_seal_offer(identity).await);
                }
                Prepared::NeedsTree(group, plan) => {
                    match self.stage_tree(seq, &net, group, plan).await {
                        Ok(()) => (),
                        Err(Failure::Net(e)) => {
                            return self
                                .with_session(|session| {
                                    settle(session, seq, Err(e), self.inner.retry_clock.seconds())
                                })
                                .await;
                        }
                        Err(error) => return Err(error),
                    }
                }
                Prepared::Uploading(held) => {
                    if let Some(settled) = self.finish_tree(seq, &net, &held).await? {
                        return Ok(settled);
                    }
                }
            }
        };
        self.post_ready(seq, &net, ready).await
    }

    async fn mark_failed(&self, seq: i64, cause: CommitFailure<'_>) -> Result<(), Failure> {
        let (events, wake, host) = self
            .with_session(|session| {
                // A pin that fails leaves the outbox; the shelf shows the
                // accepted state again.
                let me = session.identity;
                let discard = |tx: &rusqlite::Transaction<'_>| {
                    crate::messages::references::discard(tx, seq, &me)
                };
                if let Some(event) = session.save(discard)? {
                    return Ok((vec![event], false, false));
                }
                let (events, wake) = fail_entry(session, seq, cause)?;
                Ok((events, wake, session.agent.is_some()))
            })
            .await?;
        if host {
            self.inner.host_settled.notify_waiters();
        }
        for event in events {
            if event == crate::outcome::Event::DevicesChanged {
                self.inner.history_wake.notify_one();
            }
            self.emit(event);
        }
        if wake {
            self.inner.wake.notify_one();
        }
        Ok(())
    }

    async fn recover(&self, seq: i64, recovery: Recovery) -> Result<bool, Failure> {
        match self.drain().await {
            Ok(()) => (),
            Err(Failure::Net(error)) if recovery.retries_drain(&error) => {
                return self
                    .with_session(|session| {
                        // The echo can settle the entry before its ACK fails.
                        // Rescan for work queued by that settlement.
                        if outbox::get(session.store.conn(), seq)?.is_none() {
                            return Ok(true);
                        }
                        defer(session, seq, &error, self.inner.retry_clock.seconds())?;
                        Ok(false)
                    })
                    .await;
            }
            Err(error) => return Err(error),
        }
        if matches!(recovery, Recovery::RevokedAgent) {
            if self
                .with_session(|session| commit::revocations::needs_roster(session, seq))
                .await?
                && let Ok(sponsor) = self.sponsor().await
            {
                // One signed observation; never refresh in a hot commit retry loop.
                if let Err(error @ Failure::Net(NetError::AccessPaused)) =
                    self.refresh_agents(&sponsor).await
                {
                    return Err(error);
                }
            }
            self.with_session(|session| {
                if session.net.access_lost() {
                    return Err(NetError::AccessPaused.into());
                }
                commit::revocations::recover(session, seq, self.inner.retry_clock.seconds())
            })
            .await?;
            return Ok(true);
        }
        self.with_session(|session| {
            if session.net.access_lost() {
                return Err(NetError::AccessPaused.into());
            }
            match recovery {
                Recovery::UnconfirmedCommit => {
                    return commit::reconcile(session, seq, self.inner.retry_clock.seconds());
                }
                Recovery::Commit => commit::rebuild(session, seq)?,
                Recovery::RevokedAgent => return Err(Failure::State),
                Recovery::AcceptedOwnAdd => {
                    // Normally the drain merged its exact echo. If the
                    // mailbox lost it, the successful HTTP answer still
                    // settles the commit after earlier held items were read.
                    if let Some(entry) = outbox::get(session.store.conn(), seq)? {
                        super::settle::merge(session, &entry)?;
                    }
                }
                Recovery::OwnMessage | Recovery::HistoryExpiryReceipt => {
                    return recover_own_message(
                        session,
                        seq,
                        recovery,
                        self.inner.retry_clock.seconds(),
                    );
                }
                Recovery::Message => {
                    if let Some(entry) = outbox::get(session.store.conn(), seq)?
                        && entry.plaintext.is_none()
                    {
                        session.save(|tx| {
                            outbox::delete_sealed_proposals(tx, &entry.chat_id)?;
                            if chats::by_id(tx, &entry.chat_id)?
                                .is_some_and(|chat| chat.state == chats::ChatState::Leaving)
                            {
                                chats::set_leaving(tx, &entry.chat_id, 0)?;
                            }
                            Ok(())
                        })?;
                    } else {
                        session.save(|tx| outbox::unseal(tx, seq))?;
                    }
                }
            }
            Ok(true)
        })
        .await
    }
}

struct Ready {
    path: String,
    token: Vec<u8>,
    host_application: bool,
    body: Body<'static>,
    key: String,
    is_commit: bool,
    is_removal: bool,
}

enum Prepared {
    Ready(Ready),
    NeedsTree(String, TreePlan),
    Uploading(outbox_trees::Pending),
    #[cfg(feature = "private-link-previews")]
    NeedsPreviewOffer([u8; 32]),
    Gone,
    Rescan,
    Expired,
    HeldUser,
    Wait,
}
