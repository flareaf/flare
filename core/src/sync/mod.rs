//! The followed mailbox and the outbox: process and store each item before
//! acknowledging it, and share that path with finite drains after a lost
//! race (docs/guidelines/delivery.md D2, D6, D7, D9, D15–D18; docs/app-push.md).

pub(crate) mod commit;
pub(crate) mod commit_apply;
pub(crate) mod drain_once;
mod flush;
mod pause;
mod retry;
mod settle;
mod take;
mod transaction;
mod trees;
mod upkeep;

pub(crate) use settle::SEND_FOR;

use std::sync::Arc;
use std::time::Duration;

use retry::{OutboxRetry, sleep_or_never};
use take::{Delivery, Step};
pub(crate) use transaction::stage;

use crate::clock::unix_seconds;
use crate::engine::{Core, Loaded};
use crate::groups::leave;
use crate::net::NetError;
use crate::net::mailbox::{Line, Stream};
use crate::outcome::ConnectionState;
use crate::session::{Failure, Net};
use crate::store::{account, account::MailboxCursor, outbox};

const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Another process (the notification extension's drain) holds the store;
/// it frees within seconds and nothing wakes this loop when it does.
const HELD_RETRY: Duration = Duration::from_secs(1);

enum Cycle {
    Ran(Result<(), Failure>),
    NoAccount,
    Held,
}

impl Core {
    /// Runs for as long as the host keeps it: the outbox and the mailbox,
    /// reconnecting with backoff. Spawn it once.
    pub async fn run(&self) {
        if self
            .with_session(|session| Ok(session.agent.is_some()))
            .await
            .unwrap_or(false)
        {
            tokio::join!(
                self.run_mailbox(),
                self.run_key_refill(),
                self.run_host_files(),
                self.run_expiry(),
            );
            return;
        }
        tokio::join!(
            self.run_mailbox(),
            self.run_reach(),
            self.run_own_bootstrap(),
            self.run_legacy_upgrades(),
            self.run_key_refill(),
            self.run_link_approvals(),
            self.run_device_maintenance(),
            self.run_history(),
            self.run_agents(),
            self.run_key_log(),
            self.run_expiry(),
            self.run_media_workers(),
            self.run_profile_photos(),
        );
    }

    async fn run_mailbox(&self) {
        let mut lifecycle = self.inner.lifecycle.subscribe();
        let mut backoff = Duration::from_secs(1);
        let mut outbox_retry = OutboxRetry::new();
        loop {
            if lifecycle.wait_for(|paused| !*paused).await.is_err() {
                return;
            }
            let result = {
                let _turn = self.inner.mailbox_turn.lock().await;
                // Race a change, not a value: a fast pause/resume still
                // supersedes a connect or a due timer from the previous turn.
                // Drop the connected future before releasing the turn.
                tokio::select! {
                    biased;
                    _ = lifecycle.changed() => continue,
                    result = self.mailbox_cycle(&mut outbox_retry) => result,
                }
            };
            let wait = match result {
                Cycle::Ran(Ok(())) => {
                    backoff = Duration::from_secs(1);
                    continue;
                }
                Cycle::Ran(Err(_)) => {
                    let wait = backoff;
                    backoff = (backoff * 2).min(BACKOFF_MAX);
                    wait
                }
                Cycle::Held => HELD_RETRY,
                Cycle::NoAccount => BACKOFF_MAX,
            };
            self.set_connection(ConnectionState::Offline);
            tokio::select! {
                biased;
                _ = lifecycle.changed() => {},
                _ = tokio::time::timeout(wait, self.inner.wake.notified()) => {},
            }
        }
    }

    async fn mailbox_cycle(&self, retry: &mut OutboxRetry) -> Cycle {
        match self.registration().await {
            Some(true) => {}
            Some(false) => return Cycle::NoAccount,
            None => return Cycle::Held,
        }
        self.set_connection(ConnectionState::Connecting);
        let normal = async {
            let _ = self.refill().await;
            self.sync_push().await;
            self.inner.agents_wake.notify_one();
            self.inner.reach_wake.notify_one();
            self.inner.own_wake.notify_one();
            self.inner.legacy_wake.notify_one();
            self.sync_once(retry).await
        };
        tokio::pin!(normal);
        Cycle::Ran(tokio::select! {
            result = &mut normal => result,
            _ = self.server_info() => normal.await,
        })
    }

    async fn sync_once(&self, retry: &mut OutboxRetry) -> Result<(), Failure> {
        self.repropose_leaves().await?;
        retry.flush(self).await?;
        self.refresh_ringing(None).await;
        self.read_mailbox(retry).await
    }

    pub(crate) async fn registered(&self) -> bool {
        self.registration().await.unwrap_or(false)
    }

    /// `None` while another process holds the store's OS lock.
    async fn registration(&self) -> Option<bool> {
        let (guard, loaded) = self.session_try().await;
        Some(
            matches!(loaded?, Loaded::Ready)
                && guard
                    .as_ref()
                    .is_some_and(|session| session.net.registered()),
        )
    }

    async fn mailbox(&self, follow: bool) -> Result<(Arc<Net>, Stream, MailboxCursor), Failure> {
        let (net, cursor) = self
            .with_session(|session| {
                Ok((
                    Arc::clone(&session.net),
                    account::mailbox_cursor(session.store.conn())?,
                ))
            })
            .await?;
        let path = match (cursor.since, follow) {
            (Some(seq), true) => format!("/v1/mailbox?since_seq={seq}"),
            (None, true) => "/v1/mailbox".to_owned(),
            (Some(seq), false) => format!("/v1/mailbox?since_seq={seq}&follow=false"),
            (None, false) => "/v1/mailbox?follow=false".to_owned(),
        };
        let stream = match net.stream(&path).await {
            Ok(response) => {
                if follow
                    && net.agent_token().is_some()
                    && !crate::agents::host::authenticated_stream(&response)
                {
                    return Err(NetError::Unexpected.into());
                }
                Stream::new(response)
            }
            Err(error) => {
                if follow {
                    if net.agent_token().is_some() {
                        self.verify_host_refusal(&net, &error).await;
                    } else {
                        self.verify_mailbox_refusal(&net, &error).await;
                    }
                }
                return Err(error);
            }
        };
        Ok((net, stream, cursor))
    }

    /// One mailbox connection, until it closes or fails.
    async fn read_mailbox(&self, retry: &mut OutboxRetry) -> Result<(), Failure> {
        let (net, mut stream, mut cursor) = self.mailbox(true).await?;
        let host_authority = net.follow_agent();
        self.with_session(|session| {
            if !session.owns_active_net(&net) {
                return Err(NetError::AccessPaused.into());
            }
            self.set_connection(ConnectionState::Online);
            Ok(())
        })
        .await?;
        if host_authority.is_some() {
            self.inner.wake.notify_one();
            self.inner.host_files_wake.notify_one();
        }
        let suspended = net.suspended();
        tokio::pin!(suspended);
        loop {
            let due = match retry.remaining() {
                Some(delay) => Some(delay),
                None => self.next_wait().await?,
            };
            let leave_due = self
                .with_session(|session| {
                    Ok(leave::next_due(session.store.conn())?
                        .map(|at| Duration::from_secs(at.saturating_sub(unix_seconds()))))
                })
                .await?;
            tokio::select! {
                () = &mut suspended => return Ok(()),
                line = stream.next() => {
                    let Some(line) = line? else { return Ok(()) };
                    let step = {
                        // Apply/ack cannot race a caller settling its send or draining.
                        let _turn = if matches!(line, Line::Reset | Line::Item(_)) {
                            Some(self.inner.flush_lock.lock().await)
                        } else {
                            None
                        };
                        self.take_line(&net, &mut cursor, line, &mut Delivery::Native).await?
                    };
                    match step {
                        Step::End { .. } => return Ok(()),
                        Step::Continue { queued: true } => retry.flush(self).await?,
                        Step::Continue { queued: false } => {},
                    }
                },
                () = self.inner.wake.notified() => {
                    retry.flush(self).await?;
                }
                () = sleep_or_never(leave_due) => {
                    self.repropose_leaves().await?;
                    retry.flush(self).await?;
                }
                () = sleep_or_never(due) => {
                    retry.flush(self).await?;
                }
            }
        }
    }

    /// Fetches the winning commit before remaking the loser. The caller
    /// holds the outbox turn; a drain must not flush recursively.
    pub(crate) async fn drain(&self) -> Result<(), Failure> {
        let mut lifecycle = self.inner.lifecycle.subscribe();
        if *lifecycle.borrow_and_update() {
            return Err(NetError::AccessPaused.into());
        }
        tokio::select! {
            biased;
            _ = lifecycle.changed() => Err(NetError::AccessPaused.into()),
            result = self.drain_catchup() => result,
        }
    }

    async fn drain_catchup(&self) -> Result<(), Failure> {
        let (net, mut stream, mut cursor) = self.mailbox(false).await?;
        let suspended = net.suspended();
        tokio::pin!(suspended);
        loop {
            let line = tokio::select! {
                biased;
                () = &mut suspended => return Err(NetError::AccessPaused.into()),
                line = stream.next() => line?,
            };
            let Some(line) = line else {
                return Err(NetError::Unreachable.into());
            };
            if let Step::End { .. } = self
                .take_line(&net, &mut cursor, line, &mut Delivery::Native)
                .await?
            {
                return Ok(());
            }
        }
    }

    async fn next_wait(&self) -> Result<Option<Duration>, Failure> {
        self.with_session(|session| {
            let next = outbox::next_wait(session.store.conn())?;
            Ok(next.map(|next| {
                let deadline = next.saturating_mul(1_000);
                Duration::from_millis(deadline.saturating_sub(self.inner.retry_clock.millis()))
                    .min(Duration::from_secs(settle::SEND_FOR))
            }))
        })
        .await
    }
}

pub(crate) fn upkeep_delay(error: &Failure) -> Duration {
    match error {
        Failure::Net(error) => Duration::from_secs(error.retry_after().unwrap_or(2).max(1)),
        _ => BACKOFF_MAX,
    }
}
