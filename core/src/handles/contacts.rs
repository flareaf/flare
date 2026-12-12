//! Bind the looked-up handle to the proved identity; a bare 404 cannot
//! revoke verification (K5, K6; ARCHITECTURE.md D11).

use super::log;
use crate::Core;
use crate::clock::unix_seconds;
use crate::keylog::Binding;
use crate::net::NetError;
use crate::outcome::Event;
use crate::session::{Failure, Net};
use crate::store::contacts::handles as store;

const LOOKUPS_PER_PASS: usize = 16;

/// Outer None is a missing handle, inner None a proved but unknown person.
pub(super) async fn lookup(
    core: &Core,
    net: &Net,
    handle: &str,
) -> Result<Option<Option<String>>, Failure> {
    let proof = verified_binding(core, net, handle).await?;
    let now = unix_seconds();
    let (found, changed, moved) = core
        .with_session(|session| {
            if !session.owns_active_net(net) {
                return Err(Failure::State);
            }
            session.save(|tx| {
                let owner = store::for_handle(tx, handle)?;
                let Some(proof) = proof else {
                    if let Some(prior) = owner.as_ref() {
                        store::defer_lookup(tx, prior, now)?;
                    }
                    return Ok((None, false, None));
                };
                let binding = store::Binding {
                    slot: proof.slot,
                    index: proof.index,
                };
                let mut moved = None;
                if let Some(prior) = owner.filter(|prior| prior.identity != proof.identity_key)
                    && store::set_lookup(
                        tx,
                        &prior,
                        handle,
                        now,
                        store::Lookup::Moved {
                            key: proof.identity_key,
                            binding,
                        },
                    )?
                {
                    crate::own::contact_changed(tx, &prior.identity)?;
                    moved = Some(prior.id);
                }
                let found = store::by_identity(tx, &proof.identity_key)?;
                let changed = if let Some(prior) = &found {
                    let changed =
                        store::set_lookup(tx, prior, handle, now, store::Lookup::Same(binding))?;
                    if changed {
                        crate::own::contact_changed(tx, &prior.identity)?;
                    }
                    changed
                } else {
                    false
                };
                Ok((Some(found.map(|known| known.id)), changed, moved))
            })
        })
        .await?;
    if changed || moved.is_some() {
        core.inner.wake.notify_one();
        core.emit(Event::ChatsChanged);
    }
    if let Some(contact_id) = moved {
        core.emit(Event::KeyChanged { contact_id });
    }
    Ok(found)
}

pub(crate) async fn verified_binding(
    core: &Core,
    net: &Net,
    handle: &str,
) -> Result<Option<Binding>, Failure> {
    let anchor = log::current(core, net).await?;
    let Some(record) = directory_answer(net.client.lookup_handle(handle, anchor.kept.size).await)?
    else {
        return Ok(None);
    };
    let trusted = log::trust(&anchor)?;
    let proof = trusted
        .verify_lookup(&record, handle, &anchor.kept.head, unix_seconds())
        .ok_or(Failure::Unverified)?;
    // The home is useful to a later handle request, not to the identity
    // binding. This operation trusts only the proof's requested name/key.
    if record.home.is_empty() {
        return Err(Failure::Unverified);
    }
    if record.log_proof.head.size > anchor.kept.size {
        let checked = log::advance(core, net, Some(&record.log_proof.head)).await?;
        if checked.kept.size != record.log_proof.head.size {
            // The directory served a later head while we read. The old
            // proof binds a leaf, not the current state of that slot.
            return Err(Failure::Unverified);
        }
    }
    Ok(Some(proof))
}

fn directory_answer<T>(answer: Result<T, NetError>) -> Result<Option<T>, Failure> {
    match answer {
        Err(error) if error.status() == Some(404) => Ok(None),
        Err(error) if error.status() == Some(422) => Err(Failure::Unverified),
        result => Ok(Some(result?)),
    }
}

pub(super) async fn refresh_due(core: &Core, net: &Net) {
    let due = core
        .with_session(|session| {
            if !session.owns_active_net(net) {
                return Err(Failure::State);
            }
            Ok(store::due_lookups(
                session.store.conn(),
                unix_seconds(),
                LOOKUPS_PER_PASS,
            )?)
        })
        .await;
    if let Ok(due) = due {
        for snapshot in due {
            if let Some(handle) = snapshot.handle
                && lookup(core, net, &handle).await.is_err()
            {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_that_went_back_cannot_be_used_as_an_absent_handle() {
        let rejected = |status| NetError::Refused {
            status,
            code: None,
            retry_after: None,
        };
        assert!(matches!(
            directory_answer::<()>(Err(rejected(422))),
            Err(Failure::Unverified),
        ));
        assert!(matches!(
            directory_answer::<()>(Err(rejected(404))),
            Ok(None),
        ));
    }
}
