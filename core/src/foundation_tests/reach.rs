//! Exercise two real-cell reconciliation edges: an already enrolled sibling
//! wins the first managed grant, and a cell restores one grant write behind
//! while unrelated contacts still need grants (keys.md K3, ARCHITECTURE.md D16).

use rusqlite::{Connection, params};

use super::{
    Cell, ContactChange, ContactToken, Registered, cache, direct, grant_count, member_id,
    peer_token,
};
use crate::codec::unb64url;
use crate::store::contacts;

#[tokio::test]
async fn incumbent_retires_its_f1_selector_even_if_the_sibling_minted_first() {
    let cell = Cell::start().await;
    let ana = Registered::original(&cell, "Ana", false).await;
    let ben = Registered::original(&cell, "Ben", false).await;
    // Raw fixture: a sibling already exists before the incumbent migrated.
    let laptop = Registered::sibling(&cell, &ana).await;
    let (_, ana_chat) = direct(&ana, &ben, Some(&laptop), false).await;
    let ben_id = member_id(&ben.identity);
    let old = ContactToken::generate(&cell.addr.host);
    crate::contacts::post_many(ana.net().await.as_ref(), &old)
        .await
        .unwrap();
    ana.core
        .with_session(|s| {
            s.save(|tx| {
                contacts::remember(tx, &ben.identity, &ana_chat)?;
                tx.execute(
                    "UPDATE contacts SET mine_selector = ?2, mine_secret = ?3, mine_registered = 1
                 WHERE id = ?1",
                    params![ben_id, old.selector, old.secret],
                )?;
                Ok(())
            })
        })
        .await
        .unwrap();

    let _ = laptop.core.register_reach().await;
    laptop.core.flush().await.unwrap();
    ben.core.drain().await.unwrap();
    assert_eq!(grant_count(&cell, &ana.identity), 2);
    let managed = peer_token(&ben.core, &member_id(&ana.identity)).await;
    assert_ne!(old.selector, managed.selector);
    assert_eq!(ben.probe_token(&old).await, 200);
    assert_eq!(ben.probe_token(&managed).await, 200);

    assert_eq!(ana.core.block_contact(&ben_id).await, ContactChange::Done);
    assert_eq!(grant_count(&cell, &ana.identity), 0);
    assert_eq!(ben.probe_token(&old).await, 401);
    assert_eq!(ben.probe_token(&managed).await, 401);
    assert!(ana.core.reach_ready_for_link().await);
}

#[tokio::test]
async fn a_regressed_slot_does_not_block_refresh_and_can_be_revoked_again() {
    let cell = Cell::start().await;
    let ana = Registered::original(&cell, "Ana", false).await;
    let one = Registered::original(&cell, "Ben", false).await;
    let two = Registered::original(&cell, "Cy", false).await;
    // Encounter the regressed slot first in the ordered refresh.
    let (regressed, fresh) = if member_id(&one.identity) < member_id(&two.identity) {
        (&one, &two)
    } else {
        (&two, &one)
    };
    direct(&ana, regressed, None, false).await;
    let _ = ana.core.register_reach().await;
    ana.core.flush().await.unwrap();
    regressed.core.drain().await.unwrap();
    let recipient_id = member_id(&regressed.identity);
    let ana_id = member_id(&ana.identity);
    let old = peer_token(&regressed.core, &ana_id).await;
    assert_eq!(
        ana.core.block_contact(&recipient_id).await,
        ContactChange::Done
    );
    assert_eq!(regressed.probe_token(&old).await, 401);

    // Restore exactly the token and version that preceded the block. Its
    // reservation already existed then and is unaffected by this rollback.
    let slot = ana
        .core
        .with_session(|s| Ok(s.reach_key()?.slot(&regressed.identity)))
        .await
        .unwrap();
    restore_pre_block(&cell, &ana.identity, &slot, &old);
    assert_eq!(regressed.probe_token(&old).await, 200);
    direct(&ana, fresh, None, false).await;
    drop(ana.core);
    let (restarted, _) = ana.install.open();
    let _ = restarted.register_reach().await;
    restarted.flush().await.unwrap();
    fresh.core.drain().await.unwrap();
    let new = peer_token(&fresh.core, &ana_id).await;
    assert_eq!(fresh.probe_token(&new).await, 200);
    assert_eq!(cache(&restarted, &recipient_id).await, (2, true));

    assert_eq!(
        restarted.block_contact(&recipient_id).await,
        ContactChange::Done
    );
    assert_eq!(regressed.probe_token(&old).await, 401);
    assert_eq!(fresh.probe_token(&new).await, 200);
}

#[tokio::test]
async fn a_sibling_mint_cannot_erase_a_pre_f2_block() {
    pre_f2_restriction_survives_sibling_mint(false).await;
}

#[tokio::test]
async fn a_sibling_mint_cannot_erase_a_pre_f2_removal() {
    pre_f2_restriction_survives_sibling_mint(true).await;
}

async fn pre_f2_restriction_survives_sibling_mint(removed: bool) {
    let cell = Cell::start().await;
    let ana = Registered::original(&cell, "Ana", false).await;
    let laptop = Registered::sibling(&cell, &ana).await;
    let ben = Registered::original(&cell, "Ben", false).await;
    let (_, id) = direct(&ana, &ben, Some(&laptop), false).await;
    let peer = member_id(&ben.identity);
    ana.core
        .with_session(|s| {
            s.save(|tx| {
                contacts::remember(tx, &ben.identity, &id)?;
                tx.execute(
                    "UPDATE contacts SET blocked = NOT ?2, removed = ?2 WHERE id = ?1",
                    params![peer, removed],
                )?;
                Ok(())
            })
        })
        .await
        .unwrap();
    let _ = laptop.core.register_reach().await;
    laptop.core.flush().await.unwrap();
    ben.core.drain().await.unwrap();
    let issued = peer_token(&ben.core, &member_id(&ana.identity)).await;
    assert_eq!(ben.probe_token(&issued).await, 200);

    drop(ana.core);
    let (restarted, _) = ana.install.open();
    let _ = restarted.register_reach().await;
    assert_eq!(ben.probe_token(&issued).await, 401);
    assert!(restarted.reach_ready_for_link().await);
    let row = restarted
        .with_session(|s| Ok(contacts::reach_by_id(s.store.conn(), &peer)?.unwrap()))
        .await
        .unwrap();
    assert_eq!(
        (row.generation, row.blocked, row.removed),
        (2, !removed, removed)
    );
}

#[tokio::test]
async fn permanent_capacity_refusal_does_not_stop_later_slot_reconciliation() {
    let cell = Cell::start().await;
    let ana = Registered::original(&cell, "Ana", false).await;
    let one = Registered::original(&cell, "Ben", false).await;
    let two = Registered::original(&cell, "Cy", false).await;
    let (early, later) = if member_id(&one.identity) < member_id(&two.identity) {
        (&one, &two)
    } else {
        (&two, &one)
    };
    direct(&ana, later, None, false).await;
    let _ = ana.core.register_reach().await;
    ana.core.flush().await.unwrap();
    later.core.drain().await.unwrap();
    let issued = peer_token(&later.core, &member_id(&ana.identity)).await;
    let laptop = Registered::sibling(&cell, &ana).await;
    Connection::open(cell.database())
        .unwrap()
        .execute(
            "UPDATE contact_reach_usage SET slots = 10000 WHERE identity_key = ?1",
            [ana.identity.as_slice()],
        )
        .unwrap();
    let slot = ana
        .core
        .with_session(|s| Ok(s.reach_key()?.slot(&later.identity)))
        .await
        .unwrap();
    let reply = laptop
        .net()
        .await
        .signed(
            reqwest::Method::PUT,
            &format!("/v1/contact-reach/{slot}"),
            Some(
                crate::net::Body::json(&serde_json::json!({"generation": 1, "action": "revoke"}))
                    .unwrap(),
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(reply.status, 200);

    direct(&ana, early, None, false).await;
    drop(ana.core);
    let (restarted, _) = ana.install.open();
    let _ = restarted.register_reach().await;
    let denied = restarted
        .with_session(|s| {
            Ok(contacts::reach_by_id(s.store.conn(), &member_id(&early.identity))?.unwrap())
        })
        .await
        .unwrap();
    assert!(denied.cap_limited && denied.pending.is_none());
    assert_eq!(
        cache(&restarted, &member_id(&later.identity)).await,
        (2, true)
    );
    assert_eq!(later.probe_token(&issued).await, 401);
}

#[tokio::test]
async fn removing_a_blocked_contact_fences_an_inflight_reopen_without_classifying_it() {
    let cell = Cell::start().await;
    let ana = Registered::original(&cell, "Ana", false).await;
    let laptop = Registered::sibling(&cell, &ana).await;
    super::own_group::admit(&ana.core, &laptop.core).await;
    let ben = Registered::original(&cell, "Ben", false).await;
    direct(&ana, &ben, Some(&laptop), false).await;
    let peer = member_id(&ben.identity);
    let _ = ana.core.register_reach().await;
    let _ = laptop.core.register_reach().await;
    assert_eq!(ana.core.block_contact(&peer).await, ContactChange::Done);
    ana.core.flush().await.unwrap();
    laptop.core.drain().await.unwrap();
    let _ = laptop.core.register_reach().await;
    assert_eq!(cache(&laptop.core, &peer).await, (2, true));

    assert_eq!(ana.core.remove_contact(&peer).await, ContactChange::Done);
    let slot = ana
        .core
        .with_session(|s| Ok(s.reach_key()?.slot(&ben.identity)))
        .await
        .unwrap();
    let old_reopen = laptop
        .net()
        .await
        .signed(
            reqwest::Method::PUT,
            &format!("/v1/contact-reach/{slot}"),
            Some(
                crate::net::Body::json(&serde_json::json!({"generation": 2, "action": "reopen"}))
                    .unwrap(),
            ),
            &[],
        )
        .await;
    assert!(
        matches!(old_reopen, Err(crate::session::Failure::Net(error)) if error.is(409, "reach_changed"))
    );
    ana.core.flush().await.unwrap();
    laptop.core.drain().await.unwrap();
    let _ = laptop.core.register_reach().await;
    assert_eq!(
        laptop.core.contact(&peer).await,
        crate::outcome::ContactResult::NotFound
    );
    let state: serde_json::Value = laptop
        .net()
        .await
        .signed(
            reqwest::Method::GET,
            &format!("/v1/contact-reach/{slot}"),
            None,
            &[],
        )
        .await
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(state["status"], "revoked");
    assert_eq!(state["generation"], 3);
}

fn restore_pre_block(cell: &Cell, owner: &[u8; 32], slot: &str, token: &ContactToken) {
    let mut conn = Connection::open(cell.database()).unwrap();
    let tx = conn.transaction().unwrap();
    tx.execute(
        "INSERT INTO contact_tokens(selector, secret_hash, identity_key, uses)
         VALUES (?1, ?2, ?3, 'many')",
        params![
            token.selector,
            unb64url(&token.secret_hash()).unwrap(),
            owner.as_slice()
        ],
    )
    .unwrap();
    assert_eq!(
        tx.execute(
            "UPDATE contact_reach SET status = 'live', generation = 1, selector = ?3
         WHERE identity_key = ?1 AND slot = ?2 AND status = 'revoked' AND generation = 2",
            params![owner.as_slice(), unb64url(slot).unwrap(), token.selector],
        )
        .unwrap(),
        1
    );
    tx.commit().unwrap();
}
