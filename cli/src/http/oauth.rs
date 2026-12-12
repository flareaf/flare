//! Authorization-code + S256 and rotating refresh for this single sponsored
//! MCP resource (RFC 6749, 7009, 7636, 8707, 9207; ARCHITECTURE.md §6).

use std::sync::Arc;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use flare_core::agents::oauth::{OAuthError, Tokens};
use flare_core::net::app_metadata::verify;
use hyper::StatusCode;
use serde_json::json;
use url::Url;

use super::reply::{Reply, html, json as json_reply, problem, redirect};
use super::{
    State, form, pages,
    signin::{self, Attempt, Phase},
};

pub(super) async fn authorize(state: Arc<State>, query: Option<&str>) -> Reply {
    let invalid = || {
        problem(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "invalid app sign-in request",
        )
    };
    let Some(mut fields) = query.and_then(|query| form::parse(query.as_bytes())) else {
        return invalid();
    };
    if fields.get("response_type").map(String::as_str) != Some("code")
        || fields.get("code_challenge_method").map(String::as_str) != Some("S256")
        || fields.get("resource") != Some(&state.resource)
    {
        return invalid();
    }
    let (Some(client_id), Some(redirect), Some(challenge)) = (
        fields.remove("client_id"),
        fields.remove("redirect_uri"),
        fields.remove("code_challenge"),
    ) else {
        return invalid();
    };
    let csrf = fields.remove("state");
    if !canonical_challenge(&challenge)
        || csrf.as_ref().is_some_and(|value| value.len() > 1024)
        || client_id.len() > 2048
        || redirect.len() > 2048
        || reserved_callback_fields(&redirect)
    {
        return invalid();
    }
    let known = match state.core.host_oauth_identity().await {
        Ok(known) => known,
        Err(OAuthError::InvalidGrant) => return foreign_app(),
        Err(_) => {
            return problem(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "agent host is unavailable",
            );
        }
    };
    if known.as_ref().is_some_and(|pinned| {
        Url::parse(pinned)
            .ok()
            .zip(Url::parse(&client_id).ok())
            .is_none_or(|(pinned, client)| pinned.origin() != client.origin())
    }) {
        return foreign_app();
    }
    let local = state.issuer.scheme() == "http" && state.core.host_oauth_loopback_cell();
    let Ok(client) = verify(&client_id, Some(&redirect), local).await else {
        return invalid();
    };
    let Some(attempt) = state.signins.reserve(signin::Request {
        client,
        redirect,
        challenge,
        state: csrf,
    }) else {
        return problem(
            StatusCode::TOO_MANY_REQUESTS,
            "authorization_pending",
            "another sign-in is awaiting the sponsor",
        );
    };
    signin::launch(Arc::clone(&state), Arc::clone(&attempt), known.is_some());
    attempt.started().await;
    view(&state, &attempt)
}

pub(super) async fn wait(state: Arc<State>, query: Option<&str>) -> Reply {
    let attempt = query
        .and_then(|query| form::parse(query.as_bytes()))
        .and_then(|mut fields| {
            let id = fields.remove("sid")?;
            fields.is_empty().then(|| state.signins.get(&id)).flatten()
        });
    attempt.as_deref().map_or_else(
        || {
            html(
                StatusCode::BAD_REQUEST,
                pages::stopped(
                    "This sign-in has ended",
                    "Start again from the app you want to connect.",
                ),
            )
        },
        |attempt| view(&state, attempt),
    )
}

fn view(state: &State, attempt: &Attempt) -> Reply {
    loop {
        if let Some(outcome) = attempt.take_redirect() {
            state.signins.release(attempt);
            let Ok(mut callback) = Url::parse(&attempt.input.redirect) else {
                return problem(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "invalid_redirect",
                    "could not redirect",
                );
            };
            {
                let mut query = callback.query_pairs_mut();
                match outcome {
                    Ok(code) => {
                        query.append_pair("code", &code);
                    }
                    Err(()) => {
                        query.append_pair("error", "access_denied");
                    }
                }
                if let Some(value) = &attempt.input.state {
                    query.append_pair("state", value);
                }
                query.append_pair("iss", state.origin());
            }
            return redirect(callback.as_str());
        }
        let phase = attempt.phase();
        let (code, words) = match &*phase {
            Phase::Pairing { code, words } => (Some(code.as_str()), words.as_ref()),
            Phase::Starting | Phase::Sponsor => (None, None),
            // Approval may have arrived since take_redirect. Retry outside the
            // watch guard, which the one-use handoff must acquire for writing.
            Phase::Approved(_) | Phase::Denied => continue,
            Phase::Consumed => {
                return html(
                    StatusCode::BAD_REQUEST,
                    pages::stopped(
                        "This sign-in has ended",
                        "Start again from the app you want to connect.",
                    ),
                );
            }
        };
        return html(
            StatusCode::OK,
            pages::waiting(
                &attempt.input.client,
                state.origin(),
                &attempt.id,
                code,
                words,
            ),
        );
    }
}

fn foreign_app() -> Reply {
    html(
        StatusCode::BAD_REQUEST,
        pages::stopped(
            "This host serves another app",
            "A different app needs its own agent. Start flare mcp --http with a new --agent name.",
        ),
    )
}

fn canonical_challenge(challenge: &str) -> bool {
    let mut digest = [0_u8; 33];
    challenge.len() == 43 && URL_SAFE_NO_PAD.decode_slice(challenge, &mut digest) == Ok(32)
}

fn reserved_callback_fields(raw: &str) -> bool {
    Url::parse(raw).map_or(true, |url| {
        url.query_pairs().any(|(key, _)| {
            matches!(
                key.as_ref(),
                "code" | "state" | "iss" | "error" | "error_description" | "error_uri"
            )
        })
    })
}

pub(super) async fn token(state: &State, body: &[u8]) -> Reply {
    let Some(fields) = form::parse(body) else {
        return token_error("invalid_request");
    };
    let field = |name| {
        fields
            .get(name)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    };
    let (Some(kind), Some(client_id), Some(resource)) =
        (field("grant_type"), field("client_id"), field("resource"))
    else {
        return token_error("invalid_request");
    };
    if resource != state.resource {
        return token_error("invalid_grant");
    }
    let (tokens, sign_in) = match kind {
        "authorization_code" => {
            let (Some(code), Some(verifier), Some(redirect)) =
                (field("code"), field("code_verifier"), field("redirect_uri"))
            else {
                return token_error("invalid_request");
            };
            (
                state
                    .core
                    .oauth_exchange(code, verifier, redirect, client_id, resource)
                    .await,
                true,
            )
        }
        "refresh_token" => {
            let Some(refresh) = field("refresh_token") else {
                return token_error("invalid_request");
            };
            (
                state.core.oauth_refresh(refresh, client_id, resource).await,
                false,
            )
        }
        _ => return token_error("unsupported_grant_type"),
    };
    match tokens {
        Ok(tokens) => {
            let _ = state.core.host_oauth_used(client_id, sign_in).await;
            grant(&tokens)
        }
        Err(OAuthError::InvalidRequest) => token_error("invalid_request"),
        Err(OAuthError::Ended | OAuthError::InvalidGrant) => token_error("invalid_grant"),
        Err(_) => json_reply(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({"error":"temporarily_unavailable"}),
        ),
    }
}

pub(super) async fn revoke(state: &State, body: &[u8]) -> Reply {
    let Some(fields) = form::parse(body) else {
        return token_error("invalid_request");
    };
    let (Some(token), Some(client)) = (fields.get("token"), fields.get("client_id")) else {
        return token_error("invalid_request");
    };
    match state
        .core
        .oauth_revoke(token, client, &state.resource)
        .await
    {
        Ok(()) | Err(OAuthError::InvalidGrant | OAuthError::Ended) => {
            json_reply(StatusCode::OK, &json!({}))
        }
        Err(OAuthError::InvalidRequest) => token_error("invalid_request"),
        Err(_) => json_reply(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({"error":"temporarily_unavailable"}),
        ),
    }
}

fn grant(tokens: &Tokens) -> Reply {
    json_reply(
        StatusCode::OK,
        &json!({
            "access_token":tokens.access_token, "refresh_token":tokens.refresh_token,
            "token_type":"Bearer", "expires_in":tokens.expires_in, "scope":tokens.scope,
        }),
    )
}

fn token_error(code: &str) -> Reply {
    json_reply(StatusCode::BAD_REQUEST, &json!({"error":code}))
}
