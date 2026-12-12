//! The six engagement operations at the cell (docs/guidelines/keys.md K13;
//! docs/guidelines/envelopes.md E7, E9; docs/guidelines/agents.md A10).
//! A member's device signs create, bundle and withdraw; the link's holder
//! sends its token as `Authorization: Bearer` to fetch or decline, and both
//! for a join. The token's secret and the bundle key never reach a log, and
//! the key never leaves the device: the cell sees only the sealed bundle.

use reqwest::Method;
use serde::{Deserialize, Serialize};

use super::{Body, Client, NetError};
use crate::clock::{format_rfc3339, rfc3339};
use crate::codec::{b64url, unb64url};
use crate::engagement::EngagementToken;
use crate::session::{Failure, Net};

#[derive(Serialize)]
struct NewEngagement<'a> {
    group_id: &'a str,
    secret_hash: String,
    recipient: Option<&'a str>,
    expires_at: String,
}

#[derive(Deserialize)]
struct Created {
    selector: String,
}

/// Opens a seat in the room `group_id` (its delivery id) for the secret
/// whose hash is `secret_hash` (K13), and answers the selector the cell
/// minted. The bundle follows with `put_bundle`.
pub(crate) async fn create(
    net: &Net,
    group_id: &str,
    secret_hash: String,
    recipient: Option<&str>,
    expires_at: u64,
) -> Result<String, Failure> {
    let body = NewEngagement {
        group_id,
        secret_hash,
        recipient,
        expires_at: format_rfc3339(expires_at).ok_or(Failure::State)?,
    };
    let reply = net
        .signed(
            Method::POST,
            "/v1/engagements",
            Some(Body::json(&body)?),
            &[],
        )
        .await?;
    let created: Created = reply.json()?;
    let selector_ok = (1..=64).contains(&created.selector.len())
        && created
            .selector
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    if reply.status != 201 || !selector_ok {
        return Err(NetError::Unexpected.into());
    }
    Ok(created.selector)
}

#[derive(Serialize)]
struct BundleUpdate {
    epoch: u64,
    bundle: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BundlePut {
    Stored,
    /// The cell holds a later epoch's bundle: another member refreshed it.
    Stale,
    /// The invite was taken, declined, withdrawn or ended.
    Gone,
}

/// Stores the bundle sealed at `epoch`. Any member device of the room.
pub(crate) async fn put_bundle(
    net: &Net,
    selector: &str,
    epoch: u64,
    sealed: &[u8],
) -> Result<BundlePut, Failure> {
    let body = Body::json(&BundleUpdate {
        epoch,
        bundle: b64url(sealed),
    })?;
    let path = format!("/v1/engagements/{selector}/bundle");
    match net.signed(Method::PUT, &path, Some(body), &[]).await {
        Ok(_) => Ok(BundlePut::Stored),
        Err(Failure::Net(error)) if error.is(409, "stale_epoch") => Ok(BundlePut::Stale),
        Err(Failure::Net(error)) if error.is(410, "engagement_gone") => Ok(BundlePut::Gone),
        Err(failure) => Err(failure),
    }
}

/// Withdraws the seat; the same answer when there is none.
pub(crate) async fn withdraw(net: &Net, selector: &str) -> Result<(), Failure> {
    let path = format!("/v1/engagements/{selector}");
    net.signed(Method::DELETE, &path, None, &[]).await?;
    Ok(())
}

#[derive(Deserialize)]
struct Fetched {
    bundle: String,
    epoch: u64,
    expires_at: String,
}

/// The sealed bundle as the cell holds it, for the link's holder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Sealed {
    pub bundle: Vec<u8>,
    pub epoch: u64,
    pub expires_at: u64,
}

/// `None` when the invite is gone (410), whichever way it ended. The
/// bearer is proof enough: a person without an account may read it, through
/// any cell, which forwards it by the token's host.
pub(crate) async fn fetch(
    client: &Client,
    token: &EngagementToken,
) -> Result<Option<Sealed>, Failure> {
    let path = format!("/v1/engagements/{}", token.selector);
    let reply = match client
        .bearer(Method::GET, &path, &token.text(), None, &[])
        .await
    {
        Ok(reply) => reply,
        Err(error) if error.is(410, "engagement_gone") => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let fetched: Fetched = reply.json()?;
    let (Some(bundle), Some(expires_at)) =
        (unb64url(&fetched.bundle), rfc3339(&fetched.expires_at))
    else {
        return Err(NetError::Unexpected.into());
    };
    Ok(Some(Sealed {
        bundle,
        epoch: fetched.epoch,
        expires_at,
    }))
}

/// Declines the seat, with or without an account. `false` when it was
/// already gone.
pub(crate) async fn decline(client: &Client, token: &EngagementToken) -> Result<bool, Failure> {
    let path = format!("/v1/engagements/{}/decline", token.selector);
    match client
        .bearer(Method::POST, &path, &token.text(), None, &[])
        .await
    {
        Ok(_) => Ok(true),
        Err(error) if error.is(410, "engagement_gone") => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// An external commit that takes the seat.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Join {
    /// The epoch the commit ends: the bundle's.
    pub epoch: u64,
    /// Base64url of the MLS commit, its authenticated data the secret's bytes.
    pub commit: String,
    /// `<base64url of 32 random bytes>@<own cell>`.
    pub member_ref: String,
    /// Base64url SHA-256 of the delivery token of the epoch the commit begins.
    pub delivery_token_hash: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Joined {
    /// The room's delivery id and the epoch it is now at.
    Member {
        group_id: String,
        epoch: u64,
    },
    /// The room moved on: fetch the bundle again and build a new commit.
    Stale,
    Gone,
}

#[derive(Deserialize)]
struct Group {
    group_id: String,
    epoch: u64,
}

/// Takes the seat: signed by this person's device, with the link's token.
pub(crate) async fn join(
    net: &Net,
    token: &EngagementToken,
    body: &Join,
) -> Result<Joined, Failure> {
    let path = format!("/v1/engagements/{}/join", token.selector);
    let auth = [("authorization", format!("Bearer {}", token.text()))];
    match net
        .signed(Method::POST, &path, Some(Body::json(body)?), &auth)
        .await
    {
        Ok(reply) => {
            let group: Group = reply.json()?;
            Ok(Joined::Member {
                group_id: group.group_id,
                epoch: group.epoch,
            })
        }
        Err(Failure::Net(error)) if error.is(409, "stale_epoch") => Ok(Joined::Stale),
        Err(Failure::Net(error)) if error.is(410, "engagement_gone") => Ok(Joined::Gone),
        Err(failure) => Err(failure),
    }
}
