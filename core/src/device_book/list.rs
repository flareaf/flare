//! Read the signed-in account's device roster, then add local names without
//! exposing exact leaf keys (ARCHITECTURE.md D5; docs/guidelines/keys.md K1,
//! K2; docs/guidelines/envelopes.md E2, E3; docs/guidelines/text.md T1).

use std::collections::HashSet;
use std::sync::Arc;

use reqwest::Method;
use rusqlite::Connection;
use serde::{Deserialize, Deserializer, de::Error as _};

use super::outcome::{DeviceSummary, Devices};
use crate::clock::{rfc3339, unix_seconds};
use crate::codec::unb64url;
use crate::credential::{self, Kind};
use crate::engine::Core;
use crate::net::{NetError, Reply};
use crate::session::{Failure, Net};
use crate::store::{StoreError, leaves};
use crate::text::clean_name;

#[derive(Deserialize)]
struct WireDevice {
    device_id: String,
    credential: String,
    #[serde(deserialize_with = "last_seen")]
    last_seen_at: Option<u64>,
}

fn last_seen<'de, D: Deserializer<'de>>(value: D) -> Result<Option<u64>, D::Error> {
    Option::<String>::deserialize(value)?
        .map(|text| rfc3339(&text).ok_or_else(|| D::Error::custom("invalid last seen time")))
        .transpose()
}

/// The cell's opaque id paired with the exact subject signed by our identity.
/// Rust-only: use `subject_key` for MLS, never the id or account identity key.
pub(crate) struct RegisteredDevice {
    pub(crate) device_id: String,
    pub(crate) subject_key: [u8; 32],
    pub(crate) last_seen_at: Option<u64>,
}

/// Fetch a complete, verified roster from the account's bound home. A
/// malformed row invalidates the whole response: it isn't proof of absence.
/// A caller acting on this snapshot must recheck its session after the await.
pub(crate) async fn registered_devices(
    net: &Net,
    identity: &[u8; 32],
) -> Result<Vec<RegisteredDevice>, Failure> {
    let reply = net.signed(Method::GET, "/v1/devices", None, &[]).await?;
    verify_reply(net, identity, &reply)
}

pub(super) fn verify_reply(
    net: &Net,
    identity: &[u8; 32],
    reply: &Reply,
) -> Result<Vec<RegisteredDevice>, Failure> {
    let own_id = net.device_id().ok_or(Failure::State)?;
    if reply.status != 200 {
        return Err(NetError::Unexpected.into());
    }
    Ok(verify_roster(
        reply.json()?,
        &net.client.cell().host,
        identity,
        &own_id,
        &net.subject_key(),
        unix_seconds(),
    )?)
}

fn verify_roster(
    rows: Vec<WireDevice>,
    home: &str,
    identity: &[u8; 32],
    own_id: &str,
    own_key: &[u8; 32],
    now: u64,
) -> Result<Vec<RegisteredDevice>, NetError> {
    {
        let mut ids = HashSet::with_capacity(rows.len());
        if !rows.iter().all(|row| {
            crate::link::address_host(&row.device_id) == Some(home)
                && ids.insert(row.device_id.as_str())
        }) || !ids.contains(own_id)
        {
            return Err(NetError::Unexpected);
        }
    }
    let mut keys = HashSet::with_capacity(rows.len());
    rows.into_iter()
        .map(|row| {
            let bytes = unb64url(&row.credential).ok_or(NetError::Unexpected)?;
            let signed = credential::verify(&bytes).map_err(|_| NetError::Unexpected)?;
            if signed.kind != Kind::Device
                || &signed.identity_key != identity
                || signed.not_after.is_some_and(|end| end <= now)
                || (row.device_id == own_id) != (&signed.subject_key == own_key)
                || !keys.insert(signed.subject_key)
            {
                return Err(NetError::Unexpected);
            }
            Ok(RegisteredDevice {
                device_id: row.device_id,
                subject_key: signed.subject_key,
                last_seen_at: row.last_seen_at,
            })
        })
        .collect()
}

impl Core {
    /// List registered devices, retaining only data safe for the host to draw.
    pub async fn devices(&self) -> Devices {
        match self.try_devices().await {
            Ok(devices) => Devices::Ok { devices },
            Err(Failure::Net(NetError::Unreachable)) => Devices::Unreachable,
            Err(Failure::Net(NetError::Refused { status: 429, .. })) => Devices::RateLimited,
            Err(Failure::Net(NetError::Refused {
                status: 401 | 403, ..
            })) => Devices::Refused,
            Err(_) => Devices::Failed,
        }
    }

    async fn try_devices(&self) -> Result<Vec<DeviceSummary>, Failure> {
        let (net, identity) = self
            .with_session(|session| Ok((Arc::clone(&session.net), session.identity)))
            .await?;
        let devices = registered_devices(&net, &identity).await?;
        self.with_session(|session| {
            if !Arc::ptr_eq(&session.net, &net) {
                return Err(Failure::State);
            }
            let own_id = net.device_id().ok_or(Failure::State)?;
            Ok(summaries(session.store.conn(), &own_id, devices)?)
        })
        .await
    }
}

fn summaries(
    conn: &Connection,
    own_id: &str,
    devices: Vec<RegisteredDevice>,
) -> Result<Vec<DeviceSummary>, StoreError> {
    let restrictions = leaves::quiet_all(conn)?;
    let mut name = conn.prepare_cached(
        "SELECT COALESCE((SELECT name FROM device_names WHERE device_id = ?1),
                         (SELECT device_name FROM account WHERE id = 1 AND device_id = ?1))",
    )?;
    let mut held = conn.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM pending_device_removals WHERE device_id = ?1)",
    )?;
    let mut result = Vec::with_capacity(devices.len());
    for device in devices {
        let stored: Option<String> = name.query_row([&device.device_id], |row| row.get(0))?;
        let removing: bool = held.query_row([&device.device_id], |row| row.get(0))?;
        result.push(DeviceSummary {
            this_device: device.device_id == own_id,
            device_id: device.device_id,
            name: stored.as_deref().and_then(clean_name),
            last_seen_at: device.last_seen_at,
            quiet: !removing
                && restrictions
                    .get(&device.subject_key)
                    .is_some_and(|reason| reason == "quiet"),
            removing,
        });
    }
    // A lost DELETE reply can hide the device even before the journal
    // confirms revocation. Keep showing it until exact removal settles.
    let mut pending = conn.prepare_cached(
        "SELECT r.device_id FROM pending_device_removals r WHERE NOT r.access_revoked OR EXISTS (
            SELECT 1 FROM leaf_commits l JOIN chats c ON l.chat_id = c.id
            WHERE l.leaf_key = r.leaf_key AND c.state IN ('active', 'stranded')
        ) ORDER BY r.device_id",
    )?;
    for item in pending.query_map([], |row| row.get::<_, String>(0))? {
        let id = item?;
        if result.iter().any(|device| device.device_id == id) {
            continue;
        }
        let stored: Option<String> = name.query_row([&id], |row| row.get(0))?;
        result.push(DeviceSummary {
            this_device: false,
            device_id: id,
            name: stored.as_deref().and_then(clean_name),
            last_seen_at: None,
            quiet: false,
            removing: true,
        });
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use ed25519_dalek::SigningKey;
    use serde_json::{Value, json};

    use super::*;
    use crate::codec::b64url;
    use crate::store::{Store, account, link};

    const HOME: &str = "cell.example";
    const PHONE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaa@cell.example";
    const LAPTOP: &str = "bbbbbbbbbbbbbbbbbbbbbbbbba@cell.example";
    const TABLET: &str = "ccccccccccccccccccccccccca@cell.example";
    const ACCOUNT: [u8; 32] = [1; 32];
    const SEEN: &str = "2000-02-29T12:34:56Z";
    const NOW: u64 = 1_000_000_000;

    fn key(seed: u8) -> [u8; 32] {
        SigningKey::from_bytes(&[seed; 32])
            .verifying_key()
            .to_bytes()
    }

    fn row(id: &str, subject: u8, seen: Value) -> Value {
        json!({
            "device_id": id,
            "credential": encoded(&ACCOUNT, subject, Kind::Device, None),
            "last_seen_at": seen,
        })
    }

    fn encoded(account: &[u8; 32], subject: u8, kind: Kind, end: Option<u64>) -> String {
        b64url(&credential::build(
            &SigningKey::from_bytes(account),
            &SigningKey::from_bytes(&[subject; 32]).verifying_key(),
            kind,
            end,
        ))
    }

    fn roster(rows: Value) -> Result<Vec<RegisteredDevice>, NetError> {
        verify_roster(
            serde_json::from_value(rows).map_err(|_| NetError::Unexpected)?,
            HOME,
            &key(1),
            LAPTOP,
            &key(3),
            NOW,
        )
    }

    #[test]
    fn linked_device_shows_the_encrypted_approver_name_and_marks_only_itself() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("flare.db"), &[9; 32]).unwrap();
        let conn = store.conn();
        account::insert(conn, "Account name", HOME, NOW).unwrap();
        account::set_device(conn, LAPTOP).unwrap();
        conn.execute("UPDATE account SET device_name = 'Laptop' WHERE id = 1", [])
            .unwrap();
        link::name_device(conn, PHONE, " Phone \u{202e} ").unwrap();
        let mut phone = row(PHONE, 2, json!(SEEN));
        phone["name"] = json!("Name from cell");
        let devices = roster(json!([
            phone,
            row(LAPTOP, 3, Value::Null),
            row(TABLET, 4, Value::Null),
        ]))
        .unwrap();
        assert_eq!(devices[0].subject_key, key(2));
        let shown = Devices::Ok {
            devices: summaries(conn, LAPTOP, devices).unwrap(),
        };
        assert_eq!(
            serde_json::to_value(shown).unwrap(),
            json!({"status": "ok", "devices": [
                {"deviceId": PHONE, "name": "Phone", "thisDevice": false, "lastSeenAt": 951_827_696u64, "quiet": false, "removing": false},
                {"deviceId": LAPTOP, "name": "Laptop", "thisDevice": true, "lastSeenAt": null, "quiet": false, "removing": false},
                {"deviceId": TABLET, "name": null, "thisDevice": false, "lastSeenAt": null, "quiet": false, "removing": false},
            ]}),
        );
    }

    #[test]
    fn malformed_or_wrong_account_rows_do_not_become_an_absent_device() {
        let local = row(LAPTOP, 3, Value::Null);
        let device = row(PHONE, 2, json!(SEEN));
        let mut missing_time = device.clone();
        missing_time.as_object_mut().unwrap().remove("last_seen_at");
        let mut bogus_signature = unb64url(device["credential"].as_str().unwrap()).unwrap();
        bogus_signature[credential::LEN - 1] ^= 1;
        let invalid = [
            missing_time,
            row(PHONE, 2, json!(951_827_696)),
            row(PHONE, 2, json!("2000-02-30T12:34:56Z")),
            row(
                "aaaaaaaaaaaaaaaaaaaaaaaaaa@different.example",
                2,
                Value::Null,
            ),
            row(LAPTOP, 2, Value::Null),
            row(PHONE, 3, Value::Null),
        ];
        for row in invalid {
            assert!(matches!(
                roster(json!([local, row])),
                Err(NetError::Unexpected)
            ));
        }
        for encoded in [
            b64url(&bogus_signature),
            encoded(&[7; 32], 2, Kind::Device, None),
            encoded(&ACCOUNT, 2, Kind::Agent, None),
            encoded(&ACCOUNT, 2, Kind::Device, Some(NOW)),
        ] {
            let mut row = device.clone();
            row["credential"] = json!(encoded);
            assert!(matches!(
                roster(json!([local, row])),
                Err(NetError::Unexpected)
            ));
        }
        assert!(matches!(roster(json!([device])), Err(NetError::Unexpected)));
        assert!(matches!(
            roster(json!([local, device, row(PHONE, 4, Value::Null)])),
            Err(NetError::Unexpected)
        ));
        assert!(matches!(
            roster(json!([local, device, row(TABLET, 2, Value::Null)])),
            Err(NetError::Unexpected)
        ));
    }
}
