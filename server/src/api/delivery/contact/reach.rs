//! Account-wide contact grants (docs/guidelines/keys.md K3, K4;
//! ARCHITECTURE.md D4, §7): a slot is ready, live or revoked, changed by
//! compare and swap on its generation. Every answer, refusals included,
//! is `Cache-Control: no-store`: it is the signer's own state.

use axum::Json;
use axum::extract::{Path, State};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa::openapi::schema::{AdditionalProperties, Schema};
use utoipa::openapi::{OpenApi, RefOr};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use super::TAG;
use crate::api::delivery::no_store;
use crate::api::problem::{PROBLEM_JSON, Problem};
use crate::auth::extract::Device;
use crate::error::{ApiError, ApiResult};
use crate::refusal::{self, Refusal};
use crate::service;
use crate::state::AppState;
use crate::store::StoreError;
use crate::store::reach::{LegacyGrant, ReachAction, ReachChange, ReachState, ReachStatus};

/// The account-wide state of one opaque contact grant slot.
#[derive(Serialize, ToSchema)]
pub struct ContactReach {
    generation: u64,
    status: ContactReachStatus,
    /// The public half of the grant, present only while live.
    #[serde(skip_serializing_if = "Option::is_none")]
    selector: Option<String>,
}

/// `ready`: no grant, one may be minted. `live`: a grant the contact can
/// claim with. `revoked`: no grant, by the account's choice; the cell does
/// not know whether it was a block or a removal.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum ContactReachStatus {
    Ready,
    Live,
    Revoked,
}

impl From<ReachState> for ContactReach {
    fn from(state: ReachState) -> Self {
        let status = match state.status {
            ReachStatus::Ready => ContactReachStatus::Ready,
            ReachStatus::Live => ContactReachStatus::Live,
            ReachStatus::Revoked => ContactReachStatus::Revoked,
        };
        Self {
            generation: state.generation,
            status,
            selector: state.selector,
        }
    }
}

/// The single-device (F1) grant to retire: exactly the token with this
/// selector and this secret hash.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ContactReachPrevious {
    /// The F1 token's selector.
    selector: String,
    /// Base64url SHA-256 of the F1 token's secret half, as registered.
    secret_hash: String,
}

/// A change conditioned on the generation the device last read.
#[derive(Deserialize, ToSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContactReachUpdate {
    /// `ready` to `live`.
    Mint {
        generation: u64,
        selector: String,
        secret_hash: String,
        previous: Option<ContactReachPrevious>,
    },
    /// `ready`, `live` or `revoked` to `revoked`, at the next generation.
    Revoke {
        generation: u64,
        previous: Option<ContactReachPrevious>,
    },
    /// `revoked` to `ready`.
    Reopen { generation: u64 },
    /// Any state, unchanged: retires the F1 grant.
    RetireLegacy {
        generation: u64,
        previous: ContactReachPrevious,
    },
}

impl ContactReachUpdate {
    fn validate(self) -> ApiResult<ReachChange> {
        let (generation, previous, action) = match self {
            Self::Mint {
                generation,
                selector,
                secret_hash,
                previous,
            } => {
                if !service::keys::is_selector(&selector) {
                    return Err(ApiError::Unprocessable(refusal::SELECTOR));
                }
                let secret_hash = reach_bytes(&secret_hash, refusal::SECRET_HASH)?;
                let mint = ReachAction::Mint {
                    selector,
                    secret_hash,
                };
                (generation, previous, mint)
            }
            Self::Revoke {
                generation,
                previous,
            } => (generation, previous, ReachAction::Revoke),
            Self::Reopen { generation } => (generation, None, ReachAction::Reopen),
            Self::RetireLegacy {
                generation,
                previous,
            } => (generation, Some(previous), ReachAction::RetireLegacy),
        };
        let previous = match previous {
            None => None,
            Some(previous) => {
                if !service::keys::is_selector(&previous.selector) {
                    return Err(ApiError::Unprocessable(refusal::SELECTOR));
                }
                Some(LegacyGrant {
                    secret_hash: reach_bytes(&previous.secret_hash, refusal::SECRET_HASH)?,
                    selector: previous.selector,
                })
            }
        };
        Ok(ReachChange {
            generation,
            previous,
            action,
        })
    }
}

fn reach_bytes(text: &str, refusal: Refusal) -> ApiResult<[u8; 32]> {
    let mut bytes = [0; 32];
    match URL_SAFE_NO_PAD.decode_slice(text, &mut bytes) {
        Ok(32) => Ok(bytes),
        _ => Err(ApiError::Unprocessable(refusal)),
    }
}

/// Read one contact grant
///
/// Reads the slot only for the caller's own account. An untouched slot
/// starts ready at generation zero, without a selector. Every answer is
/// `Cache-Control: no-store`.
#[utoipa::path(
    get,
    path = "/v1/contact-reach/{slot}",
    tag = TAG,
    operation_id = "contact_reach_get",
    params(("slot" = String, Path, description = "32 opaque bytes, base64url without padding.")),
    responses(
        (status = 200, body = ContactReach),
        (status = 403, description = "An agent cannot read a contact grant slot.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "The slot is not 32 canonical base64url bytes (`reach_slot`).",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "decided", "source": "ARCHITECTURE.md D4"}))),
)]
pub async fn contact_reach_get(
    State(app): State<AppState>,
    auth: Device,
    Path(slot): Path<String>,
) -> ApiResult<Json<ContactReach>> {
    auth.person()?;
    let slot = reach_bytes(&slot, refusal::REACH_SLOT)?;
    let now = app.clock.unix();
    let state = app
        .store
        .contact_reach_get(&auth.device_id, auth.identity_key, slot, now)
        .await?;
    Ok(Json(state.into()))
}

/// Change one contact grant
///
/// Mint on a ready slot, revoke a slot in any state, or reopen a revoked
/// one. Every accepted change advances the generation, a revoke of a
/// revoked slot included. At generation zero, `previous` retires the
/// account's older grant with that selector and secret hash
/// (non-expiring, `many`, bound to no slot). If the account holds no live
/// grant under that selector and hash (its registration has not arrived,
/// another grant reused the selector, or another account holds it), the
/// selector is reserved so the named grant can never be registered; a
/// live token of another grant is left alone. A revoke that retires a real
/// older grant takes no slot, so it never fails on capacity. On an
/// existing slot, `retire_legacy` does the same without changing the
/// generation or state. Each slot retires one older grant. If the response
/// is lost, read the slot before trying again. Every answer is
/// `Cache-Control: no-store`.
#[utoipa::path(
    put,
    path = "/v1/contact-reach/{slot}",
    tag = TAG,
    operation_id = "contact_reach_put",
    params(("slot" = String, Path, description = "32 opaque bytes, base64url without padding.")),
    request_body = ContactReachUpdate,
    responses(
        (status = 200, body = ContactReach),
        (status = 403, description = "An agent cannot change a contact grant slot.",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 409, description = "The generation or action does not match the slot (`reach_changed`), or the mint selector is already taken, or `previous` names a live grant of this account that is not a single-device grant (`selector_taken`).",
            body = Problem, content_type = PROBLEM_JSON),
        (status = 422, description = "The slot (`reach_slot`), the selector or previous selector (`selector`), or a secret hash (`secret_hash`) has the wrong shape, or the account has reached its lifetime limit of 10,000 slots or 100,000 mints (`reach_capacity`); a slot is per contact, so re-adding someone reuses theirs.",
            body = Problem, content_type = PROBLEM_JSON),
    ),
    security(("deviceSignature" = [])),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "decided", "source": "ARCHITECTURE.md D4"}))),
)]
pub async fn contact_reach_put(
    State(app): State<AppState>,
    auth: Device,
    Path(slot): Path<String>,
    Json(body): Json<ContactReachUpdate>,
) -> ApiResult<Json<ContactReach>> {
    auth.person()?;
    let slot = reach_bytes(&slot, refusal::REACH_SLOT)?;
    let change = body.validate()?;
    let now = app.clock.unix();
    let state = app
        .store
        .contact_reach_put(&auth.device_id, auth.identity_key, slot, change, now)
        .await
        .map_err(|error| match error {
            StoreError::Conflict => ApiError::Conflict(refusal::SELECTOR_TAKEN),
            StoreError::Refused(refusal::REACH_CHANGED) => {
                ApiError::Conflict(refusal::REACH_CHANGED)
            }
            StoreError::Refused(refusal::REACH_CAPACITY) => {
                ApiError::Unprocessable(refusal::REACH_CAPACITY)
            }
            other => other.into(),
        })?;
    Ok(Json(state.into()))
}

/// Closes each action of `ContactReachUpdate` to unknown fields, as the
/// server reads it: utoipa leaves an enum's branches open.
pub(crate) fn close_update_branches(document: &mut OpenApi) {
    let schemas = document
        .components
        .as_mut()
        .and_then(|components| components.schemas.get_mut("ContactReachUpdate"));
    let Some(RefOr::T(Schema::OneOf(update))) = schemas else {
        return;
    };
    for branch in &mut update.items {
        if let RefOr::T(Schema::Object(object)) = branch {
            object.additional_properties = Some(Box::new(AdditionalProperties::FreeForm(false)));
        }
    }
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(contact_reach_get, contact_reach_put))
        .layer(axum::middleware::map_response(no_store))
}
