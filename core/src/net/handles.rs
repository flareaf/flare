//! Handle and key-log wire calls through the account's own cell
//! (docs/guidelines/keys.md K5–K7; docs/guidelines/cells.md C6, C7).

use std::collections::HashSet;

use reqwest::Method;
use serde::{Deserialize, Serialize};

use crate::codec::{b64url, unb64url};
use crate::keylog::{HandleRecord, LeavesPage, LogHead, LogProof, Taken};
use crate::session::{Failure, Net};

use super::{Body, Client, NetError, Reply};

#[derive(Deserialize)]
struct CellDescription {
    host: String,
    public_key: String,
    directory: Option<String>,
    #[serde(default)]
    cells: Vec<CellKey>,
}

#[derive(Deserialize)]
struct CellKey {
    host: String,
    public_key: String,
}

impl CellDescription {
    fn directory_key(&self, expected_host: &str) -> Result<[u8; 32], NetError> {
        if self.host.is_empty() || self.host != expected_host {
            return Err(NetError::Unexpected);
        }
        let key = if self.cells.is_empty() {
            // A standalone description can omit the list, but it cannot
            // refer us to a directory whose key it hasn't listed.
            if self
                .directory
                .as_deref()
                .is_some_and(|host| host != self.host)
            {
                return Err(NetError::Unexpected);
            }
            &self.public_key
        } else {
            let mut hosts = HashSet::with_capacity(self.cells.len());
            let mut own = None;
            let mut directory = None;
            for cell in &self.cells {
                if cell.host.is_empty() || !hosts.insert(cell.host.as_str()) {
                    return Err(NetError::Unexpected);
                }
                if cell.host == self.host {
                    own = Some(&cell.public_key);
                }
                if self.directory.as_deref() == Some(cell.host.as_str()) {
                    directory = Some(&cell.public_key);
                }
            }
            if own != Some(&self.public_key) {
                return Err(NetError::Unexpected);
            }
            match directory {
                Some(key) => key,
                None if self.cells.len() == 1 && self.directory.is_none() => &self.public_key,
                None => return Err(NetError::Unexpected),
            }
        };
        unb64url(key)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or(NetError::Unexpected)
    }
}

/// Whether this normalized name can occupy one canonical path segment.
pub(crate) fn valid_handle(handle: &str) -> bool {
    (3..=32).contains(&handle.len())
        && handle
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

fn handle_path(handle: &str) -> Result<String, NetError> {
    if !valid_handle(handle) {
        return Err(NetError::Unexpected);
    }
    Ok(format!("/v1/handles/{handle}"))
}

fn json_ok<T: for<'de> Deserialize<'de>>(reply: Reply) -> Result<T, NetError> {
    if reply.status != 200 {
        return Err(NetError::Unexpected);
    }
    reply.json()
}

impl Client {
    pub(crate) async fn handle_exists(&self, handle: &str) -> Result<bool, NetError> {
        // The advisory call consumes only the status, not an identity or a proof.
        let response = self
            .request(Method::GET, &handle_path(handle)?)
            .timeout(super::REQUEST)
            .send()
            .await
            .map_err(|_| NetError::Unreachable)?;
        match response.status().as_u16() {
            200 => Ok(true),
            404 => Ok(false),
            _ => Err(NetError::Unexpected),
        }
    }

    pub(crate) async fn directory_key(&self) -> Result<[u8; 32], NetError> {
        let description: CellDescription = json_ok(self.get("/v1/cell").await?)?;
        description.directory_key(&self.cell().host)
    }

    pub(crate) async fn key_log_head(&self, from: u64) -> Result<LogHead, NetError> {
        json_ok(self.get(&format!("/v1/key-log/head?from={from}")).await?)
    }

    pub(crate) async fn key_log_leaves(
        &self,
        start: u64,
        count: u16,
    ) -> Result<LeavesPage, NetError> {
        json_ok(
            self.get(&format!("/v1/key-log/leaves?start={start}&count={count}"))
                .await?,
        )
    }

    pub(crate) async fn lookup_handle(
        &self,
        handle: &str,
        from: u64,
    ) -> Result<HandleRecord, NetError> {
        let mut path = handle_path(handle)?;
        path.push_str(&format!("?from={from}"));
        json_ok(self.get(&path).await?)
    }

    /// The log's proof that it holds the account `identity_key` (K6), its
    /// head extending the log of size `from`.
    pub(crate) async fn key_log_account(
        &self,
        identity_key: &[u8; 32],
        from: u64,
    ) -> Result<LogProof, NetError> {
        let path = format!("/v1/key-log/accounts/{}?from={from}", b64url(identity_key));
        json_ok(self.get(&path).await?)
    }
}

impl Net {
    pub(crate) async fn take_handle(
        &self,
        handle: &str,
        opening: &[u8; 32],
    ) -> Result<Taken, Failure> {
        #[derive(Serialize)]
        struct Opening {
            opening: String,
        }

        let path = handle_path(handle)?;
        let body = Body::json(&Opening {
            opening: b64url(opening),
        })?;
        Ok(json_ok(
            self.signed(Method::PUT, &path, Some(body), &[]).await?,
        )?)
    }

    pub(crate) async fn drop_handle(
        &self,
        handle: &str,
        opening: &[u8; 32],
    ) -> Result<(), Failure> {
        let mut path = handle_path(handle)?;
        path.push_str("?opening=");
        path.push_str(&b64url(opening));
        let reply = self.signed(Method::DELETE, &path, None, &[]).await?;
        if reply.status != 204 || !reply.body.is_empty() {
            return Err(NetError::Unexpected.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[allow(clippy::expect_used)]
    #[test]
    fn directory_selection_never_substitutes_the_connected_cells_key() {
        let own = b64url(&[1; 32]);
        let dir = b64url(&[2; 32]);
        let listed_own = json!({"host": "home", "public_key": own});
        let listed_dir = json!({"host": "dir", "public_key": dir});
        for (directory, cells, expected) in [
            (None, json!([]), Ok([1; 32])),
            (Some("home"), json!([listed_own]), Ok([1; 32])),
            (Some("dir"), json!([listed_own, listed_dir]), Ok([2; 32])),
            (Some("dir"), json!([listed_own]), Err(NetError::Unexpected)),
            (
                None,
                json!([listed_own, listed_dir]),
                Err(NetError::Unexpected),
            ),
            (
                Some("dir"),
                json!([listed_own, listed_dir, {"host": "dir", "public_key": own}]),
                Err(NetError::Unexpected),
            ),
            (
                Some("home"),
                json!([{"host": "home", "public_key": dir}]),
                Err(NetError::Unexpected),
            ),
        ] {
            let description: CellDescription = serde_json::from_value(json!({
                "host": "home",
                "public_key": own,
                "directory": directory,
                "cells": cells,
            }))
            .expect("cell fixture");
            assert_eq!(description.directory_key("home"), expected);
        }
    }
}
