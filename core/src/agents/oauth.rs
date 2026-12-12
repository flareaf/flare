//! OAuth grants for the HTTP agent host: S256 codes and rotating bearer
//! families bound to a live signed agent (docs/guidelines/agents.md A2–A4;
//! envelopes.md E2, E4; ARCHITECTURE.md §6; RFC 7636, 7009, 8707).

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::Url;
use rusqlite::Transaction;

use super::host::{HostError, authenticated};
use crate::agent_card::Role;
use crate::clock::unix_seconds;
use crate::codec::{new_id, random, sha256};
use crate::engine::{Core, Loaded};
use crate::session::{AgentSelf, Session};
use crate::store::{StoreError, oauth};

const ACCESS_PREFIX: &str = "fha_";
const REFRESH_PREFIX: &str = "fhr_";
const CODE_TTL: u64 = 60;
const ACCESS_TTL: u64 = 3600;

pub struct Grant {
    pub client_id: String,
    pub family: String,
    pub roles: Vec<Role>,
}

pub struct Tokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in: u32,
    pub scope: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OAuthError {
    InvalidGrant,
    InvalidRequest,
    Ended,
    Unavailable,
    Failed,
}

impl From<StoreError> for OAuthError {
    fn from(_: StoreError) -> Self {
        Self::Failed
    }
}

impl Core {
    /// The caller has already verified the client's redirect and obtained
    /// sponsor approval for this sign-in, not just for the installed agent.
    pub async fn oauth_code(
        &self,
        client_id: &str,
        resource: &str,
        redirect_uri: &str,
        challenge: &str,
    ) -> Result<String, OAuthError> {
        let challenge = decode_32(challenge).ok_or(OAuthError::InvalidRequest)?;
        let audience_url = web_url(resource).ok_or(OAuthError::InvalidRequest)?;
        let redirect = web_url(redirect_uri).ok_or(OAuthError::InvalidRequest)?;
        if redirect.scheme() == "http" && audience_url.scheme() != "http" {
            return Err(OAuthError::InvalidRequest);
        }
        self.with_oauth_host(|session, host, now| {
            let client = approved_client(host, client_id, resource)?;
            let code = secret("");
            oauth::save_code(
                session.store.conn(),
                client,
                oauth::Code {
                    hash: sha256(code.as_bytes()),
                    redirect_uri,
                    challenge,
                },
                now,
                (now + CODE_TTL).min(host.card.expires_at),
            )?;
            Ok(code)
        })
        .await
    }

    pub async fn oauth_exchange(
        &self,
        code: &str,
        verifier: &str,
        redirect_uri: &str,
        client_id: &str,
        resource: &str,
    ) -> Result<Tokens, OAuthError> {
        let code = oauth::Code {
            hash: token_hash(code, "").ok_or(OAuthError::InvalidGrant)?,
            redirect_uri,
            challenge: pkce(verifier).ok_or(OAuthError::InvalidGrant)?,
        };
        self.with_oauth_host(|session, host, now| {
            let client = approved_client(host, client_id, resource)?;
            oauth::write(session.store.conn(), |tx| {
                if !oauth::consume_code(tx, client, code, now)? {
                    return Ok(None);
                }
                issue(tx, client, &new_id(), now, host).map(Some)
            })?
            .ok_or(OAuthError::InvalidGrant)
        })
        .await
    }

    pub async fn oauth_refresh(
        &self,
        refresh: &str,
        client_id: &str,
        resource: &str,
    ) -> Result<Tokens, OAuthError> {
        let hash = token_hash(refresh, REFRESH_PREFIX).ok_or(OAuthError::InvalidGrant)?;
        self.with_oauth_host(|session, host, now| {
            let client = approved_client(host, client_id, resource)?;
            oauth::write(session.store.conn(), |tx| {
                let Some(family) = oauth::rotate(tx, client, &hash)? else {
                    return Ok(None);
                };
                issue(tx, client, &family, now, host).map(Some)
            })?
            .ok_or(OAuthError::InvalidGrant)
        })
        .await
    }

    pub async fn oauth_check(&self, access: &str, resource: &str) -> Result<Grant, OAuthError> {
        let hash = token_hash(access, ACCESS_PREFIX).ok_or(OAuthError::InvalidGrant)?;
        self.with_oauth_host(|session, host, now| {
            let audience = oauth::Audience {
                agent_id: &host.id,
                resource,
            };
            let (client_id, family) = oauth::check(session.store.conn(), audience, &hash, now)?
                .ok_or(OAuthError::InvalidGrant)?;
            approved_client(host, &client_id, resource)?;
            Ok(Grant {
                client_id,
                family,
                roles: host.card.roles.clone(),
            })
        })
        .await
    }

    pub async fn oauth_revoke(
        &self,
        token: &str,
        client_id: &str,
        resource: &str,
    ) -> Result<(), OAuthError> {
        self.with_oauth_host(|session, host, now| {
            // An invalid binding or unknown token is the same successful no-op.
            let Ok(client) = approved_client(host, client_id, resource) else {
                return Ok(());
            };
            if let Some(hash) =
                token_hash(token, ACCESS_PREFIX).or_else(|| token_hash(token, REFRESH_PREFIX))
            {
                oauth::revoke(session.store.conn(), client, &hash, now)?;
            }
            Ok(())
        })
        .await
    }

    async fn with_oauth_host<T>(
        &self,
        work: impl FnOnce(&Session, &AgentSelf, u64) -> Result<T, OAuthError>,
    ) -> Result<T, OAuthError> {
        let (guard, loaded) = self.session().await;
        let session = match loaded {
            Loaded::Ready => guard.as_ref().ok_or(OAuthError::Failed)?,
            Loaded::None => return Err(OAuthError::Ended),
            Loaded::Locked | Loaded::Unavailable => return Err(OAuthError::Unavailable),
        };
        let host = authenticated(session).map_err(|error| match error {
            HostError::Ended(_) | HostError::NotAllowed => OAuthError::Ended,
            HostError::Unavailable => OAuthError::Unavailable,
            _ => OAuthError::Failed,
        })?;
        let now = unix_seconds();
        if now >= host.card.expires_at {
            return Err(OAuthError::Ended);
        }
        work(session, host, now)
    }
}

fn approved_client<'a>(
    host: &'a AgentSelf,
    client_id: &'a str,
    resource: &'a str,
) -> Result<oauth::Client<'a>, OAuthError> {
    let signed = host
        .card
        .ai
        .proven_url
        .as_deref()
        .ok_or(OAuthError::InvalidGrant)?;
    if !same_origin(signed, client_id) {
        return Err(OAuthError::InvalidGrant);
    }
    Ok(oauth::Client {
        id: client_id,
        audience: oauth::Audience {
            agent_id: &host.id,
            resource,
        },
    })
}

fn same_origin(approved: &str, client: &str) -> bool {
    match (web_url(approved), web_url(client)) {
        (Some(approved), Some(client)) => approved.origin() == client.origin(),
        _ => false,
    }
}

fn web_url(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    let local = url.scheme() == "http" && matches!(url.host_str(), Some("localhost" | "127.0.0.1"));
    if (url.scheme() == "https" || local)
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
    {
        Some(url)
    } else {
        None
    }
}

fn issue(
    tx: &Transaction<'_>,
    client: oauth::Client<'_>,
    family: &str,
    now: u64,
    host: &AgentSelf,
) -> Result<Tokens, StoreError> {
    let access_token = secret(ACCESS_PREFIX);
    let refresh_token = secret(REFRESH_PREFIX);
    let lifetime = (host.card.expires_at - now).min(ACCESS_TTL);
    oauth::issue(
        tx,
        client,
        family,
        oauth::NewTokens {
            access_hash: sha256(access_token.as_bytes()),
            refresh_hash: sha256(refresh_token.as_bytes()),
            access_until: now + lifetime,
        },
        now,
    )?;
    let mut scope = String::with_capacity(25);
    for role in &host.card.roles {
        if !scope.is_empty() {
            scope.push(' ');
        }
        scope.push_str(match role {
            Role::Read => "read",
            Role::Send => "send",
            Role::React => "react",
            Role::Ask => "ask",
            Role::SendFiles => "files",
        });
    }
    Ok(Tokens {
        access_token,
        refresh_token,
        expires_in: lifetime as u32,
        scope,
    })
}

fn secret(prefix: &str) -> String {
    let mut result = String::with_capacity(prefix.len() + 43);
    result.push_str(prefix);
    URL_SAFE_NO_PAD.encode_string(random::<32>(), &mut result);
    result
}

fn decode_32(text: &str) -> Option<[u8; 32]> {
    if text.len() != 43 {
        return None;
    }
    let mut raw = [0; 33];
    let count = URL_SAFE_NO_PAD.decode_slice(text, &mut raw).ok()?;
    if count == 32 {
        raw[..count].try_into().ok()
    } else {
        None
    }
}

fn token_hash(token: &str, prefix: &str) -> Option<[u8; 32]> {
    decode_32(token.strip_prefix(prefix)?)?;
    Some(sha256(token.as_bytes()))
}

fn pkce(verifier: &str) -> Option<[u8; 32]> {
    ((43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte)))
    .then(|| sha256(verifier.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_card::{AgentCard, AiLine};
    use crate::store::Store;

    #[test]
    fn s256_matches_the_rfc_vector_and_requires_canonical_inputs() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        let proof = pkce(verifier);
        assert!(proof.is_some());
        assert_eq!(proof, decode_32(challenge));
        assert!(pkce(&verifier[1..]).is_none());
        assert!(pkce(&"a".repeat(129)).is_none());
        assert!(pkce(&verifier.replace('-', "+")).is_none());
        assert!(decode_32(&format!("{challenge}=")).is_none());
        assert!(decode_32("E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cN").is_none());
    }

    #[test]
    fn the_signed_client_origin_includes_scheme_and_port() {
        let signed = "https://client.example/metadata";
        assert!(same_origin(signed, "https://client.example:443/new-client"));
        assert!(!same_origin(
            signed,
            "https://client.example:444/new-client"
        ));
        assert!(!same_origin(signed, "https://client.example.evil/metadata"));
        assert!(!same_origin(signed, "https://user@client.example/metadata"));
        assert!(!same_origin(
            "http://localhost:443/client",
            "https://localhost/client"
        ));
    }

    #[test]
    fn access_expires_at_the_credential_or_one_hour() -> Result<(), StoreError> {
        let dir = tempfile::tempdir().map_err(|_| StoreError::Db)?;
        let store = Store::open(&dir.path().join("agent.sqlite"), &[3; 32])?;
        let mut host = AgentSelf {
            id: "agent@cell.example".into(),
            key: [0; 32],
            sponsor: [0; 32],
            card: AgentCard {
                v: 1,
                agent_key: String::new(),
                sponsor: String::new(),
                label: String::new(),
                host: String::new(),
                ai: AiLine {
                    name: "App".into(),
                    vendor: "app.example".into(),
                    proven_url: Some("https://app.example/client".into()),
                },
                roles: vec![Role::Read],
                chats: Vec::new(),
                expires_at: 0,
            },
            engagements: Default::default(),
        };
        let now = 100;
        for (expiry, expected) in [(145, 45), (5000, 3600)] {
            host.card.expires_at = expiry;
            let client = oauth::Client {
                id: "https://app.example/client",
                audience: oauth::Audience {
                    agent_id: &host.id,
                    resource: "https://host.example/mcp",
                },
            };
            let conn = store.conn();
            let tokens = oauth::write(conn, |tx| issue(tx, client, &new_id(), now, &host))?;
            assert_eq!(tokens.expires_in, expected);
            let hash = sha256(tokens.access_token.as_bytes());
            let deadline = now + u64::from(expected);
            assert!(oauth::check(conn, client.audience, &hash, deadline - 1)?.is_some());
            assert!(oauth::check(conn, client.audience, &hash, deadline)?.is_none());
        }
        Ok(())
    }
}
