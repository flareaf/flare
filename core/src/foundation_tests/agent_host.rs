//! A real pairing host: CPace, signed details, one-use claim and public MLS
//! KeyPackages over the cell API (docs/guidelines/agents.md A1–A5; envelopes.md E4).

use std::sync::Arc;

use ed25519_dalek::SigningKey;
use reqwest::Method;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::agent_card;
use crate::agents::pairing_payload::{self, HostAi, HostMetadata, PayloadError};
use crate::codec::{b64url, new_id, random, unb64url};
use crate::mls::Mls;
use crate::net::{Body, CellAddr, Client, Signer, mailbox};
use crate::pake::{self, HostStart, PakeSession};

pub(super) const LABEL: &str = "Deploybot";
pub(super) const MACHINE: &str = "Private build laptop";
pub(super) const MODEL: &str = "Paired model";
pub(super) const VENDOR: &str = "Model vendor";
const CLAIM: &str = "Flare-Pairing-Claim";
const MAILBOX: &str = "/v1/mailbox?follow=false";

// Never derive Debug: besides opaque PAKE flights this reply can carry a token.
#[derive(Deserialize)]
struct Pairing {
    pairing_id: String,
    code_selector: String,
    state: String,
    answer: Option<String>,
    details: Option<String>,
    reply: Option<String>,
    agent_id: Option<String>,
    delivery_token: Option<String>,
}

pub(super) struct HostPairing {
    pub id: String,
    pub code: String,
    client: Arc<Client>,
    claim: Zeroizing<String>,
    signer: SigningKey,
    start: Option<HostStart>,
    session: Option<PakeSession>,
}

impl HostPairing {
    pub async fn open(addr: &CellAddr) -> Self {
        let client = Arc::new(Client::new(addr.clone()).unwrap());
        let password = Zeroizing::new(format!("{:04}", u32::from_ne_bytes(random()) % 10_000));
        let (start, hello) = pake::host_start(&password).unwrap();
        let claim = Zeroizing::new(random::<32>());
        let opened = client
            .unsigned(
                Method::POST,
                "/v1/pairings",
                Some(
                    Body::json(&json!({
                        "hello": b64url(&hello),
                        "claim_hash": b64url(&Sha256::digest(&claim[..])),
                    }))
                    .unwrap(),
                ),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(opened.status, 201);
        let pairing: Pairing = opened.json().unwrap();
        assert_eq!(pairing.state, "waiting");
        Self {
            id: pairing.pairing_id,
            code: format!("{}-{}", pairing.code_selector, password.as_str()),
            client,
            claim: Zeroizing::new(b64url(&claim[..])),
            signer: SigningKey::from_bytes(&random()),
            start: Some(start),
            session: None,
        }
    }

    pub async fn details(&mut self) -> [&'static str; 3] {
        self.leave_details(false).await.unwrap()
    }

    pub async fn leave_details(
        &mut self,
        bad_tag: bool,
    ) -> Result<[&'static str; 3], PayloadError> {
        let observed = self.read(true).await;
        assert_eq!(observed.state, "answered");
        assert!(observed.details.is_none());
        let answer = unb64url(observed.answer.as_deref().unwrap()).unwrap();
        let (session, mut wire) = pairing_payload::seal_details(
            self.start.take().unwrap(),
            &answer,
            &self.id,
            &self.signer,
            HostMetadata {
                label: LABEL.into(),
                machine: MACHINE.into(),
                os: "macOS".into(),
                ai: Some(HostAi {
                    name: MODEL.into(),
                    vendor: VENDOR.into(),
                }),
                asserted_url: None,
            },
        )?;
        if bad_tag {
            wire[1] ^= 1; // The first byte after the version is Ta, not ciphertext.
        }
        let keyid = b64url(self.signer.verifying_key().as_bytes());
        let reply = self
            .client
            .signed(
                &Signer {
                    key: &self.signer,
                    keyid: &keyid,
                },
                Method::PUT,
                &format!("/v1/pairings/{}/details", self.id),
                Some(Body::json(&json!({ "agent_key": keyid, "details": b64url(&wire) })).unwrap()),
                &[(CLAIM, self.claim.to_string())],
            )
            .await
            .unwrap();
        assert_eq!(reply.status, 204);
        let words = session.check_words();
        self.session = Some(session);
        Ok(words)
    }

    pub async fn assert_unapproved(&self, state: &str) {
        let held = self.read(true).await;
        assert_eq!(held.state, state);
        assert!(held.agent_id.is_none() && held.delivery_token.is_none() && held.reply.is_none());
        if state == "answered" {
            assert!(held.details.is_none());
        }
    }

    pub async fn claim(&self) -> ClaimedHost {
        let guest = self.read(false).await;
        assert_eq!(guest.state, "approved");
        assert!(guest.agent_id.is_none() && guest.delivery_token.is_none());
        let claimed = self.read(true).await;
        assert_eq!(claimed.state, "approved");
        let id = claimed.agent_id.unwrap();
        let token = Zeroizing::new(
            claimed
                .delivery_token
                .unwrap_or_else(|| panic!("first host read has no token")),
        );
        let repeated = self.read(true).await;
        assert!(
            repeated.delivery_token.is_none(),
            "claim returned a token twice"
        );
        let key = self.signer.verifying_key().to_bytes();
        let opened = pairing_payload::open_reply(
            self.session.as_ref().unwrap(),
            &self.id,
            &unb64url(claimed.reply.as_deref().unwrap()).unwrap(),
            &key,
            self.client.cell_now(),
        )
        .unwrap();
        let mls = Mls::for_agent(
            &self.signer,
            opened.credential_bytes,
            &opened.card_bytes,
            vec![],
        )
        .unwrap();
        ClaimedHost {
            id,
            mls,
            card: opened.card_bytes,
            key,
            client: Arc::clone(&self.client),
            signer: self.signer.clone(),
            token,
        }
    }

    async fn read(&self, with_claim: bool) -> Pairing {
        let header = with_claim.then(|| [(CLAIM, self.claim.to_string())]);
        let reply = self
            .client
            .unsigned(
                Method::GET,
                &format!("/v1/pairings/{}", self.id),
                None,
                header.as_ref().map_or(&[][..], |header| &header[..]),
            )
            .await
            .unwrap();
        assert_eq!(reply.status, 200);
        reply.json().unwrap()
    }
}

pub(super) struct ClaimedHost {
    pub id: String,
    pub mls: Mls,
    pub card: Vec<u8>,
    pub key: [u8; 32],
    client: Arc<Client>,
    signer: SigningKey,
    token: Zeroizing<String>,
}

impl ClaimedHost {
    pub async fn publish(&self) {
        let card = agent_card::verify(&self.card).unwrap();
        let sponsor = card.sponsor_key().unwrap();
        let envelope = self.mls.envelope().unwrap();
        let packages: Vec<_> = (0..3)
            .map(|_| {
                let (bytes, _) = self.mls.key_package(false).unwrap();
                let package = self
                    .mls
                    .claimed_agent_package(&bytes, &sponsor, &self.key, &self.card)
                    .unwrap();
                assert_eq!(
                    package.leaf_node().credential().serialized_content(),
                    envelope.as_slice()
                );
                assert!(
                    !bytes
                        .windows(self.card.len())
                        .any(|part| part == self.card.as_slice())
                );
                b64url(&bytes)
            })
            .collect();
        let reply = self
            .client
            .signed(
                &self.signer(),
                Method::PUT,
                &format!("/v1/devices/{}/key-packages", self.id),
                Some(Body::json(&json!({ "key_packages": packages })).unwrap()),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(reply.status, 200);
        let counts: serde_json::Value = reply.json().unwrap();
        assert!(
            counts["waiting"]
                .as_u64()
                .is_some_and(|waiting| waiting >= 3)
        );
        // Read only after publishing: last_seen_at tells the sponsor it can claim.
        assert_eq!(self.mailbox_status().await, 200);
    }

    pub async fn mailbox(&self) -> Vec<mailbox::Item> {
        let response = self
            .client
            .signed_get(&self.signer(), MAILBOX, &[])
            .await
            .unwrap();
        let mut stream = mailbox::Stream::new(response);
        let mut items = Vec::new();
        loop {
            match stream.next().await.unwrap() {
                Some(mailbox::Line::Item(item)) => items.push(item),
                Some(mailbox::Line::Ping) => {}
                Some(mailbox::Line::End) => return items,
                Some(mailbox::Line::Reset) | None => panic!("incomplete agent mailbox"),
            }
        }
    }

    pub async fn mailbox_status(&self) -> u16 {
        match self.client.signed_get(&self.signer(), MAILBOX, &[]).await {
            Ok(response) => response.status().as_u16(),
            Err(error) => error.status().unwrap(),
        }
    }

    pub async fn token_send_status(&self, group_id: &str, bytes: Vec<u8>) -> u16 {
        let path = format!("/v1/groups/{group_id}/messages");
        let body = Body {
            bytes,
            media_type: "message/mls",
        };
        self.client
            .bearer(
                Method::POST,
                &path,
                &self.token,
                Some(body),
                &[("idempotency-key", new_id())],
            )
            .await
            .map_or_else(|error| error.status().unwrap(), |reply| reply.status)
    }

    fn signer(&self) -> Signer<'_> {
        Signer {
            key: &self.signer,
            keyid: &self.id,
        }
    }
}
