//! Advance a verified key-log checkpoint, then publish only its decisions
//! (ARCHITECTURE.md D11; K5, K6). The network never supplies durable state.

use ed25519_dalek::VerifyingKey;
use flare_vrf::PublicKey;
use rusqlite::{Connection, Transaction};
use zeroize::Zeroizing;

use crate::Core;
use crate::clock::unix_seconds;
use crate::keylog::{self, Act, Kept, LogHead, Monitor, Seen, Step, Trust};
use crate::outcome::{Event, Notice, NoticeKind};
use crate::session::{Failure, Net};
use crate::store::{StoreError, contacts::handles as peers, keylog::Checkpoint, notices};

use super::store::{self, ActKind, HandleState, Observation, ObservationKind, WatchProgress};

const PAGE: u16 = 1024;

struct Reading {
    prior: Option<Checkpoint>,
    handles: HandleState,
    progress: Vec<WatchProgress>,
    contacts: Vec<peers::Snapshot>,
    identity: [u8; 32],
}

impl Reading {
    fn load(conn: &Connection, identity: [u8; 32]) -> Result<Self, StoreError> {
        let prior = store::get(conn)?;
        let handles = store::handle_state(conn)?;
        let progress = handles
            .watches
            .iter()
            .map(|watch| store::watch_progress(conn, watch))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            prior,
            handles,
            progress,
            contacts: peers::watched_contacts(conn)?,
            identity,
        })
    }

    fn slots(&self) -> Vec<([u8; 32], u64)> {
        let current = self.prior.as_ref().map_or(0, |prior| prior.kept.size);
        self.handles
            .watches
            .iter()
            .zip(&self.progress)
            .map(|(watch, progress)| {
                (
                    watch.slot,
                    if progress.replay {
                        watch.from
                    } else {
                        progress.size
                    },
                )
            })
            .chain(self.contacts.iter().filter_map(|contact| {
                let binding = contact.binding?;
                Some((binding.slot, current.max(binding.index.saturating_add(1))))
            }))
            .collect()
    }
}

pub(super) fn trust(checkpoint: &Checkpoint) -> Result<Trust, Failure> {
    Ok(Trust::new(
        VerifyingKey::from_bytes(&checkpoint.cell_key).map_err(|_| Failure::Unverified)?,
        PublicKey::from_bytes(&checkpoint.vrf_key).ok_or(Failure::Unverified)?,
    ))
}

pub(super) async fn current(core: &Core, net: &Net) -> Result<Checkpoint, Failure> {
    let held = core
        .with_session(|session| {
            if !session.owns_active_net(net) {
                return Err(Failure::State);
            }
            Ok(store::get(session.store.conn())?)
        })
        .await?;
    match held {
        Some(held) => Ok(held),
        None => advance(core, net, None).await,
    }
}

/// `proof` optionally requires the scan to cross the exact head of an
/// already validated lookup before its binding can be used.
pub(super) async fn advance(
    core: &Core,
    net: &Net,
    proof: Option<&LogHead>,
) -> Result<Checkpoint, Failure> {
    let reading = core
        .with_session(|session| {
            if !session.owns_active_net(net) {
                return Err(Failure::State);
            }
            Ok(Reading::load(session.store.conn(), session.identity)?)
        })
        .await?;
    let slots = reading.slots();
    let (cell_key, vrf_key, kept, seen) = verify(net, &reading, &slots, proof).await?;
    let checked_at = unix_seconds();
    let next = Checkpoint {
        cell_key,
        vrf_key,
        kept,
        checked_at,
    };
    let vault = if reading.handles.watches.is_empty() {
        None
    } else {
        let vault = core
            .read_vault()
            .await
            .map_err(|_| Failure::State)?
            .ok_or(Failure::State)?;
        if vault.identity.verifying_key().to_bytes() != reading.identity {
            return Err(Failure::State);
        }
        Some(vault)
    };
    let events = core
        .with_session(|session| {
            if !session.owns_active_net(net) {
                return Err(Failure::State);
            }
            session.save(|tx| {
                if store::handle_state(tx)? != reading.handles {
                    return Err(StoreError::Db);
                }
                store::put(tx, reading.prior.as_ref(), &next)?;
                let mut events = Vec::new();
                for item in seen.iter().copied().filter(|item| item.vrf_key()) {
                    if store::put_vrf_observation(tx, item.index)? {
                        push_notice(
                            tx,
                            &mut events,
                            Observation {
                                index: item.index,
                                kind: ObservationKind::ForeignVrfKey,
                            },
                            "Key log",
                            checked_at,
                        )?;
                    }
                }
                if let Some(vault) = vault.as_ref() {
                    publish_slots(
                        tx,
                        &reading,
                        &next.kept,
                        &seen,
                        vault.identity.as_bytes(),
                        checked_at,
                        &mut events,
                    )?;
                }
                if publish_frees(tx, &reading.contacts, &seen, checked_at)? {
                    events.push(Event::ChatsChanged);
                }
                Ok(events)
            })
        })
        .await?;
    if events.contains(&Event::ChatsChanged) {
        core.inner.wake.notify_one();
    }
    for event in events {
        core.emit(event);
    }
    Ok(next)
}

async fn verify(
    net: &Net,
    reading: &Reading,
    slots: &[([u8; 32], u64)],
    proof: Option<&LogHead>,
) -> Result<([u8; 32], [u8; 32], Kept, Vec<Seen>), Failure> {
    if let Some(prior) = &reading.prior {
        let trusted = trust(prior)?;
        let replay = slots.iter().any(|(_, from)| *from < prior.kept.size);
        let mut monitor = if replay {
            let offered;
            let head = match proof {
                Some(head) => head,
                None => {
                    offered = net.client.key_log_head(prior.kept.size).await?;
                    &offered
                }
            };
            let now = unix_seconds();
            trusted
                .verify_head(head, &prior.kept.head, now)
                .ok_or(Failure::Unverified)?;
            Monitor::bootstrap(&trusted, head, slots, now)
        } else if let Some(head) = proof {
            Monitor::extend(&trusted, &prior.kept, head, slots, unix_seconds())
        } else {
            Monitor::new(&trusted, &prior.kept, slots)
        }
        .ok_or(Failure::Unverified)?;
        let (kept, seen) = read_pages(net, &mut monitor).await?;
        return Ok((prior.cell_key, prior.vrf_key, kept, seen));
    }
    if proof.is_some() {
        return Err(Failure::Unverified);
    }
    let cell_key = net.client.directory_key().await?;
    let cell = VerifyingKey::from_bytes(&cell_key).map_err(|_| Failure::Unverified)?;
    let first = net.client.key_log_leaves(0, 1).await?;
    let head = net.client.key_log_head(1).await?;
    let now = unix_seconds();
    let vrf = keylog::pin(&cell, &first, &head, now).ok_or(Failure::Unverified)?;
    let vrf_key = vrf.to_bytes();
    let trusted = Trust::new(cell, vrf);
    let mut monitor = Monitor::bootstrap(&trusted, &head, slots, now).ok_or(Failure::Unverified)?;
    let (kept, seen) = read_pages(net, &mut monitor).await?;
    Ok((cell_key, vrf_key, kept, seen))
}

async fn read_pages(net: &Net, monitor: &mut Monitor<'_>) -> Result<(Kept, Vec<Seen>), Failure> {
    loop {
        let page = net.client.key_log_leaves(monitor.at(), PAGE).await?;
        match monitor
            .fold(page, unix_seconds())
            .ok_or(Failure::Unverified)?
        {
            Step::More => continue,
            Step::Complete { kept, seen } => return Ok((kept, seen)),
        }
    }
}

fn publish_slots(
    tx: &Transaction<'_>,
    reading: &Reading,
    head: &Kept,
    seen: &[Seen],
    seed: &[u8; 32],
    now: u64,
    events: &mut Vec<Event>,
) -> Result<(), StoreError> {
    for (watch, prior) in reading.handles.watches.iter().zip(&reading.progress) {
        let (from, consumed) = if prior.replay {
            (watch.from, 0)
        } else {
            (prior.size, prior.consumed)
        };
        if head.size < from {
            return Err(StoreError::Db);
        }
        if head.size == from && !prior.replay {
            continue;
        }
        let opening = Zeroizing::new(keylog::opening(seed, &watch.handle).ok_or(StoreError::Db)?);
        let acts: Vec<_> = reading
            .handles
            .acts
            .iter()
            .filter(|act| act.handle == watch.handle)
            .map(|act| match act.kind {
                ActKind::Take => Act::Take,
                ActKind::Free => Act::Free,
            })
            .collect();
        let report = keylog::report(
            seen,
            (watch.slot, from),
            (&opening, &reading.identity),
            &acts,
            usize::try_from(consumed).map_err(|_| StoreError::Db)?,
        )
        .ok_or(StoreError::Db)?;
        let next = WatchProgress {
            size: head.size,
            consumed: report.consumed as u64,
            replay: false,
        };
        let observations: Vec<_> = report
            .foreign
            .into_iter()
            .map(|index| Observation {
                index,
                kind: ObservationKind::Foreign,
            })
            .chain(
                report
                    .server_tombstones
                    .into_iter()
                    .map(|index| Observation {
                        index,
                        kind: ObservationKind::ServerFreed,
                    }),
            )
            .collect();
        for item in store::put_watch_progress(tx, watch, prior, &next, &observations)? {
            push_notice(tx, events, item, &watch.handle, now)?;
        }
    }
    Ok(())
}

fn publish_frees(
    tx: &Transaction<'_>,
    contacts: &[peers::Snapshot],
    seen: &[Seen],
    now: u64,
) -> Result<bool, StoreError> {
    let mut changed = false;
    for contact in contacts {
        let (Some(handle), Some(binding)) = (&contact.handle, contact.binding) else {
            continue;
        };
        if let Some(last) = seen
            .iter()
            .rev()
            .find(|item| item.slot == binding.slot && item.index > binding.index)
            && last.tombstone()
            && peers::set_lookup(
                tx,
                contact,
                handle,
                now,
                peers::Lookup::Freed(peers::Binding {
                    slot: last.slot,
                    index: last.index,
                }),
            )?
        {
            crate::own::contact_changed(tx, &contact.identity)?;
            changed = true;
        }
    }
    Ok(changed)
}

fn push_notice(
    tx: &Transaction<'_>,
    events: &mut Vec<Event>,
    item: Observation,
    handle: &str,
    at: u64,
) -> Result<(), StoreError> {
    let kind = match item.kind {
        ObservationKind::Foreign => NoticeKind::KeyLogForeignBinding,
        ObservationKind::ServerFreed => NoticeKind::KeyLogServerFreed,
        ObservationKind::ForeignVrfKey => NoticeKind::KeyLogVrfKey,
    };
    let id = format!("{}-{}", kind.as_str(), item.index);
    if notices::insert(
        tx,
        &Notice {
            id: id.clone(),
            event: kind,
            name: handle.to_owned(),
            approved_on: String::new(),
            device_id: None,
            at: at.saturating_mul(1_000),
        },
    )? {
        events.push(Event::AccountNotice { notice_id: id });
    }
    Ok(())
}
