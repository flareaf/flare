//! Host requests stay on the opening cell; the claim is a header and is
//! never sent by a recovery probe (docs/guidelines/agents.md A2, A5;
//! docs/guidelines/keys.md K1, K3; docs/guidelines/cells.md C1–C3).

use std::time::Duration;

use reqwest::Method;
use reqwest::header::DATE;
use serde::{Deserialize, Deserializer, Serialize};
use tokio::time::{Instant, timeout_at};
use zeroize::{Zeroize, Zeroizing};

use crate::clock::{http_date, rfc3339};
use crate::codec::{b64url, random, sha256, unb64url};
use crate::link::address_host;
use crate::net::{Body, CellAddr, Client, NetError, Reply, Signer};

const PAIRINGS: &str = "/v1/pairings";
const CLAIM: &str = "Flare-Pairing-Claim";
const TTL: u64 = 600;
const MAX_EXCHANGE: usize = 4096;
// The full reply can carry hello, answer, reply (4 KiB each), and details
// (16 KiB), all in base64url, plus the fields that name the window.
const MAX_RESPONSE: usize = 40 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum State {
    Waiting,
    Answered,
    Detailed,
    Approved,
    Refused,
    Expired,
}

impl State {
    fn live(self) -> bool {
        matches!(self, Self::Waiting | Self::Answered | Self::Detailed)
    }
}

#[derive(Clone, Copy)]
pub(super) enum WaitFor {
    Answer,
    Decision,
}

impl WaitFor {
    fn after(self) -> (State, &'static str) {
        match self {
            Self::Answer => (State::Waiting, "waiting"),
            Self::Decision => (State::Detailed, "detailed"),
        }
    }
}

// Neither a received claim nor the delivery token is Debug or Serialize data.
#[derive(Deserialize)]
pub(super) struct Pairing {
    pairing_id: String,
    code_selector: String,
    expires_at: String,
    pub state: State,
    hello: String,
    pub answer: Option<String>,
    details: Option<String>,
    pub reply: Option<String>,
    pub agent_id: Option<String>,
    #[serde(default, deserialize_with = "secret")]
    pub delivery_token: Option<Zeroizing<String>>,
    #[serde(skip)]
    pub observed_at: u64,
}

fn secret<'de, D: Deserializer<'de>>(de: D) -> Result<Option<Zeroizing<String>>, D::Error> {
    Ok(Option::<String>::deserialize(de)?.map(Zeroizing::new))
}

struct ClaimHeaders<const N: usize>([(&'static str, String); N]);

impl<const N: usize> Drop for ClaimHeaders<N> {
    fn drop(&mut self) {
        self.0[0].1.zeroize();
    }
}

#[derive(Serialize)]
struct OpenBody<'a> {
    hello: &'a str,
    claim_hash: String,
}

#[derive(Serialize)]
struct DetailsBody<'a> {
    agent_key: &'a str,
    details: &'a str,
}

pub(super) enum Error {
    Expired,
    Net(NetError),
}

impl Error {
    pub fn expired(&self) -> bool {
        matches!(self, Self::Expired)
            || matches!(self, Self::Net(error) if matches!(error.status(), Some(404 | 410)))
    }
}

pub(super) struct Window {
    client: Client,
    path: String,
    pub id: String,
    pub selector: String,
    pub expires_at: String,
    deadline: Instant,
    claim: Zeroizing<String>,
}

impl Window {
    pub async fn open(cell: CellAddr, hello: &[u8]) -> Result<Self, NetError> {
        let client = Client::new(cell)?;
        let claim = Zeroizing::new(random::<32>());
        let hello = b64url(hello);
        let body = Body::json(&OpenBody {
            hello: &hello,
            claim_hash: b64url(&sha256(claim.as_slice())),
        })?;
        let started = Instant::now();
        let reply = client
            .unsigned(Method::POST, PAIRINGS, Some(body), &[])
            .await?;
        let opened = parse(&client, reply, 201)?;
        let lifetime = rfc3339(&opened.expires_at)
            .and_then(|end| end.checked_sub(opened.observed_at))
            .filter(|left| (1..=TTL).contains(left))
            .ok_or(NetError::Unexpected)?;
        if opened.state != State::Waiting
            || opened.hello != hello
            || address_host(&opened.pairing_id) != Some(client.cell().host.as_str())
            || !digits(&opened.code_selector)
            || opened.delivery_token.is_some()
        {
            return Err(NetError::Unexpected);
        }
        Ok(Self {
            path: format!("{PAIRINGS}/{}", opened.pairing_id),
            id: opened.pairing_id,
            selector: opened.code_selector,
            expires_at: opened.expires_at,
            deadline: started + Duration::from_secs(lifetime),
            client,
            claim: Zeroizing::new(b64url(claim.as_slice())),
        })
    }

    pub fn cell(&self) -> &CellAddr {
        self.client.cell()
    }

    pub fn expired(&self) -> bool {
        Instant::now() >= self.deadline
    }

    pub fn forget_claim(&mut self) {
        self.claim.zeroize();
    }

    pub async fn wait(&self, wait_for: WaitFor) -> Result<Pairing, Error> {
        let (state, after) = wait_for.after();
        let path = format!("{}?after={after}", self.path);
        let mut wait = 25;
        let mut headers = ClaimHeaders([
            (CLAIM, self.claim.to_string()),
            ("Prefer", "wait=25".into()),
        ]);
        loop {
            let secs = self
                .deadline
                .saturating_duration_since(Instant::now())
                .as_secs()
                .clamp(1, 25);
            if secs != wait {
                wait = secs;
                headers.0[1].1 = format!("wait={wait}");
            }
            let current = self.read(&path, &headers.0).await?;
            if current.state != state {
                return Ok(current);
            }
        }
    }

    pub async fn submit_details(&self, signer: &Signer<'_>, details: &str) -> Result<(), Error> {
        let path = format!("{}/details", self.path);
        let headers = ClaimHeaders([(CLAIM, self.claim.to_string())]);
        let mut retried = false;
        loop {
            let body = Body::json(&DetailsBody {
                agent_key: signer.keyid,
                details,
            })
            .map_err(Error::Net)?;
            let error = match self
                .before_end(
                    self.client
                        .signed(signer, Method::PUT, &path, Some(body), &headers.0),
                )
                .await
            {
                Ok(reply) if reply.status == 204 => return Ok(()),
                Ok(_) => NetError::Unexpected,
                Err(Error::Net(error)) => error,
                Err(Error::Expired) => return Err(Error::Expired),
            };
            let retryable = matches!(error, NetError::Unreachable)
                || matches!(error.status(), Some(429 | 500..=599));
            if !retryable && !matches!(error.status(), Some(409 | 410)) {
                return Err(Error::Net(error));
            }

            // A lost PUT may already have led to approval. Compare the exact
            // stored ciphertext without claiming the one-use approval token.
            let current = self.read(&self.path, &[]).await?;
            match current.state {
                State::Detailed | State::Approved | State::Refused => {
                    return if current.details.as_deref() == Some(details) {
                        Ok(())
                    } else {
                        Err(Error::Net(NetError::Unexpected))
                    };
                }
                State::Expired => return Err(Error::Expired),
                State::Answered if retryable && !retried => {
                    retried = true;
                    if let Some(seconds) = error.retry_after() {
                        self.before_end(async {
                            tokio::time::sleep(Duration::from_secs(seconds.min(TTL))).await;
                            Ok(())
                        })
                        .await?;
                    }
                }
                _ => return Err(Error::Net(error)),
            }
        }
    }

    async fn read(&self, path: &str, headers: &[(&'static str, String)]) -> Result<Pairing, Error> {
        let reply = self
            .before_end(self.client.unsigned(Method::GET, path, None, headers))
            .await?;
        let pairing = parse(&self.client, reply, 200).map_err(Error::Net)?;
        let selector = if pairing.state.live() {
            self.selector.as_str()
        } else {
            ""
        };
        if pairing.pairing_id != self.id
            || pairing.expires_at != self.expires_at
            || pairing.code_selector != selector
        {
            return Err(Error::Net(NetError::Unexpected));
        }
        Ok(pairing)
    }

    async fn before_end<T>(
        &self,
        request: impl Future<Output = Result<T, NetError>>,
    ) -> Result<T, Error> {
        if self.expired() {
            return Err(Error::Expired);
        }
        timeout_at(self.deadline, request)
            .await
            .map_err(|_| Error::Expired)?
            .map_err(Error::Net)
    }
}

pub(super) fn exchange(text: &str) -> Option<Vec<u8>> {
    if text.is_empty() || text.len() > (MAX_EXCHANGE * 4).div_ceil(3) {
        return None;
    }
    unb64url(text).filter(|decoded| decoded.len() <= MAX_EXCHANGE)
}

fn parse(client: &Client, reply: Reply, status: u16) -> Result<Pairing, NetError> {
    let body = Zeroizing::new(reply.body);
    if reply.status != status || body.len() > MAX_RESPONSE {
        return Err(NetError::Unexpected);
    }
    let mut observed: Pairing = serde_json::from_slice(&body).map_err(|_| NetError::Unexpected)?;
    observed.observed_at = reply
        .headers
        .get(DATE)
        .and_then(|date| http_date(date.to_str().ok()?))
        .unwrap_or_else(|| client.cell_now());
    Ok(observed)
}

fn digits(text: &str) -> bool {
    text.len() == 4 && text.bytes().all(|byte| byte.is_ascii_digit())
}
