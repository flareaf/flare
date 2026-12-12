//! Opaque home-cell reach requests and replies (docs/guidelines/keys.md K1, K3).

use std::sync::Arc;

use reqwest::Method;
use serde::{Deserialize, Serialize};

use crate::net::Body;
use crate::session::{Failure, Net};

#[derive(Serialize)]
pub(super) struct Previous<'a> {
    pub selector: &'a str,
    pub secret_hash: &'a str,
}

#[derive(Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(super) enum Put<'a> {
    Mint {
        generation: u64,
        selector: &'a str,
        secret_hash: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        previous: Option<Previous<'a>>,
    },
    Revoke {
        generation: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        previous: Option<Previous<'a>>,
    },
    Reopen {
        generation: u64,
    },
    RetireLegacy {
        generation: u64,
        previous: Previous<'a>,
    },
}

#[derive(Deserialize)]
pub(super) struct State {
    pub generation: u64,
    #[serde(flatten)]
    pub mode: Mode,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum Mode {
    Ready,
    Live { selector: String },
    Revoked,
}

pub(super) struct Slot {
    pub net: Arc<Net>,
    pub path: String,
}

impl Slot {
    pub(super) async fn read(&self) -> Result<State, Failure> {
        Ok(self
            .net
            .signed(Method::GET, &self.path, None, &[])
            .await?
            .json()?)
    }

    pub(super) async fn put(&self, put: &Put<'_>) -> Result<State, Failure> {
        Ok(self
            .net
            .signed(Method::PUT, &self.path, Some(Body::json(put)?), &[])
            .await?
            .json()?)
    }
}
