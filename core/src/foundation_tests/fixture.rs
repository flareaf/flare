//! Real-cell fixtures for D5, K1–K3 and E4. Register by the actual wire
//! protocol without baking the unfinished device-link UX into these tests.

use std::sync::Arc;

use openmls::prelude::{KeyPackage, MlsGroup};
use reqwest::Method;
use serde_json::{Value, json};

use crate::Core;
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::{b64url, new_id, random, unb64url};
use crate::invite::{self, Code};
use crate::mls::{self, Change, Commit};
use crate::net::Body;
use crate::outcome::{Accept, ChatKind, MarkVerified, Messages, Send};
use crate::session::Net;
use crate::store::account::{self, KeyPackageRow};
use crate::store::chats::{self, NewChat};
use crate::support::people::invite_link;
use crate::support::{Cell, Device};
use crate::tokens::{ContactToken, delivery_token_hash, key_package_ref};
use crate::vault::Vault;

pub(super) struct Registered {
    pub install: Device,
    pub core: Core,
    pub identity: [u8; 32],
    pub subject: [u8; 32],
}

impl Registered {
    pub async fn original(cell: &Cell, name: &str, legacy: bool) -> Self {
        Self::register(cell, name, None, legacy).await
    }

    pub async fn sibling(cell: &Cell, owner: &Self) -> Self {
        Self::register(cell, "Second device", Some(owner), false).await
    }

    async fn register(cell: &Cell, name: &str, owner: Option<&Self>, legacy: bool) -> Self {
        let install = Device::new(&cell.addr);
        let (core, _) = install.open();
        let mut vault = Vault::generate();
        let own_id = if let Some(owner) = owner {
            let sibling = owner.core.read_vault().await.unwrap().unwrap();
            vault.identity = sibling.identity;
            owner.core.ensure_own_group().await.unwrap();
            Some(owner.own_id().await)
        } else {
            None
        };
        let identity = vault.identity.verifying_key().to_bytes();
        let subject = vault.device.verifying_key().to_bytes();
        let writer = core.try_writer().await.unwrap();
        core.write_vault(&vault, &writer).await.unwrap();
        let mut session = core.start_account(&vault, name, &writer).unwrap();
        let rows = if legacy {
            let (bytes, mls_ref) = session.mls.test_legacy_key_package().unwrap();
            let row = KeyPackageRow {
                server_ref: key_package_ref(&bytes, &cell.addr.host),
                mls_ref,
                bytes,
                last_resort: false,
                withdrawn: false,
                created_at: unix_seconds(),
            };
            session
                .save(|tx| account::key_package_insert(tx, &row, row.created_at))
                .unwrap();
            vec![row]
        } else {
            account::key_packages_waiting(session.store.conn())
                .unwrap()
                .into_iter()
                .filter(|row| !row.last_resort)
                .collect()
        };
        let packages: Vec<_> = rows.iter().map(|row| b64url(&row.bytes)).collect();
        let device = json!({ "credential": b64url(&session.mls.envelope().unwrap()), "key_packages": packages });
        let (path, body) = if own_id.is_some() {
            ("/v1/devices", device)
        } else {
            (
                "/v1/accounts",
                json!({"identity_key": b64url(&identity), "device": device}),
            )
        };
        let reply = session
            .net
            .client
            .signed(
                &session.net.registration_signer(),
                Method::POST,
                path,
                Some(Body::json(&body).unwrap()),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(reply.status, 201);
        let registered: Value = reply.json().unwrap();
        let id = registered["device_id"].as_str().unwrap();
        let cell_info: Value = session
            .net
            .client
            .get("/v1/cell")
            .await
            .unwrap()
            .json()
            .unwrap();
        let server = cell_info["server"].as_str().unwrap();
        let uploaded: Vec<_> = rows.into_iter().map(|row| row.server_ref).collect();
        session
            .save(|tx| {
                account::set_device(tx, id)?;
                account::set_server(tx, server, std::slice::from_ref(&cell.addr.host))?;
                account::key_packages_uploaded(tx, &uploaded)?;
                if let Some(own_id) = own_id {
                    tx.execute(
                        "INSERT INTO own_group (singleton, group_id) VALUES (1, ?1)",
                        [own_id],
                    )?;
                }
                Ok(())
            })
            .unwrap();
        Self {
            install,
            core,
            identity,
            subject,
        }
    }

    pub(super) async fn net(&self) -> Arc<Net> {
        self.core
            .with_session(|session| Ok(session.net.clone()))
            .await
            .unwrap()
    }

    pub async fn own_id(&self) -> String {
        self.core
            .with_session(|s| {
                Ok(s.store
                    .conn()
                    .query_row("SELECT group_id FROM own_group", [], |r| r.get(0))
                    .map_err(crate::store::StoreError::from)?)
            })
            .await
            .unwrap()
    }

    pub async fn chat(&self, group_id: &str) -> String {
        self.core
            .with_session(|s| Ok(chats::by_group(s.store.conn(), group_id)?.unwrap().id))
            .await
            .unwrap()
    }

    pub async fn group(&self, group_id: &str) -> MlsGroup {
        self.core
            .with_session(|s| {
                let chat = chats::by_group(s.store.conn(), group_id)?.unwrap();
                Ok(s.mls.load_group(&chat.mls_group_id)?.unwrap())
            })
            .await
            .unwrap()
    }

    pub async fn send(&self, chat_id: &str, text: &str) {
        assert!(matches!(
            self.core.send(chat_id, text.into()).await,
            Send::Queued { .. }
        ));
        self.core.flush().await.unwrap();
    }

    pub async fn message_identity(&self, chat_id: &str, text: &str) -> Option<(String, String)> {
        let Messages::Ok { messages, .. } = self.core.messages(chat_id, None, None).await else {
            return None;
        };
        messages
            .into_iter()
            .find(|m| m.text == text)
            .map(|m| (m.id, m.cursor))
    }

    pub async fn probe_token(&self, token: &ContactToken) -> u16 {
        let net = self.net().await;
        net.client
            .bearer(
                Method::POST,
                "/v1/key-packages/claim",
                &token.text(),
                None,
                &[],
            )
            .await
            .map_or_else(|err| err.status().unwrap(), |reply| reply.status)
    }

    pub async fn own_reference_status(&self, group_id: &str) -> u16 {
        self.net()
            .await
            .signed(
                Method::GET,
                &format!("/v1/groups/{group_id}/self-reference"),
                None,
                &[],
            )
            .await
            .map_or_else(
                |error| match error {
                    crate::session::Failure::Net(net) => net.status().unwrap(),
                    _ => panic!("signed lookup failed"),
                },
                |reply| reply.status,
            )
    }
}

/// Match the actual contact-grant path before making a room by member id.
pub(super) async fn verified_peer(sponsor: &Registered, member: &Registered) -> String {
    let a = crate::member_id(&sponsor.identity);
    let b = crate::member_id(&member.identity);
    let invite = invite_link(&member.core, false).await;
    assert!(matches!(
        sponsor.core.accept(&invite).await,
        Accept::Started { .. }
    ));
    member.core.drain().await.unwrap();
    let _ = member.core.register_reach().await;
    member.core.flush().await.unwrap();
    sponsor.core.drain().await.unwrap();
    for (here, there, here_id, there_id) in [
        (&sponsor.core, &member.core, &a, &b),
        (&member.core, &sponsor.core, &b, &a),
    ] {
        let scan = there.safety_payload(here_id).await.unwrap();
        assert_eq!(
            here.mark_verified(there_id, Some(&scan)).await,
            MarkVerified::Verified
        );
    }
    b
}

/// Keep the original id and ordering. A legacy fixture really has no
/// GroupContext extensions, advertises the F0 leaves and joins via Welcome.
pub(super) async fn direct(
    creator: &Registered,
    peer: &Registered,
    sibling: Option<&Registered>,
    legacy: bool,
) -> (String, String) {
    let net = creator.net().await;
    let Code::Contact { token, .. } = invite::read(&invite_link(&peer.core, false).await) else {
        panic!("contact invite");
    };
    let peer_package = claim(&net, Some(&token)).await;
    let own_package = if sibling.is_some() {
        Some(claim(&net, None).await)
    } else {
        None
    };
    let host = &net.client.cell().host;
    let member_ref = key_package_ref(&random::<32>(), host);
    let (mut group, token0, chat_id) = creator
        .core
        .with_session(|s| {
            let group = if legacy {
                s.mls.test_create_legacy()?
            } else {
                s.mls.create_group(None, &member_ref)?
            };
            let token0 = s.mls.token(&group)?;
            let chat_id = new_id();
            s.save(|tx| {
                chats::insert(
                    tx,
                    &NewChat {
                        id: &chat_id,
                        mls_group_id: group.group_id().as_slice(),
                        group_id: None,
                        peer_identity: Some(&peer.identity),
                        name_from_invite: None,
                        kind: ChatKind::Person,
                    },
                    unix_millis(),
                )
            })?;
            Ok((group, token0, chat_id))
        })
        .await
        .unwrap();
    let created: Value = net
        .signed(
            Method::POST,
            "/v1/groups",
            Some(
                Body::json(&json!({
                    "delivery_token_hash": delivery_token_hash(&token0), "member_ref": member_ref,
                }))
                .unwrap(),
            ),
            &[],
        )
        .await
        .unwrap()
        .json()
        .unwrap();
    let id = created["group_id"].as_str().unwrap();
    let body = creator
        .core
        .with_session(|s| {
            let mut refs = vec![key_package_ref(&peer_package, host)];
            let commit = if legacy {
                assert!(own_package.is_none());
                let peer_package = s.mls.test_claim_legacy(&peer_package, &peer.identity)?;
                s.mls.test_add_legacy(&mut group, peer_package)?
            } else {
                let mut adds: Vec<(KeyPackage, String)> = vec![(
                    s.mls
                        .claimed_person_package(&peer_package, &peer.identity)?,
                    refs[0].clone(),
                )];
                if let Some(bytes) = own_package {
                    let reference = key_package_ref(&bytes, host);
                    adds.push((
                        s.mls.claimed_person_package(&bytes, &creator.identity)?,
                        reference.clone(),
                    ));
                    refs.push(reference);
                }
                s.mls.commit(
                    &mut group,
                    &Change {
                        adds,
                        ..Change::default()
                    },
                )?
            };
            let body = initial_body(&commit, refs, &s.mls.next_token(&group)?);
            s.save(|_| Ok(()))?;
            Ok(body)
        })
        .await
        .unwrap();
    let reply = net
        .client
        .bearer(
            Method::POST,
            &format!("/v1/groups/{id}/commits"),
            &b64url(&token0),
            Some(Body::json(&body).unwrap()),
            &[("idempotency-key", new_id())],
        )
        .await
        .unwrap();
    assert_eq!(reply.status, 200);
    creator
        .core
        .with_session(|s| {
            s.mls.merge(&mut group)?;
            s.save(|tx| chats::set_group(tx, &chat_id, id))
        })
        .await
        .unwrap();
    peer.core.drain().await.unwrap();
    if let Some(sibling) = sibling {
        sibling.core.drain().await.unwrap();
    }
    assert_eq!(mls::is_legacy(&peer.group(id).await).unwrap(), legacy);
    (id.to_owned(), chat_id)
}

async fn claim(net: &Net, token: Option<&ContactToken>) -> Vec<u8> {
    let path = "/v1/key-packages/claim";
    let reply = if let Some(token) = token {
        net.client
            .bearer(Method::POST, path, &token.text(), None, &[])
            .await
            .unwrap()
    } else {
        net.signed(Method::POST, path, None, &[]).await.unwrap()
    };
    let body: Value = reply.json().unwrap();
    let packages = body["key_packages"].as_array().unwrap();
    assert_eq!(packages.len(), 1);
    unb64url(packages[0].as_str().unwrap()).unwrap()
}

fn initial_body(commit: &Commit, refs: Vec<String>, next: &[u8]) -> Value {
    json!({"epoch": 0, "commit": b64url(&commit.commit), "next_delivery_token_hash": delivery_token_hash(next),
        "removed": [], "welcomes": [{"key_package_refs": refs, "welcome": b64url(commit.welcome.as_ref().unwrap())}]})
}
