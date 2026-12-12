//! The newest valid card of each agent this device has met, for display
//! only. Authorization checks the current MLS state, not these rows
//! (docs/guidelines/envelopes.md E2, E4; docs/guidelines/agents.md A3).

use rusqlite::{Connection, Row, params, types::ValueRef};

use super::StoreError;
use crate::agent_card::{AgentCard, verify};

pub fn keep(
    conn: &Connection,
    card: &AgentCard,
    bytes: &[u8],
    now: u64,
) -> Result<bool, StoreError> {
    let expires_at = i64::try_from(card.expires_at).map_err(|_| StoreError::Db)?;
    let seen_at = i64::try_from(now).map_err(|_| StoreError::Db)?;
    if verify(bytes).map_err(|_| StoreError::Db)? != *card {
        return Err(StoreError::Db);
    }
    let agent_key = card.agent_key().map_err(|_| StoreError::Db)?;
    let sponsor = card.sponsor_key().map_err(|_| StoreError::Db)?;
    let kept = conn.execute(
        "INSERT INTO agent_cards (agent_key, sponsor, card, expires_at, seen_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (agent_key) DO UPDATE SET
             sponsor = excluded.sponsor, card = excluded.card,
             expires_at = excluded.expires_at, seen_at = excluded.seen_at
         WHERE excluded.expires_at > agent_cards.expires_at",
        params![
            agent_key.as_slice(),
            sponsor.as_slice(),
            bytes,
            expires_at,
            seen_at
        ],
    )?;
    Ok(kept != 0)
}

pub fn get(conn: &Connection, agent_key: &[u8; 32]) -> Result<Option<AgentCard>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT agent_key, sponsor, card, expires_at FROM agent_cards WHERE agent_key = ?1",
    )?;
    let mut rows = stmt.query([agent_key.as_slice()])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    verified_row(row)
}

fn verified_row(row: &Row<'_>) -> Result<Option<AgentCard>, StoreError> {
    let (
        ValueRef::Blob(agent_key),
        ValueRef::Blob(sponsor),
        ValueRef::Blob(bytes),
        ValueRef::Integer(expires_at),
    ) = (
        row.get_ref(0)?,
        row.get_ref(1)?,
        row.get_ref(2)?,
        row.get_ref(3)?,
    )
    else {
        return Ok(None);
    };
    let Ok(card) = verify(bytes) else {
        return Ok(None);
    };
    if !matches!(card.agent_key(), Ok(key) if key.as_slice() == agent_key)
        || !matches!(card.sponsor_key(), Ok(key) if key.as_slice() == sponsor)
        || i64::try_from(card.expires_at) != Ok(expires_at)
    {
        return Ok(None);
    }
    Ok(Some(card))
}

#[cfg(test)]
mod tests {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use ed25519_dalek::SigningKey;

    use super::*;
    use crate::agent_card::{AiLine, CardError, Role, sign};
    use crate::store::schema::migrate;

    fn database() -> Result<Connection, StoreError> {
        let mut conn = Connection::open_in_memory()?;
        migrate(&mut conn)?;
        Ok(conn)
    }

    fn card(
        sponsor: &SigningKey,
        agent_key: &[u8; 32],
        label: &str,
        expires_at: u64,
    ) -> Result<(AgentCard, Vec<u8>), CardError> {
        let card = AgentCard {
            v: 1,
            agent_key: URL_SAFE_NO_PAD.encode(agent_key),
            sponsor: URL_SAFE_NO_PAD.encode(sponsor.verifying_key().to_bytes()),
            label: label.into(),
            host: "Workstation".into(),
            ai: AiLine {
                name: "Model".into(),
                vendor: "Vendor".into(),
                proven_url: None,
            },
            roles: vec![Role::Read],
            chats: Vec::new(),
            expires_at,
        };
        let bytes = sign(sponsor, &card)?;
        Ok((card, bytes))
    }

    #[test]
    fn only_a_later_signed_expiry_replaces_the_display_card() -> Result<(), StoreError> {
        let conn = database()?;
        let sponsor = SigningKey::from_bytes(&[1; 32]);
        let key = [2; 32];
        let make =
            |label, expires_at| card(&sponsor, &key, label, expires_at).map_err(|_| StoreError::Db);
        let (older, older_bytes) = make("Original", 4_102_444_799)?;
        let (newer, newer_bytes) = make("Renewed", 4_102_444_800)?;
        let (same, same_bytes) = make("Conflicting name", newer.expires_at)?;
        keep(&conn, &older, &older_bytes, 1)?;
        keep(&conn, &newer, &newer_bytes, 2)?;
        keep(&conn, &same, &same_bytes, 3)?;
        keep(&conn, &older, &older_bytes, 4)?;

        assert_eq!(get(&conn, &key)?, Some(newer));
        Ok(())
    }

    #[test]
    fn bad_signatures_and_wrong_indexes_are_absent_from_display() -> Result<(), StoreError> {
        let conn = database()?;
        let sponsor = SigningKey::from_bytes(&[1; 32]);
        let sponsor_key = sponsor.verifying_key().to_bytes();
        let key = [2; 32];
        let wrong_key = [3; 32];
        let wrong_sponsor = [4; 32];
        let (card, bytes) = card(&sponsor, &key, "Agent", 90).map_err(|_| StoreError::Db)?;
        let mut corrupt = bytes.clone();
        if let Some(last) = corrupt.last_mut() {
            *last ^= 1;
        }
        for (subject, owner, signed, expires_at) in [
            (wrong_key, sponsor_key, bytes.as_slice(), 90),
            (key, wrong_sponsor, bytes.as_slice(), 90),
            (key, sponsor_key, bytes.as_slice(), 91),
            (key, sponsor_key, corrupt.as_slice(), 90),
        ] {
            keep(&conn, &card, &bytes, 1)?;
            conn.execute(
                "UPDATE agent_cards SET agent_key = ?1, sponsor = ?2, card = ?3, expires_at = ?4",
                params![subject.as_slice(), owner.as_slice(), signed, expires_at],
            )?;
            assert_eq!(get(&conn, &subject)?, None);
            conn.execute("DELETE FROM agent_cards", [])?;
        }
        Ok(())
    }

    #[test]
    fn unsigned_expiry_outside_sqlite_range_cannot_replace_a_card() -> Result<(), StoreError> {
        let conn = database()?;
        let sponsor = SigningKey::from_bytes(&[1; 32]);
        let key = [2; 32];
        let (valid, bytes) = card(&sponsor, &key, "Trusted", 90).map_err(|_| StoreError::Db)?;
        let (overflow, overflow_bytes) =
            card(&sponsor, &key, "Overflow", u64::MAX).map_err(|_| StoreError::Db)?;
        keep(&conn, &valid, &bytes, 1)?;
        assert!(matches!(
            keep(&conn, &overflow, &overflow_bytes, 2),
            Err(StoreError::Db)
        ));
        assert_eq!(get(&conn, &key)?, Some(valid));
        Ok(())
    }
}
