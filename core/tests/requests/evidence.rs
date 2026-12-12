//! Synchronous Welcome evidence for the exact contact identity (delivery.md D2, D10).

use std::fmt::Write as _;
use std::sync::{Arc, Mutex, OnceLock};

use ed25519_dalek::SigningKey;
use flare_core::outcome::Event;
use flare_core::secrets::SecretStore;
use flare_core::{Core, Settings, member_id};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use zeroize::Zeroizing;

use crate::support::Device;

fn vault(install: &Device) -> Zeroizing<Vec<u8>> {
    Zeroizing::new(install.secrets.get("account").unwrap().unwrap())
}

pub(super) fn contact_id(install: &Device) -> String {
    let account = vault(install);
    let identity = SigningKey::from_bytes(account[33..65].try_into().unwrap());
    member_id(identity.verifying_key().as_bytes())
}

pub(super) fn observe_welcome(
    install: &Device,
    peer_id: String,
) -> (Core, Arc<OnceLock<Option<String>>>) {
    let db = Connection::open_with_flags(
        install.dir.path().join("flare.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let account = vault(install);
    let mut pragma = Zeroizing::new(String::from("PRAGMA key = \"x'"));
    for byte in &account[1..33] {
        write!(pragma, "{byte:02x}").unwrap();
    }
    pragma.push_str("'\";");
    db.execute_batch(&pragma).unwrap();
    let db = Mutex::new(db);
    let first = Arc::new(OnceLock::new());
    let observed = Arc::clone(&first);
    let core = Core::new(
        Settings {
            data_dir: install.dir.path().to_path_buf(),
            cell: install.addr.clone(),
            server: "test.server".to_owned(),
        },
        install.secrets.clone(),
        Box::new(move |event| {
            if event != Event::ChatsChanged || observed.get().is_some() {
                return;
            }
            // On this current-thread runtime, reach cannot adopt the chat
            // before a synchronous read at the first committed change.
            let row = db
                .lock()
                .unwrap()
                .query_row(
                    "SELECT coalesce(k.handle, k.handle_hint) FROM chats c
                 LEFT JOIN contacts k ON k.id = ?1 AND k.chat_id = c.id
                 WHERE c.kind = 'person'",
                    [&peer_id],
                    |row| row.get(0),
                )
                .optional()
                .unwrap();
            if let Some(row) = row {
                let _ = observed.set(row);
            }
        }),
    );
    (core, first)
}
