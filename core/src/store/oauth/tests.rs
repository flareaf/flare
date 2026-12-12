//! Real-store OAuth lifecycle and ordering checks (docs/guidelines/envelopes.md
//! E2; agents.md A2–A4; RFC 7636, 7009, 8707).

use std::sync::Barrier;
use std::thread;

use super::*;
use crate::codec::sha256;
use crate::store::Store;

const AUDIENCE: Audience<'_> = Audience {
    agent_id: "agent@cell.example",
    resource: "https://host.example/mcp",
};
const CLIENT: Client<'_> = Client {
    audience: AUDIENCE,
    id: "https://app.example/client.json",
};
const REDIRECT: &str = "https://app.example/callback?source=flare";
const CODE: &str = "LX-ZLJruTCVUlC2SnfNjooNQJQjD3vhOA5gmO0NiHL8";
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";

fn code() -> Code<'static> {
    Code {
        hash: sha256(CODE.as_bytes()),
        redirect_uri: REDIRECT,
        challenge: sha256(VERIFIER.as_bytes()),
    }
}

fn pair(access: &str, refresh: &str, access_until: u64) -> NewTokens {
    NewTokens {
        access_hash: sha256(access.as_bytes()),
        refresh_hash: sha256(refresh.as_bytes()),
        access_until,
    }
}

fn consume(
    conn: &Connection,
    client: Client<'_>,
    code: Code<'_>,
    now: u64,
) -> Result<bool, StoreError> {
    write(conn, |tx| consume_code(tx, client, code, now))
}

#[test]
fn rejected_exchanges_do_not_spend_the_code_and_mint_failure_rolls_back() -> Result<(), StoreError>
{
    let dir = tempfile::tempdir().map_err(|_| StoreError::Db)?;
    let store = Store::open(&dir.path().join("agent.sqlite"), &[3; 32])?;
    let conn = store.conn();
    save_code(conn, CLIENT, code(), 100, 160)?;
    for binding in [
        Client {
            id: "https://app.example/other-client.json",
            ..CLIENT
        },
        Client {
            audience: Audience {
                resource: "https://host.example/other",
                ..AUDIENCE
            },
            ..CLIENT
        },
        Client {
            audience: Audience {
                agent_id: "other@cell.example",
                ..AUDIENCE
            },
            ..CLIENT
        },
    ] {
        assert!(!consume(conn, binding, code(), 120)?);
    }
    assert!(!consume(
        conn,
        CLIENT,
        Code {
            redirect_uri: "https://app.example/callback?source=other",
            ..code()
        },
        120
    )?);
    assert!(!consume(
        conn,
        CLIENT,
        Code {
            challenge: sha256(b"wrong verifier"),
            ..code()
        },
        120
    )?);
    let result = write(conn, |tx| {
        assert!(consume_code(tx, CLIENT, code(), 120)?);
        // Duplicate token hashes make the actual SQLite insert fail.
        issue(
            tx,
            CLIENT,
            "family",
            pair("duplicate", "duplicate", 250),
            120,
        )
    });
    assert!(result.is_err());
    write(conn, |tx| {
        assert!(consume_code(tx, CLIENT, code(), 120)?);
        issue(tx, CLIENT, "family", pair("access", "refresh", 250), 120)
    })?;
    assert!(!consume(conn, CLIENT, code(), 120)?);
    save_code(conn, CLIENT, code(), 300, 360)?;
    assert!(!consume(conn, CLIENT, code(), 360)?);
    Ok(())
}

fn rotate_to(
    conn: &Connection,
    client: Client<'_>,
    refresh: &str,
    replacement: NewTokens,
    now: u64,
) -> Result<bool, StoreError> {
    write(conn, |tx| {
        let Some(family) = rotate(tx, client, &sha256(refresh.as_bytes()))? else {
            return Ok(false);
        };
        issue(tx, client, &family, replacement, now)?;
        Ok(true)
    })
}

#[test]
fn competing_valid_refreshes_burn_only_their_family() -> Result<(), StoreError> {
    let dir = tempfile::tempdir().map_err(|_| StoreError::Db)?;
    let path = dir.path().join("agent.sqlite");
    let store = Store::open(&path, &[3; 32])?;
    let competitor = Store::open(&path, &[3; 32])?;
    let conn = store.conn();
    write(conn, |tx| {
        issue(
            tx,
            CLIENT,
            "family-a",
            pair("access-a", "refresh-a", 150),
            100,
        )?;
        issue(
            tx,
            CLIENT,
            "family-b",
            pair("access-b", "refresh-b", 250),
            100,
        )
    })?;
    // A renewed credential can keep using an existing refresh token after
    // the previous credential's access cutoff; refresh has no frozen TTL.
    assert!(rotate_to(
        conn,
        CLIENT,
        "refresh-a",
        pair("access-next", "refresh-next", 250),
        151
    )?);
    for binding in [
        Client {
            id: "https://app.example/other-client.json",
            ..CLIENT
        },
        Client {
            audience: Audience {
                resource: "https://other.example/mcp",
                ..AUDIENCE
            },
            ..CLIENT
        },
    ] {
        assert!(!rotate_to(
            conn,
            binding,
            "refresh-a",
            pair("wrong-access", "wrong-refresh", 275),
            160
        )?);
    }
    assert!(check(conn, AUDIENCE, &sha256(b"access-next"), 160)?.is_some());

    let barrier = Barrier::new(2);
    let (first, second) = thread::scope(|scope| -> Result<_, StoreError> {
        let barrier = &barrier;
        let other = scope.spawn(move || {
            barrier.wait();
            rotate_to(
                competitor.conn(),
                CLIENT,
                "refresh-next",
                pair("access-one", "refresh-one", 300),
                200,
            )
        });
        barrier.wait();
        let local = rotate_to(
            conn,
            CLIENT,
            "refresh-next",
            pair("access-two", "refresh-two", 300),
            200,
        );
        Ok((other.join().map_err(|_| StoreError::Db)??, local?))
    })?;
    assert_ne!(first, second);
    for invalidated in ["access-next", "access-one", "access-two"] {
        assert!(check(conn, AUDIENCE, &sha256(invalidated.as_bytes()), 201)?.is_none());
    }
    assert_eq!(
        check(conn, AUDIENCE, &sha256(b"access-b"), 201)?,
        Some((CLIENT.id.into(), "family-b".into()))
    );
    Ok(())
}

#[test]
fn only_digests_are_durable_and_revoke_is_exact() -> Result<(), StoreError> {
    let dir = tempfile::tempdir().map_err(|_| StoreError::Db)?;
    let path = dir.path().join("agent.sqlite");
    let store = Store::open(&path, &[3; 32])?;
    save_code(store.conn(), CLIENT, code(), 100, 160)?;
    let access = "fha_LX-ZLJruTCVUlC2SnfNjooNQJQjD3vhOA5gmO0NiHL8";
    let refresh = "fhr_LX-ZLJruTCVUlC2SnfNjooNQJQjD3vhOA5gmO0NiHL8";
    write(store.conn(), |tx| {
        issue(tx, CLIENT, "family", pair(access, refresh, 200), 100)
    })?;
    drop(store);

    let store = Store::open(&path, &[3; 32])?;
    let conn = store.conn();
    assert_eq!(
        conn.query_row::<[u8; 32], _, _>("SELECT code_hash FROM oauth_codes", [], |row| row
            .get(0))?,
        sha256(CODE.as_bytes())
    );
    assert_eq!(
        conn.query_row::<[u8; 32], _, _>(
            "SELECT token_hash FROM oauth_tokens WHERE access_until IS NOT NULL",
            [],
            |row| row.get(0)
        )?,
        sha256(access.as_bytes())
    );
    assert_eq!(
        conn.query_row::<[u8; 32], _, _>(
            "SELECT token_hash FROM oauth_tokens WHERE access_until IS NULL",
            [],
            |row| row.get(0)
        )?,
        sha256(refresh.as_bytes())
    );
    assert!(check(conn, AUDIENCE, &sha256(access.as_bytes()), 199)?.is_some());
    assert!(check(conn, AUDIENCE, &sha256(access.as_bytes()), 200)?.is_none());
    assert!(check(conn, AUDIENCE, &sha256(refresh.as_bytes()), 120)?.is_none());
    let other = Audience {
        resource: "https://host.example/another-mcp",
        ..AUDIENCE
    };
    assert!(check(conn, other, &sha256(access.as_bytes()), 199)?.is_none());
    assert!(has_live_client(conn, CLIENT.id, 199)?);
    assert!(!has_live_client(conn, CLIENT.id, 200)?);
    assert!(!has_live_client(
        conn,
        "https://app.example/other-client.json",
        199
    )?);

    revoke(conn, CLIENT, &sha256(b"unknown"), 120)?;
    revoke(
        conn,
        Client {
            id: "https://app.example/other-client.json",
            ..CLIENT
        },
        &sha256(refresh.as_bytes()),
        120,
    )?;
    assert!(check(conn, AUDIENCE, &sha256(access.as_bytes()), 120)?.is_some());
    revoke(conn, CLIENT, &sha256(refresh.as_bytes()), 120)?;
    assert!(check(conn, AUDIENCE, &sha256(access.as_bytes()), 120)?.is_none());
    assert!(!rotate_to(
        conn,
        CLIENT,
        refresh,
        pair("late-access", "late-refresh", 250),
        120
    )?);
    Ok(())
}

#[test]
fn sign_out_clears_grants_and_restarts_the_status_throttle() -> Result<(), StoreError> {
    let dir = tempfile::tempdir().map_err(|_| StoreError::Db)?;
    let store = Store::open(&dir.path().join("agent.sqlite"), &[3; 32])?;
    let conn = store.conn();
    assert!(record_usage(conn, "app.example", 100, true)?);
    assert!(!record_usage(conn, "app.example", 699, false)?);
    assert!(record_usage(conn, "app.example", 700, false)?);
    assert!(!record_usage(conn, "app.example", 701, false)?);
    assert!(record_usage(conn, "app.example", 702, true)?);
    save_code(conn, CLIENT, code(), 702, 762)?;
    write(conn, |tx| {
        issue(tx, CLIENT, "family", pair("access", "refresh", 900), 702)
    })?;
    write(conn, |tx| clear(tx))?;
    assert!(!consume(conn, CLIENT, code(), 703)?);
    assert!(check(conn, AUDIENCE, &sha256(b"access"), 703)?.is_none());
    assert!(!has_live_client(conn, CLIENT.id, 703)?);
    assert!(record_usage(conn, "app.example", 703, false)?);
    Ok(())
}
