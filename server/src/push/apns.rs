//! Apple's push service (docs/guidelines/push.md P1 to P4): one constant
//! alert with `mutable-content: 1`, so iOS starts the app's Notification
//! Service Extension, which drains, decrypts and redraws it; `loc-key`
//! `WAKE` names the app's own "New message", shown when the extension
//! could not finish. No text, sender, group or count (P2). The provider
//! token is an ES256 JWT, kept 40 minutes and dropped on a 403. No
//! `apns-collapse-id`: iOS takes it as the notification's identifier, so a
//! wake would replace an unread notification the app drew for the one
//! before (P1).

use std::sync::{Mutex, PoisonError};

use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::Serialize;

use super::{SendError, unreadable};
use crate::config::{ApnsConfig, PushConfig};

/// The body of every wake (P1).
pub const PAYLOAD: &str = r#"{"aps":{"alert":{"loc-key":"WAKE"},"mutable-content":1}}"#;
/// The reasons of a 400 that name the target, not the cell (P3).
const DEAD_REASONS: [&str; 3] = [
    "BadDeviceToken",
    "DeviceTokenNotForTopic",
    "MissingDeviceToken",
];
/// How long one provider token is used. Apple takes one for an hour.
const TOKEN_SECS: i64 = 40 * 60;

/// The APNs key and the token made from it.
pub(super) struct Apns {
    key: EncodingKey,
    key_id: String,
    team_id: String,
    topic: String,
    /// The token and when it was made.
    token: Mutex<Option<(String, i64)>>,
}

#[derive(Serialize)]
struct Claims<'a> {
    iss: &'a str,
    iat: i64,
}

impl Apns {
    pub(super) fn new(settings: &ApnsConfig, pem: &[u8]) -> std::io::Result<Apns> {
        let key = EncodingKey::from_ec_pem(pem).map_err(|_| unreadable("FLARE_APNS_KEY"))?;
        Ok(Apns {
            key,
            key_id: settings.key_id.clone(),
            team_id: settings.team_id.clone(),
            topic: settings.topic.clone(),
            token: Mutex::new(None),
        })
    }

    fn token(&self, now: i64) -> Result<String, SendError> {
        let mut kept = self.token.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((token, made)) = kept.as_ref()
            && now - made < TOKEN_SECS
            && now >= *made
        {
            return Ok(token.clone());
        }
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(self.key_id.clone());
        let claims = Claims {
            iss: &self.team_id,
            iat: now,
        };
        let token =
            jsonwebtoken::encode(&header, &claims, &self.key).map_err(|_| SendError::Fault(0))?;
        *kept = Some((token.clone(), now));
        Ok(token)
    }

    fn drop_token(&self) {
        *self.token.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// `POST {apns_url}/3/device/{target}`. Dead: 410, or 400 with a reason
    /// that names the target. The cell's fault: no answer, 5xx, 429 and
    /// 403, which is about the provider token.
    pub(super) async fn send(
        &self,
        http: &reqwest::Client,
        config: &PushConfig,
        target: &str,
        now: i64,
    ) -> Result<(), SendError> {
        let mut url = reqwest::Url::parse(&config.apns_url).map_err(|_| SendError::Fault(0))?;
        url.path_segments_mut()
            .map_err(|_| SendError::Fault(0))?
            .pop_if_empty()
            .extend(["3", "device", target]);
        let request = http
            .post(url)
            .bearer_auth(self.token(now)?)
            .header("apns-topic", &self.topic)
            .header("apns-push-type", "alert")
            .header("apns-priority", "10")
            .header("content-type", "application/json")
            .body(PAYLOAD);
        // The error's text holds the URL, which ends in the target: dropped.
        let answer = request.send().await.map_err(|_| SendError::Fault(0))?;
        let status = answer.status().as_u16();
        match status {
            200 => Ok(()),
            410 => Err(SendError::Dead),
            400 => {
                let body = answer.bytes().await.unwrap_or_default();
                let reason = serde_json::from_slice::<serde_json::Value>(&body).ok();
                let reason = reason.as_ref().and_then(|body| body["reason"].as_str());
                if reason.is_some_and(|reason| DEAD_REASONS.contains(&reason)) {
                    Err(SendError::Dead)
                } else {
                    Err(SendError::Refused(status))
                }
            }
            403 => {
                // An expired or refused token: the next wake makes a new one.
                self.drop_token();
                Err(SendError::Fault(status))
            }
            429 | 500.. => Err(SendError::Fault(status)),
            _ => Err(SendError::Refused(status)),
        }
    }
}
