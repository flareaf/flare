//! Account upkeep uses committed, locally observed MLS leaf activity. A
//! store upgrade starts each unseen leaf's interval when first observed
//! (ARCHITECTURE.md D5, §8; docs/guidelines/delivery.md D2, D15–D17).

mod plan;

use std::collections::HashSet;

use openmls::prelude::MlsGroup;
use rusqlite::Connection;

use crate::clock::unix_seconds;
use crate::codec::{b64url, sha256};
use crate::credential::Kind;
use crate::engine::Core;
use crate::mls;
use crate::session::{Failure, Session};
use crate::store::{StoreError, chats, chats::ChatState, leaves, outbox};
use crate::sync::commit::CommitIntent;
pub(crate) use plan::build_removals;
use plan::{eligible, preserve_holds};

const WEEK: u64 = 7 * 86_400;
const QUIET: u64 = 30 * 86_400;
const JITTER: u64 = 3_600;
const TICK: u64 = 60;
const ADMISSION: u64 = 3_600;
const PAGE: usize = 32;
const BATCH: usize = 100;

pub(crate) fn journal_revocation(
    session: &mut Session,
    target: &leaves::DeviceRemoval,
) -> Result<(bool, bool), Failure> {
    let mut pending = Vec::new();
    let mut after = String::new();
    loop {
        let page = active_page(session.store.conn(), &after)?;
        if page.is_empty() {
            break;
        }
        let more = page.len() == PAGE;
        if let Some(last) = page.last().filter(|_| more) {
            after.clone_from(last);
        }
        for id in page {
            let Some((_, group)) = active_group(session, &id)? else {
                continue;
            };
            if mls::members(&group).any(|member| {
                member.is_ok_and(|(_, leaf)| {
                    leaf.kind == Kind::Device
                        && leaf.identity == session.identity
                        && leaf.subject_key == target.leaf_key
                })
            }) {
                pending.push(id);
            }
        }
        if !more {
            break;
        }
    }
    let subject = b64url(&target.leaf_key);
    let now = unix_seconds();
    let observed = session.maintenance.now();
    let changed = session.save(|tx| {
        let first = leaves::removal_confirm(tx, &target.device_id, &target.leaf_key)?;
        for id in &pending {
            leaves::seen_or_now(tx, id, &target.leaf_key, observed)?;
            if !maintaining(tx, id, &subject)? {
                outbox::queue_intent(
                    tx,
                    id,
                    &CommitIntent::MaintainLeaves {
                        leaves: vec![subject.clone()],
                    },
                    now,
                )?;
            }
        }
        Ok(first)
    })?;
    Ok((changed, !pending.is_empty()))
}

fn maintaining(conn: &Connection, chat: &str, subject: &str) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM outbox o, json_each(o.intent, '$.leaves') l
         WHERE o.chat_id = ?1 AND o.kind = 'commit' AND NOT o.failed AND
         json_extract(o.intent, '$.kind') = 'maintain_leaves' AND l.value = ?2)",
        )?
        .query_row([chat, subject], |row| row.get(0))?)
}

fn active_page(conn: &Connection, after: &str) -> Result<Vec<String>, StoreError> {
    let mut query = conn.prepare_cached(
        "SELECT id FROM chats WHERE id > ?1 AND state IN ('active', 'stranded')
           AND group_id IS NOT NULL ORDER BY id LIMIT ?2",
    )?;
    let page = query.query_map((after, PAGE as i64), |row| row.get(0))?;
    Ok(page.collect::<Result<_, _>>()?)
}

fn active_group(
    session: &Session,
    chat_id: &str,
) -> Result<Option<(chats::Chat, MlsGroup)>, Failure> {
    let Some(chat) = chats::target_by_id(session.store.conn(), chat_id)?
        .filter(|chat| matches!(chat.state, ChatState::Active | ChatState::Stranded))
    else {
        return Ok(None);
    };
    let Some(group) = session
        .mls
        .load_group(&chat.mls_group_id)?
        .filter(MlsGroup::is_active)
    else {
        return Ok(None);
    };
    Ok(Some((chat, group)))
}

impl Core {
    pub(crate) async fn run_device_maintenance(&self) {
        let mut removals = String::new();
        let mut next_admission = 0;
        let mut opened = false;
        loop {
            if !self.registered().await {
                opened = false;
                self.inner.maintenance_wake.notified().await;
                continue;
            }
            let now = self.inner.maintenance.now();
            let outcome = async {
                if !opened {
                    // Drain before using old state to make a maintenance
                    // change, not on every fresh mailbox connection.
                    if self.maintenance_may_change(now).await? {
                        let _turn = self.inner.flush_lock.lock().await;
                        self.drain().await?;
                    }
                    opened = true;
                }
                while self.resume_device_removals(&mut removals).await? {
                    tokio::task::yield_now().await;
                }
                if now >= next_admission {
                    self.reconcile_restricted_devices().await?;
                    self.inner.own_wake.notify_one();
                    next_admission = now.saturating_add(ADMISSION);
                }
                self.maintain_devices(now).await
            }
            .await;
            if let Err(error) = outcome {
                tokio::time::sleep(crate::sync::upkeep_delay(&error)).await;
                continue;
            }
            tokio::select! {
                () = self.inner.maintenance.wait_until(now.saturating_add(TICK)) => (),
                () = self.inner.maintenance_wake.notified() => (),
            }
        }
    }

    async fn maintenance_may_change(&self, now: u64) -> Result<bool, Failure> {
        let latest = |interval| {
            now.checked_sub(interval)
                .and_then(|time| i64::try_from(time).ok())
        };
        self.with_session(|session| {
            let conn = session.store.conn();
            let due = conn
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM pending_device_removals)
                  OR EXISTS (SELECT 1 FROM quiet_devices)
                  OR EXISTS (
                      SELECT 1 FROM leaf_commits l JOIN chats c ON l.chat_id = c.id
                      WHERE c.state IN ('active', 'stranded') AND (
                          (l.leaf_key = ?1 AND l.at <= ?2) OR l.at <= ?3
                      )
                  )",
                    rusqlite::params![session.net.subject_key(), latest(WEEK), latest(QUIET)],
                    |row| row.get(0),
                )
                .map_err(StoreError::from)?;
            Ok(due)
        })
        .await
    }

    async fn maintain_devices(&self, now: u64) -> Result<(), Failure> {
        let mut after = String::new();
        loop {
            let (page, queued, legacy) = self
                .with_session(|session| {
                    if session.net.access_lost() {
                        return Err(Failure::State);
                    }
                    let page = active_page(session.store.conn(), &after)?;
                    let restrictions = leaves::quiet_all(session.store.conn())?;
                    let actor = Actor::for_session(session)?;
                    let quiet_before = now.checked_sub(QUIET + actor.jitter);
                    let mut queued = false;
                    let mut legacy = false;
                    for id in &page {
                        let Some((chat, group)) = active_group(session, id)? else {
                            continue;
                        };
                        let legacy_direct = mls::is_legacy(&group)?;
                        legacy |= legacy_direct;
                        if outbox::commit_waiting(session.store.conn(), id)? {
                            continue;
                        }
                        let policy = mls::group_state(&group);
                        let mut removals = Vec::new();
                        let mut update = false;
                        for member in mls::members(&group) {
                            let (index, leaf) = member?;
                            let at = leaves::seen_or_now(
                                session.store.conn(),
                                id,
                                &leaf.subject_key,
                                now,
                            )?;
                            if index == group.own_leaf_index() {
                                update = now.saturating_sub(at) >= WEEK
                                    || (chat.internal && mls::quiet::needs_update(&group));
                            } else if removals.len() < BATCH
                                && !legacy_direct
                                && eligible(
                                    &actor,
                                    policy.as_ref(),
                                    chat.internal,
                                    &leaf,
                                    at,
                                    quiet_before,
                                    &restrictions,
                                )
                            {
                                removals.push((index, leaf.subject_key));
                            }
                        }
                        preserve_holds(&group, chat.internal, &mut removals, &restrictions);
                        let intent = if removals.is_empty() {
                            update.then_some(CommitIntent::Update)
                        } else {
                            Some(CommitIntent::MaintainLeaves {
                                leaves: removals.into_iter().map(|(_, key)| b64url(&key)).collect(),
                            })
                        };
                        if let Some(intent) = intent {
                            session
                                .save(|tx| outbox::queue_intent(tx, id, &intent, unix_seconds()))?;
                            queued = true;
                        }
                    }
                    Ok((page, queued, legacy))
                })
                .await?;
            if queued {
                self.inner.wake.notify_one();
            }
            if legacy {
                self.inner.legacy_wake.notify_one();
            }
            if page.len() < PAGE {
                return Ok(());
            }
            after.clone_from(page.last().ok_or(Failure::Store)?);
            tokio::task::yield_now().await;
        }
    }

    async fn reconcile_restricted_devices(&self) -> Result<(), Failure> {
        let scope = self.device_scope().await?;
        let quiet = self
            .with_session(|session| {
                scope.check(session)?;
                Ok(leaves::quiet_all(session.store.conn())?)
            })
            .await?;
        if !quiet.values().any(|reason| reason == "quiet") {
            return Ok(());
        }
        let devices = scope.roster().await?;
        let registered: HashSet<_> = devices
            .into_iter()
            .map(|device| device.subject_key)
            .collect();
        let now = self.inner.maintenance.now();
        self.with_session(|session| {
            scope.check(session)?;
            // The own group may have changed during HTTPS. Only classify a
            // leaf still under a quiet hold from ordered MLS membership.
            let current = leaves::quiet_all(session.store.conn())?;
            session.save(|tx| {
                for (key, reason) in &current {
                    if reason == "quiet" && quiet.contains_key(key) && !registered.contains(key) {
                        leaves::quiet_put(tx, key, "removed", now)?;
                    }
                }
                Ok(())
            })
        })
        .await
    }
}

struct Actor {
    identity: [u8; 32],
    jitter: u64,
}

impl Actor {
    fn for_session(session: &Session) -> Result<Self, Failure> {
        let id = session.net.device_id().ok_or(Failure::State)?;
        let hash = sha256(id.as_bytes());
        Ok(Self {
            identity: session.identity,
            jitter: u64::from(u16::from_be_bytes([hash[0], hash[1]])) % JITTER,
        })
    }
}

#[cfg(all(test, feature = "test-clock"))]
#[path = "maintenance_tests.rs"]
mod tests;
