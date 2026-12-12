//! Read accepted MLS state from a disposable install (ARCHITECTURE.md §4,
//! §8; docs/guidelines/envelopes.md E2, E4; docs/guidelines/keys.md K2).

use std::collections::{BTreeMap, BTreeSet};

use ed25519_dalek::SigningKey;
use flare_core::codec::b64url;
use flare_core::credential::{Kind, verify};
use flare_core::secrets::SecretStore;
use openmls::prelude::{GroupId, MlsGroup};
use openmls_memory_storage::MemoryStorage;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use zeroize::Zeroizing;

use crate::support::Device;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Roster {
    pub epoch: u64,
    pub refs: BTreeMap<[u8; 32], String>,
    #[cfg(feature = "test-clock")]
    pub encryption_keys: BTreeMap<[u8; 32], Vec<u8>>,
}

fn vault(device: &Device) -> Zeroizing<Vec<u8>> {
    Zeroizing::new(device.secrets.get("account").unwrap().unwrap())
}

pub(super) fn subject(device: &Device) -> [u8; 32] {
    let vault = vault(device);
    SigningKey::from_bytes(vault[65..97].try_into().unwrap())
        .verifying_key()
        .to_bytes()
}

pub(super) fn store(device: &Device) -> Connection {
    let conn = Connection::open_with_flags(
        device.dir.path().join("flare.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let vault = vault(device);
    let key: String = vault[1..33]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    conn.execute_batch(&format!("PRAGMA key = \"x'{key}'\";"))
        .unwrap();
    conn
}

/// `None` for `chat_id` selects the account's own group, not a public chat.
pub(super) fn roster(device: &Device, chat_id: Option<&str>) -> Option<Roster> {
    let conn = store(device);
    let id: Option<Vec<u8>> = match chat_id {
        Some(id) => conn.query_row(
            "SELECT mls_group_id FROM chats WHERE id = ?1",
            [id],
            |row| row.get(0),
        ),
        None => conn.query_row(
            "SELECT mls_group_id FROM own_group WHERE singleton = 1 AND mls_group_id IS NOT NULL",
            [],
            |row| row.get(0),
        ),
    }
    .optional()
    .unwrap();
    let mut stmt = conn.prepare("SELECT key, value FROM mls").unwrap();
    let storage = MemoryStorage::default();
    *storage.values.write().unwrap() = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let group = MlsGroup::load(&storage, &GroupId::from_slice(&id?)).unwrap()?;
    if !group.is_active() {
        return None;
    }
    let extension = group.extensions().unknown(0xF1A1).expect("leaf references");
    let mut refs: BTreeMap<String, String> = serde_json::from_slice(&extension.0).unwrap();
    let mut authenticated = BTreeMap::new();
    #[cfg(feature = "test-clock")]
    let mut encryption_keys = BTreeMap::new();
    for member in group.members() {
        let envelope = verify(member.credential.serialized_content()).unwrap();
        assert_eq!(envelope.kind, Kind::Device);
        assert_eq!(member.signature_key.as_slice(), envelope.subject_key);
        let reference = refs
            .remove(&b64url(&envelope.subject_key))
            .expect("every authenticated leaf has a delivery reference");
        assert!(
            authenticated
                .insert(envelope.subject_key, reference)
                .is_none()
        );
        #[cfg(feature = "test-clock")]
        encryption_keys.insert(envelope.subject_key, member.encryption_key);
    }
    assert!(refs.is_empty(), "no delivery references to absent leaves");
    let distinct: BTreeSet<_> = authenticated.values().collect();
    assert_eq!(
        distinct.len(),
        authenticated.len(),
        "one reference per leaf"
    );
    Some(Roster {
        epoch: group.epoch().as_u64(),
        refs: authenticated,
        #[cfg(feature = "test-clock")]
        encryption_keys,
    })
}

#[cfg(feature = "test-clock")]
pub(super) async fn catch_up(device: &Device, chat: &str, expected: &Roster) {
    crate::support::eventually(
        "the resumed device has the new authenticated leaf references",
        || async {
            roster(device, Some(chat))
                .filter(|actual| actual.epoch >= expected.epoch && actual.refs == expected.refs)
        },
    )
    .await;
}
