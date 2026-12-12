//! Shared account fields in linked-device history (ARCHITECTURE.md D12;
//! docs/guidelines/envelopes.md E1, E2; docs/guidelines/keys.md K3).

use std::mem;

use rusqlite::Connection;

use super::archive::Archive;
use crate::codec::unb64url;
use crate::content::SyncContact;
use crate::own::{SettingImpact, merge_setting, verify_setting};
use crate::store::{
    StoreError,
    account::Account,
    contacts::shared::{self, GrantHint},
    settings,
};
use crate::text::clean_name;

const PAGE: usize = 128;

pub(super) fn export(conn: &Connection, archive: &mut Archive) -> Result<(), StoreError> {
    archive.contacts.clear();
    archive.blocks.clear();
    archive.settings.clear();

    let mut after = String::new();
    loop {
        let rows = shared::page(conn, &after, PAGE)?;
        let more = rows.len() == PAGE;
        for (id, contact, block) in rows {
            after = id;
            archive.contacts.push(contact);
            if block.blocked {
                archive.blocks.push(block);
            }
        }
        if !more {
            break;
        }
    }
    loop {
        let after = archive.settings.last_key_value().map_or("", |(key, _)| key);
        let rows = settings::page(conn, after, PAGE)?;
        let more = rows.len() == PAGE;
        archive.settings.extend(rows);
        if !more {
            return Ok(());
        }
    }
}

pub(super) struct Restored {
    pub reach_dirty: bool,
    pub privacy_changed: bool,
}

/// Reports the settings invalidation and reach work to deliver after commit.
pub(super) fn restore(
    conn: &Connection,
    account: &Account,
    identity: &[u8; 32],
    archive: &mut Archive,
    now: u64,
) -> Result<Restored, StoreError> {
    let at = i64::try_from(now).map_err(|_| StoreError::Db)?;
    let mut privacy_changed = false;
    for (key, setting) in mem::take(&mut archive.settings) {
        if let Some(writer) = verify_setting(identity, &key, &setting) {
            privacy_changed |=
                merge_setting(conn, &key, &setting, &writer)? == Some(SettingImpact::Privacy);
        }
    }

    let mut check = false;
    // A restriction can suspend reach while a signed read is pending, but
    // absent a version a historical hint cannot be ordered at all. An
    // archived unblock is not a reason to touch the local restriction.
    for block in mem::take(&mut archive.blocks) {
        if block.blocked
            && block.grant_generation != 0
            && let Some(peer) = other_peer(&block.identity_key, identity)
        {
            check |=
                shared::check_grant(conn, &peer, block.grant_generation, GrantHint::Block, at)?;
        }
    }
    for contact in mem::take(&mut archive.contacts) {
        if let Some(peer) = other_peer(&contact.identity_key, identity) {
            check |= restore_contact(conn, account, &peer, &contact, at)?;
        }
    }
    Ok(Restored {
        reach_dirty: check,
        privacy_changed,
    })
}

fn other_peer(text: &str, identity: &[u8; 32]) -> Option<[u8; 32]> {
    let peer: [u8; 32] = unb64url(text)?.try_into().ok()?;
    (peer != *identity).then_some(peer)
}

fn restore_contact(
    conn: &Connection,
    account: &Account,
    peer: &[u8; 32],
    contact: &SyncContact,
    at: i64,
) -> Result<bool, StoreError> {
    if contact.removed {
        return Ok(contact.grant_generation != 0
            && shared::check_grant(conn, peer, contact.grant_generation, GrantHint::Remove, at)?);
    }
    let name = contact.name.as_deref().and_then(clean_name);
    let reach = received_reach(account, contact);
    let hint = contact
        .handle_hint
        .as_deref()
        .filter(|handle| crate::net::handles::valid_handle(handle));
    let merged = (name.is_some() || reach.is_some() || hint.is_some())
        && shared::merge(conn, peer, name.as_deref(), None, at, false)?;
    if let Some(hint) = hint {
        crate::store::contacts::requests::hint(conn, peer, hint)?;
    }
    if let Some((token, generation, grant_generation)) = reach
        && shared::stage_history_reach(conn, peer, token, generation, grant_generation)?
    {
        return shared::check_grant(conn, peer, 0, GrantHint::Check, at);
    }
    if merged || contact.grant_generation != 0 {
        let generation = if merged { 0 } else { contact.grant_generation };
        return shared::check_grant(conn, peer, generation, GrantHint::Check, at);
    }
    Ok(false)
}

fn received_reach<'a>(account: &Account, contact: &'a SyncContact) -> Option<(&'a str, i64, i64)> {
    let generation = i64::try_from(contact.reach_generation).ok()?;
    if generation == 0 {
        return None;
    }
    let grant_generation = i64::try_from(contact.grant_generation).ok()?;
    let token = shared::accepted_token(account, contact.reach_for_me.as_deref()?)?;
    Some((token, generation, grant_generation))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::codec::b64url;
    use crate::contacts::member_id;
    use crate::history::archive::VERSION;
    use crate::store::{Store, account, contacts};

    const ME: [u8; 32] = [1; 32];
    const PEER: [u8; 32] = [2; 32];
    const MISSING_NAME: [u8; 32] = [3; 32];
    const REMOVED: [u8; 32] = [4; 32];
    const CELL: &str = "localhost:4181";
    const OLD_TOKEN: &str = "old@localhost:4181/old-secret";
    const NEW_TOKEN: &str = "new@localhost:4181/new-secret";

    fn store() -> Result<(Store, Account), StoreError> {
        let store = Store::open(Path::new(":memory:"), &ME)?;
        account::insert(store.conn(), "Test account", CELL, 1)?;
        let account = account::get(store.conn())?.ok_or(StoreError::Db)?;
        Ok((store, account))
    }

    fn archived_contact(peer: &[u8; 32], name: &str) -> SyncContact {
        SyncContact {
            identity_key: b64url(peer),
            name: Some(name.into()),
            handle_hint: None,
            reach_for_me: Some(OLD_TOKEN.into()),
            reach_generation: 4,
            grant_generation: 5,
            removed: false,
        }
    }

    fn snapshot(contacts: Vec<SyncContact>) -> Archive {
        Archive {
            v: VERSION,
            chats: Vec::new(),
            contacts,
            blocks: Vec::new(),
            settings: Default::default(),
        }
    }

    #[test]
    fn a_contact_row_keeps_its_own_values_and_fills_the_rest() -> Result<(), StoreError> {
        let (mut store, account) = store()?;
        store.tx(|conn| {
            let id = member_id(&PEER);
            shared::merge(
                conn,
                &PEER,
                Some("Local name"),
                Some((NEW_TOKEN, 5)),
                1,
                false,
            )?;
            contacts::set_verified(conn, &id, &PEER, 1)?;
            contacts::observe_grant(conn, &id, 6, true, false, false)?;
            shared::merge(conn, &MISSING_NAME, None, Some((NEW_TOKEN, 5)), 1, false)?;
            shared::merge(
                conn,
                &REMOVED,
                Some("Deleted"),
                Some((NEW_TOKEN, 5)),
                1,
                false,
            )?;
            contacts::observe_grant(conn, &member_id(&REMOVED), 6, false, true, false)?;

            let mut archive = snapshot(vec![
                archived_contact(&PEER, "Archive name"),
                archived_contact(&MISSING_NAME, "Missing name"),
                archived_contact(&REMOVED, "Deleted"),
            ]);
            restore(conn, &account, &ME, &mut archive, 2)?;

            let peer = contacts::row_by_identity(conn, &PEER)?.ok_or(StoreError::Db)?;
            assert_eq!(peer.name.as_deref(), Some("Local name"));
            assert_eq!(peer.reach.as_deref(), Some(NEW_TOKEN));
            assert_eq!(peer.verified_key.as_deref(), Some(PEER.as_slice()));
            assert!(
                contacts::reach_by_id(conn, &id)?
                    .ok_or(StoreError::Db)?
                    .blocked
            );
            let sparse = contacts::row_by_identity(conn, &MISSING_NAME)?.ok_or(StoreError::Db)?;
            assert_eq!(sparse.name.as_deref(), Some("Missing name"));
            assert_eq!(sparse.reach.as_deref(), Some(NEW_TOKEN));
            assert!(contacts::row_by_identity(conn, &REMOVED)?.is_none());
            Ok(())
        })
    }

    #[test]
    fn a_retired_received_token_cannot_be_spent_after_reopening() -> Result<(), StoreError> {
        let (mut store, account) = store()?;
        store.tx(|conn| {
            let id = member_id(&PEER);
            shared::merge(conn, &PEER, Some("Peer"), Some((OLD_TOKEN, 4)), 1, false)?;
            contacts::observe_grant(conn, &id, 4, false, true, false)?;
            contacts::observe_grant(conn, &id, 5, false, false, false)?;

            let mut stale = snapshot(vec![archived_contact(&PEER, "Peer")]);
            assert!(!restore(conn, &account, &ME, &mut stale, 2)?.reach_dirty);
            let peer = contacts::row_by_identity(conn, &PEER)?.ok_or(StoreError::Db)?;
            assert!(peer.reach.is_none());

            let mut fresh = snapshot(vec![SyncContact {
                reach_for_me: Some(NEW_TOKEN.into()),
                reach_generation: 5,
                ..archived_contact(&PEER, "Peer")
            }]);
            assert!(restore(conn, &account, &ME, &mut fresh, 3)?.reach_dirty);
            let peer = contacts::row_by_identity(conn, &PEER)?.ok_or(StoreError::Db)?;
            assert!(
                peer.reach.is_none(),
                "not spendable before signed reconciliation"
            );
            let grant = contacts::reach_by_id(conn, &id)?.ok_or(StoreError::Db)?;
            assert_eq!(grant.generation, 5);
            assert!(grant.pending.is_none());
            assert!(shared::settle_check(conn, &id, grant.dirty, Some(5))?);
            let peer = contacts::row_by_identity(conn, &PEER)?.ok_or(StoreError::Db)?;
            assert_eq!(peer.reach.as_deref(), Some(NEW_TOKEN));
            assert!(!peer.blocked);
            Ok(())
        })
    }

    #[test]
    fn archived_reach_waits_for_the_current_name_only_check() -> Result<(), StoreError> {
        let (mut store, account) = store()?;
        store.tx(|conn| {
            let id = member_id(&PEER);
            shared::merge(conn, &PEER, Some("Name from sync"), None, 1, false)?;
            shared::check_grant(conn, &PEER, 0, GrantHint::Check, 1)?;
            let ticket = contacts::reach_by_id(conn, &id)?
                .ok_or(StoreError::Db)?
                .dirty;

            let mut archive = snapshot(vec![archived_contact(&PEER, "Archive name")]);
            assert!(restore(conn, &account, &ME, &mut archive, 2)?.reach_dirty);
            let peer = contacts::row_by_identity(conn, &PEER)?.ok_or(StoreError::Db)?;
            assert!(peer.reach.is_none());
            assert!(peer.blocked);
            let (projected, _) = shared::project(conn, &PEER)?.ok_or(StoreError::Db)?;
            assert!(projected.reach_for_me.is_none());

            contacts::observe_grant(conn, &id, 5, false, false, false)?;
            assert!(!shared::settle_check(conn, &id, ticket, Some(5))?);
            let peer = contacts::row_by_identity(conn, &PEER)?.ok_or(StoreError::Db)?;
            assert!(peer.reach.is_none() && peer.blocked);

            let grant = contacts::reach_by_id(conn, &id)?.ok_or(StoreError::Db)?;
            assert!(!grant.active && grant.pending.is_none());
            assert!(shared::settle_check(conn, &id, grant.dirty, Some(5))?);
            let peer = contacts::row_by_identity(conn, &PEER)?.ok_or(StoreError::Db)?;
            assert_eq!(peer.name.as_deref(), Some("Name from sync"));
            assert_eq!(peer.reach.as_deref(), Some(OLD_TOKEN));
            assert!(!peer.blocked);
            Ok(())
        })
    }

    #[test]
    fn archived_reach_cannot_survive_a_newer_grant_or_a_confirmed_restriction()
    -> Result<(), StoreError> {
        for (observed, blocked, removed) in [(6, false, false), (4, true, false), (4, false, true)]
        {
            let (mut store, account) = store()?;
            store.tx(|conn| {
                let id = member_id(&PEER);
                let mut archive = snapshot(vec![archived_contact(&PEER, "Peer")]);
                assert!(restore(conn, &account, &ME, &mut archive, 1)?.reach_dirty);
                let ticket = contacts::reach_by_id(conn, &id)?
                    .ok_or(StoreError::Db)?
                    .dirty;
                contacts::observe_grant(conn, &id, observed, blocked, removed, false)?;
                if blocked || removed {
                    // Even an exact match after a subsequent reopen must not
                    // resurrect a candidate fenced by a signed restriction.
                    contacts::observe_grant(conn, &id, 5, false, false, false)?;
                }
                let generation = observed.max(5);
                assert!(shared::settle_check(conn, &id, ticket, Some(generation))?);
                let peer = contacts::row_by_identity(conn, &PEER)?.ok_or(StoreError::Db)?;
                assert!(peer.reach.is_none());
                Ok(())
            })?;
        }
        Ok(())
    }

    #[test]
    fn a_live_peer_rotation_wins_while_an_older_archive_is_staged() -> Result<(), StoreError> {
        let (mut store, account) = store()?;
        store.tx(|conn| {
            let id = member_id(&PEER);
            let mut archive = snapshot(vec![archived_contact(&PEER, "Peer")]);
            assert!(restore(conn, &account, &ME, &mut archive, 1)?.reach_dirty);
            shared::merge(conn, &PEER, None, Some((NEW_TOKEN, 5)), 2, false)?;
            contacts::observe_grant(conn, &id, 5, false, false, false)?;
            let ticket = contacts::reach_by_id(conn, &id)?
                .ok_or(StoreError::Db)?
                .dirty;
            assert!(shared::settle_check(conn, &id, ticket, Some(5))?);
            let peer = contacts::row_by_identity(conn, &PEER)?.ok_or(StoreError::Db)?;
            assert_eq!(peer.reach.as_deref(), Some(NEW_TOKEN));
            assert!(!peer.blocked);
            Ok(())
        })
    }

    #[test]
    fn signed_reconciliation_does_not_install_a_token_for_a_removed_host() -> Result<(), StoreError>
    {
        let (mut store, mut account) = store()?;
        store.tx(|conn| {
            let id = member_id(&PEER);
            let host = "other.example";
            account.cells.push(host.into());
            account::set_server(conn, "example", &account.cells)?;
            let mut archive = snapshot(vec![SyncContact {
                reach_for_me: Some(format!("peer@{host}/secret")),
                ..archived_contact(&PEER, "Peer")
            }]);
            assert!(restore(conn, &account, &ME, &mut archive, 1)?.reach_dirty);
            account::set_server(conn, "example", &[])?;
            contacts::observe_grant(conn, &id, 5, false, false, false)?;
            let ticket = contacts::reach_by_id(conn, &id)?
                .ok_or(StoreError::Db)?
                .dirty;
            assert!(shared::settle_check(conn, &id, ticket, Some(5))?);
            let peer = contacts::row_by_identity(conn, &PEER)?.ok_or(StoreError::Db)?;
            assert!(peer.reach.is_none());
            Ok(())
        })
    }
}
