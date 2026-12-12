//! Admit registered sibling devices to their MLS groups, starting with the
//! account's own group (ARCHITECTURE.md D5; docs/guidelines/envelopes.md E4).

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use rusqlite::{Connection, params};

use super::{active, active_target, checked_subject, signed_claim};
use crate::codec::{b64url, unb64url};
use crate::credential::Kind;
use crate::device_book::registered_devices;
use crate::engine::{AdmissionStep, Core};
use crate::groups::build::fits;
use crate::groups::claim::{AddedPackage, ClaimReply};
use crate::mls;
use crate::outcome::GroupChange;
use crate::session::{Failure, Net, Session};
use crate::store::{StoreError, chats, leaves, outbox, own};
use crate::sync::commit::CommitIntent;
use crate::tokens::key_package_ref;

const CHAT_PAGE: usize = 32;
const CLAIM_BUDGET: usize = 8;
type Subjects = HashSet<[u8; 32]>;

impl Core {
    /// Reconcile a bounded batch. Pending means that installation has not
    /// yet been observed, even if one or more commits were queued.
    pub async fn add_own_devices(&self) -> GroupChange {
        match self.try_add_own_devices().await {
            Ok(AdmissionStep::Report(report)) => {
                if report == GroupChange::Pending {
                    self.inner.own_wake.notify_one();
                }
                report
            }
            Ok(AdmissionStep::Deferred { report, .. }) => {
                self.inner.own_wake.notify_one();
                report
            }
            Err(failure) => crate::groups::change_failure(failure),
        }
    }

    pub(crate) async fn try_add_own_devices(&self) -> Result<AdmissionStep, Failure> {
        let Ok(mut admission) = self.inner.own_admission.try_lock() else {
            return Ok(AdmissionStep::Report(GroupChange::Pending));
        };
        if let Some((wait, report)) = admission.waiting() {
            return Ok(AdmissionStep::Deferred { wait, report });
        }
        match self.sweep_own_devices(&mut admission.cursor).await {
            Ok(report) => Ok(AdmissionStep::Report(report)),
            Err(failure) => {
                let (wait, report) = admission.defer(&failure).ok_or(failure)?;
                Ok(AdmissionStep::Deferred { wait, report })
            }
        }
    }

    async fn sweep_own_devices(
        &self,
        cursor: &mut Option<(String, GroupChange)>,
    ) -> Result<GroupChange, Failure> {
        if cursor.is_none() {
            self.inner
                .own_admission_dirty
                .store(false, Ordering::Release);
        }
        let (net, identity, own_id) = self
            .with_session(|session| {
                Ok((
                    Arc::clone(&session.net),
                    session.identity,
                    own::delivery_id(session.store.conn())?,
                ))
            })
            .await?;
        let Some(own_id) = own_id else {
            return Ok(GroupChange::Pending);
        };
        if !self.reach_ready_for_link().await {
            return Ok(GroupChange::Pending);
        }
        let caller = net.subject_key();
        let subjects: Subjects = registered_devices(&net, &identity)
            .await?
            .into_iter()
            .map(|device| device.subject_key)
            .filter(|key| *key != caller)
            .collect();
        if subjects.is_empty() {
            *cursor = None;
            return Ok(GroupChange::Done);
        }
        let mut sweep = Sweep {
            net,
            subjects,
            claims: 0,
        };
        let own_outcome = sweep.admit(self, &own_id, true).await?;
        if own_outcome == GroupChange::NotFound {
            return Ok(GroupChange::Pending);
        }
        let mut regular_outcome = cursor
            .as_ref()
            .map_or(GroupChange::Done, |(_, outcome)| outcome.clone());
        let ids = self
            .with_session(|session| {
                sweep.check_session(session)?;
                let after = cursor.as_ref().map(|(id, _)| id.as_str());
                Ok(chat_page(session.store.conn(), after)?)
            })
            .await?;
        let more = ids.len() > CHAT_PAGE;
        for id in ids.into_iter().take(CHAT_PAGE) {
            if sweep.claims == CLAIM_BUDGET {
                return Ok(GroupChange::Pending);
            }
            let result = sweep.admit(self, &id, false).await?;
            regular_outcome = combine(regular_outcome, result);
            *cursor = Some((id, regular_outcome.clone()));
        }
        if more {
            return Ok(GroupChange::Pending);
        }
        *cursor = None;
        // Finish the current pass before revisiting its prefix. Wakes arriving
        // between pages must not keep restarting the sweep at the first chat.
        if self.inner.own_admission_dirty.load(Ordering::Acquire) {
            return Ok(GroupChange::Pending);
        }
        Ok(combine(own_outcome, regular_outcome))
    }
}

fn chat_page(conn: &Connection, after: Option<&str>) -> Result<Vec<String>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT id FROM chats
         WHERE id > ?1 AND kind IN ('person', 'group') AND state = 'active'
           AND group_id IS NOT NULL
         ORDER BY id LIMIT ?2",
    )?;
    let rows = statement.query_map(
        params![after.unwrap_or_default(), (CHAT_PAGE + 1) as i64],
        |row| row.get(0),
    )?;
    Ok(rows.collect::<Result<_, _>>()?)
}

struct Sweep {
    net: Arc<Net>,
    subjects: Subjects,
    claims: usize,
}

impl Sweep {
    fn check_session(&self, session: &Session) -> Result<(), Failure> {
        if Arc::ptr_eq(&self.net, &session.net) {
            Ok(())
        } else {
            Err(Failure::State)
        }
    }

    async fn admit(
        &mut self,
        core: &Core,
        id: &str,
        internal: bool,
    ) -> Result<GroupChange, Failure> {
        let plan = core
            .with_session(|session| self.plan(core, session, id, internal))
            .await?;
        if let Plan::Report(outcome) = plan {
            return Ok(outcome);
        }
        self.claims += 1;
        // Deliberately claim afresh for this chat; the cell does not take a
        // chat id, and one-time packages must not be shared with another chat.
        let claimed = signed_claim(&self.net).await?;
        core.with_session(|session| self.queue(core, session, id, internal, claimed))
            .await
    }

    fn plan(
        &self,
        core: &Core,
        session: &Session,
        id: &str,
        internal: bool,
    ) -> Result<Plan, Failure> {
        self.check_session(session)?;
        let conn = session.store.conn();
        if !leaves::snapshot_verified(conn)? {
            return Ok(Plan::Report(GroupChange::Done));
        }
        let target = if internal {
            let chat = chats::target_by_id(conn, id)?
                .filter(|chat| chat.internal && chat.group_id.as_deref() == Some(id));
            active_target(session, chat)?
        } else {
            active(session, id)?
        };
        let Some((_, group)) = target else {
            return Ok(Plan::Report(if internal {
                GroupChange::NotFound
            } else {
                GroupChange::Done
            }));
        };
        let mut missing = Subjects::new();
        for key in &self.subjects {
            if !leaves::admission_blocked(conn, key)? {
                missing.insert(*key);
            }
        }
        let mut leaves = 0;
        for member in mls::members(&group) {
            let (_, leaf) = member?;
            leaves += 1;
            if leaf.kind == Kind::Device && leaf.identity == session.identity {
                missing.remove(&leaf.subject_key);
            }
        }
        if missing.is_empty() {
            return Ok(Plan::Report(GroupChange::Done));
        }
        if mls::is_legacy(&group)? {
            core.inner.legacy_wake.notify_one();
            return Ok(Plan::Report(GroupChange::Pending));
        }
        if !fits(leaves, 1) {
            return Ok(Plan::Report(GroupChange::Full));
        }
        if outbox::commit_waiting(conn, id)? {
            return Ok(Plan::Report(GroupChange::Pending));
        }
        Ok(Plan::Claim { missing, leaves })
    }

    fn queue(
        &self,
        core: &Core,
        session: &mut Session,
        id: &str,
        internal: bool,
        claimed: ClaimReply,
    ) -> Result<GroupChange, Failure> {
        if claimed.identity_key != b64url(&session.identity) {
            return Err(Failure::State);
        }
        let (mut missing, leaves) = match self.plan(core, session, id, internal)? {
            Plan::Report(outcome) => return Ok(outcome),
            Plan::Claim { missing, leaves } => (missing, leaves),
        };
        let mut key_packages = Vec::new();
        for text in claimed.key_packages {
            let Some(bytes) = unb64url(&text) else {
                continue;
            };
            let Some(subject) = checked_subject(session, &bytes) else {
                continue;
            };
            if !fits(leaves, key_packages.len() + 1) || !missing.remove(&subject) {
                continue;
            }
            // A reusable last-resort key still gets its own cell ticket
            // per Welcome; never reuse a ticket across chats (K11).
            let server_ref = key_package_ref(&bytes, &self.net.client.cell().host);
            key_packages.push(AddedPackage {
                identity: claimed.identity_key.clone(),
                bytes: text,
                server_ref,
            });
        }
        if !key_packages.is_empty() {
            super::super::queue(session, id, &CommitIntent::Add { key_packages })?;
            core.inner.wake.notify_one();
        }
        Ok(GroupChange::Pending)
    }
}

enum Plan {
    Report(GroupChange),
    Claim { missing: Subjects, leaves: usize },
}

fn combine(one: GroupChange, another: GroupChange) -> GroupChange {
    if one == GroupChange::Pending || another == GroupChange::Pending {
        GroupChange::Pending
    } else if one == GroupChange::Full || another == GroupChange::Full {
        GroupChange::Full
    } else {
        GroupChange::Done
    }
}
