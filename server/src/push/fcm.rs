//! Firebase Cloud Messaging, HTTP v1 (docs/guidelines/push.md P1 to P5): a
//! data message holding `wake` alone, high priority, collapse key `wake`,
//! the same for every message (P1, P2); the device's token is the only
//! part that differs between bodies. The access token comes from the
//! service account's `token_uri` by an RS256 JWT bearer grant, fetched by
//! one wake at a time under one lock, signed on a blocking thread, and
//! kept until a minute before it ends; a refused grant is kept 30 seconds.
//! The service account's key is wiped when it is dropped.

use std::sync::Arc;

use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use super::{SendError, unreadable};
use crate::config::{PushConfig, endpoint_ok};
use crate::state::StartError;

/// The collapse key of every wake: an offline phone keeps only the newest.
/// A data message's collapse key only replaces wakes not yet delivered.
pub const COLLAPSE_KEY: &str = "wake";
const SCOPE: &str = "https://www.googleapis.com/auth/firebase.messaging";
const GRANT: &str = "urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer";
const SETTING: &str = "FLARE_FCM_SERVICE_ACCOUNT";
/// How long a refused or failed grant is answered from memory.
const FAILED_GRANT_SECS: i64 = 30;
/// The `errorCode`s of a 400 or 403 that name the target, not the cell (P3).
const DEAD_CODES: [&str; 2] = ["SENDER_ID_MISMATCH", "UNREGISTERED"];

/// The body of a wake to `target` (P1): nothing but the target varies.
pub fn payload(target: &str) -> Vec<u8> {
    let body = serde_json::json!({"message": {
        "token": target,
        "data": {"wake": "1"},
        "android": {"priority": "HIGH", "collapse_key": COLLAPSE_KEY},
    }});
    body.to_string().into_bytes()
}

#[derive(Deserialize)]
struct ServiceAccount {
    project_id: String,
    client_email: String,
    private_key: Zeroizing<String>,
    token_uri: String,
}

#[derive(Serialize)]
struct Claims<'a> {
    iss: &'a str,
    scope: &'a str,
    aud: &'a str,
    iat: i64,
    exp: i64,
}

#[derive(Deserialize)]
struct Granted {
    access_token: String,
    expires_in: i64,
}

/// What the last grant gave, until when.
enum Kept {
    Token(String, i64),
    Failed(u16, i64),
}

/// The service account and the access token it was granted.
pub(super) struct Fcm {
    key: Arc<EncodingKey>,
    project_id: String,
    client_email: String,
    token_uri: String,
    /// Held while a grant is fetched: one fetch at a time.
    kept: Mutex<Option<Kept>>,
}

impl Fcm {
    /// Parses the service account; its `token_uri` follows the rule of
    /// every endpoint the cell calls.
    pub(super) fn new(json: &[u8]) -> Result<Fcm, StartError> {
        let account: ServiceAccount =
            serde_json::from_slice(json).map_err(|_| unreadable(SETTING))?;
        let key = EncodingKey::from_rsa_pem(account.private_key.as_bytes())
            .map_err(|_| unreadable(SETTING))?;
        endpoint_ok(SETTING, &account.token_uri)?;
        Ok(Fcm {
            key: Arc::new(key),
            project_id: account.project_id,
            client_email: account.client_email,
            token_uri: account.token_uri,
            kept: Mutex::new(None),
        })
    }

    /// The access token: the kept one, or one fetched now by the first
    /// wake to find none, the others waiting for it.
    async fn token(&self, http: &reqwest::Client, now: i64) -> Result<String, SendError> {
        let mut kept = self.kept.lock().await;
        match kept.as_ref() {
            Some(Kept::Token(token, until)) if now < *until => return Ok(token.clone()),
            Some(Kept::Failed(status, until)) if now < *until => {
                return Err(SendError::Fault(*status));
            }
            _ => {}
        }
        match self.grant(http, now).await {
            Ok((token, until)) => {
                *kept = Some(Kept::Token(token.clone(), until));
                Ok(token)
            }
            Err(status) => {
                *kept = Some(Kept::Failed(status, now + FAILED_GRANT_SECS));
                Err(SendError::Fault(status))
            }
        }
    }

    /// One JWT bearer grant: the token and when it is no longer used, or
    /// the status of the failure, 0 when none came back.
    async fn grant(&self, http: &reqwest::Client, now: i64) -> Result<(String, i64), u16> {
        let key = Arc::clone(&self.key);
        let (iss, aud) = (self.client_email.clone(), self.token_uri.clone());
        let assertion = tokio::task::spawn_blocking(move || {
            let claims = Claims {
                iss: &iss,
                scope: SCOPE,
                aud: &aud,
                iat: now,
                exp: now + 3600,
            };
            jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &key)
        });
        let assertion = assertion.await.map_err(|_| 0u16)?.map_err(|_| 0u16)?;
        let answer = http
            .post(&self.token_uri)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!("grant_type={GRANT}&assertion={assertion}"))
            .send()
            .await
            .map_err(|_| 0u16)?;
        let status = answer.status().as_u16();
        if status != 200 {
            return Err(status);
        }
        let granted: Granted = answer.json().await.map_err(|_| status)?;
        Ok((granted.access_token, now + granted.expires_in - 60))
    }

    /// Forgets the access token: Google no longer takes it.
    async fn drop_token(&self) {
        *self.kept.lock().await = None;
    }

    /// `POST {fcm_url}/v1/projects/{project_id}/messages:send`. Dead: 404,
    /// and a 400 or 403 whose error names the token or the sender. The
    /// cell's fault: no answer, 5xx, 429 and 401.
    pub(super) async fn send(
        &self,
        http: &reqwest::Client,
        config: &PushConfig,
        target: &str,
        now: i64,
    ) -> Result<(), SendError> {
        let token = self.token(http, now).await?;
        let url = format!(
            "{}/v1/projects/{}/messages:send",
            config.fcm_url, self.project_id
        );
        let request = http
            .post(url)
            .bearer_auth(token)
            .header("content-type", "application/json")
            .body(payload(target));
        let answer = request.send().await.map_err(|_| SendError::Fault(0))?;
        let status = answer.status().as_u16();
        match status {
            200 => Ok(()),
            404 => Err(SendError::Dead),
            400 | 403 => {
                let body = answer.bytes().await.unwrap_or_default();
                if names_the_target(&body) {
                    Err(SendError::Dead)
                } else {
                    Err(SendError::Refused(status))
                }
            }
            401 => {
                // A token Google no longer takes: the next wake asks anew.
                self.drop_token().await;
                Err(SendError::Fault(status))
            }
            429 | 500.. => Err(SendError::Fault(status)),
            _ => Err(SendError::Refused(status)),
        }
    }
}

/// Whether an FCM error is about the target: an `errorCode` in
/// `DEAD_CODES`, or a field violation of `message.token`. The payload is
/// a constant, so the token is the one thing a request can get wrong.
fn names_the_target(body: &[u8]) -> bool {
    let Ok(error) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let details = error["error"]["details"].as_array().into_iter().flatten();
    details.into_iter().any(|detail| {
        let code = detail["errorCode"].as_str();
        let violations = detail["fieldViolations"].as_array().into_iter().flatten();
        code.is_some_and(|code| DEAD_CODES.contains(&code))
            || violations
                .into_iter()
                .any(|violation| violation["field"] == "message.token")
    })
}
