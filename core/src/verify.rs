//! Manual safety numbers and scan verification (ARCHITECTURE.md §4;
//! wireframe 3.7; docs/guidelines/envelopes.md E3; docs/guidelines/keys.md K4).

use sha2::{Digest, Sha512};

use crate::clock::unix_seconds;
use crate::codec::{b64url, unb64url};
use crate::engine::Core;
use crate::invites::qr;
use crate::outcome::{Event, MarkVerified, SafetyNumber, SafetyNumberResult, Verification};
use crate::session::Failure;
use crate::store::contacts::{self, ContactRow};

const PREFIX: &[u8] = b"flare safety number v1\0";
const ITERATIONS: usize = 5200;
const PAYLOAD: &str = "flare-sn:1:";

pub(crate) fn verification(row: &ContactRow) -> Verification {
    Verification::for_contact(
        row.verified_key.as_deref() == Some(row.identity.as_slice()),
        row.auto_verified,
        row.key_changed,
    )
}

fn fingerprint(key: &[u8; 32]) -> [u8; 64] {
    let mut digest: [u8; 64] = Sha512::new()
        .chain_update(PREFIX)
        .chain_update(key)
        .finalize()
        .into();
    for _ in 0..ITERATIONS {
        digest = Sha512::new()
            .chain_update(digest)
            .chain_update(key)
            .finalize()
            .into();
    }
    digest
}

fn half(print: &[u8; 64]) -> String {
    use std::fmt::Write as _;

    let mut half = String::with_capacity(30);
    for chunk in print[..30].chunks_exact(5) {
        let value = chunk.iter().fold(0u64, |n, b| (n << 8) | u64::from(*b));
        let _ = write!(half, "{:05}", value % 100_000);
    }
    half
}

fn grouped(mine: &[u8; 64], theirs: &[u8; 64]) -> Vec<String> {
    let a = half(mine);
    let b = half(theirs);
    let halves = if a <= b { [a, b] } else { [b, a] };
    halves
        .iter()
        .flat_map(|half| (0..30).step_by(5).map(move |i| half[i..i + 5].to_owned()))
        .collect()
}

fn payload(mine: &[u8; 64], theirs: &[u8; 64]) -> String {
    let mut bytes = [0; 64];
    bytes[..32].copy_from_slice(&mine[..32]);
    bytes[32..].copy_from_slice(&theirs[..32]);
    format!("{PAYLOAD}{}", b64url(&bytes))
}

fn scanned_matches(text: &str, mine: &[u8; 32], theirs: &[u8; 32]) -> bool {
    let Some(encoded) = text.strip_prefix(PAYLOAD).filter(|s| s.len() == 86) else {
        return false;
    };
    let Some(decoded) = unb64url(encoded).filter(|bytes| bytes.len() == 64) else {
        return false;
    };
    let peer = fingerprint(theirs);
    let own = fingerprint(mine);
    decoded
        .iter()
        .zip(peer[..32].iter().chain(&own[..32]))
        .fold(0, |diff, (a, b)| diff | (a ^ b))
        == 0
}

impl Core {
    /// See and compare both identity keys without exposing either key over IPC.
    pub async fn safety_number(&self, contact_id: &str) -> SafetyNumberResult {
        self.with_session(|session| {
            let Some(row) = contacts::row_by_id(session.store.conn(), contact_id)? else {
                return Ok(SafetyNumberResult::NotFound);
            };
            let mine = fingerprint(&session.identity);
            let theirs = fingerprint(&row.identity);
            let qr = qr(&payload(&mine, &theirs)).ok_or(Failure::State)?;
            Ok(SafetyNumberResult::Ok {
                safety: SafetyNumber {
                    verification: verification(&row),
                    contact_id: row.id,
                    name: row.name,
                    groups: grouped(&mine, &theirs),
                    qr,
                },
            })
        })
        .await
        .unwrap_or(SafetyNumberResult::Failed)
    }

    /// A comparison made by reading out the number or scanning the other device.
    pub async fn mark_verified(&self, contact_id: &str, scanned: Option<&str>) -> MarkVerified {
        let result = self
            .with_session(|session| {
                let Some(row) = contacts::row_by_id(session.store.conn(), contact_id)? else {
                    return Ok(MarkVerified::NotFound);
                };
                if let Some(text) = scanned
                    && !scanned_matches(text, &session.identity, &row.identity)
                {
                    return Ok(MarkVerified::Mismatch);
                }
                session.save(|tx| {
                    contacts::handles::clear_changed(tx, contact_id)?;
                    contacts::set_verified(tx, contact_id, &row.identity, unix_seconds())
                })?;
                Ok(MarkVerified::Verified)
            })
            .await
            .unwrap_or(MarkVerified::Failed);
        if result == MarkVerified::Verified {
            self.inner.wake.notify_one();
            self.emit(Event::ChatsChanged);
        }
        result
    }

    pub async fn unmark_verified(&self, contact_id: &str) -> MarkVerified {
        let result = self
            .with_session(|session| {
                if contacts::by_id(session.store.conn(), contact_id)?.is_none() {
                    return Ok(MarkVerified::NotFound);
                }
                session.save(|tx| contacts::clear_verified(tx, contact_id))?;
                Ok(MarkVerified::Unverified)
            })
            .await
            .unwrap_or(MarkVerified::Failed);
        if result == MarkVerified::Unverified {
            self.emit(Event::ChatsChanged);
        }
        result
    }

    /// The text this device's QR encodes. Not part of the webview bridge.
    pub async fn safety_payload(&self, contact_id: &str) -> Option<String> {
        self.with_session(|session| {
            Ok(contacts::row_by_id(session.store.conn(), contact_id)?
                .map(|row| payload(&fingerprint(&session.identity), &fingerprint(&row.identity))))
        })
        .await
        .ok()
        .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_number_is_the_same_from_both_sides() {
        let a = fingerprint(&[11; 32]);
        let b = fingerprint(&[19; 32]);
        assert_eq!(grouped(&a, &b), grouped(&b, &a));
    }

    #[test]
    fn the_number_has_sixty_digits() {
        let groups = grouped(&fingerprint(&[2; 32]), &fingerprint(&[3; 32]));
        assert_eq!(groups.len(), 12);
        assert!(
            groups
                .iter()
                .all(|group| group.len() == 5 && group.bytes().all(|b| b.is_ascii_digit()))
        );
    }

    #[test]
    fn a_fixed_pair_gives_a_fixed_number() {
        let groups = grouped(&fingerprint(&[1; 32]), &fingerprint(&[2; 32]));
        assert_eq!(
            groups.concat(),
            "351838073428644776333701974749819658482088364827635548667984"
        );
    }

    #[test]
    fn a_payload_matches_only_the_right_pair() {
        let mine = [1; 32];
        let other = [2; 32];
        let scan = payload(&fingerprint(&other), &fingerprint(&mine));
        assert!(scanned_matches(&scan, &mine, &other));
        assert!(!scanned_matches(&scan, &other, &mine));
        assert!(!scanned_matches(&scan, &mine, &[3; 32]));
        assert!(!scanned_matches("flare-sn:2:bad", &mine, &other));
        assert!(!scanned_matches(&scan[..scan.len() - 1], &mine, &other));
    }
}
