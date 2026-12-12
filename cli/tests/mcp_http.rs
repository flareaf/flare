//! Real CLI issuer, MCP HTTP client, sponsor and cell (ARCHITECTURE.md §6;
//! roadmap decisions 18 and 40; docs/guidelines/agents.md A5).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "mcp_http/documents.rs"]
mod documents;
#[path = "mcp_http/families.rs"]
mod families;
#[path = "mcp_http/files.rs"]
mod files;
#[path = "mcp_http/fixture.rs"]
mod fixture;
#[path = "mcp_http/html.rs"]
mod html;
#[path = "agent_pair/fixture.rs"]
#[allow(dead_code)]
mod pairing_fixture;
mod support;
#[path = "mcp_http/wire.rs"]
mod wire;

use flare_core::outcome::{RevokeAgent, Roles};
use serde_json::{Value, json};

use fixture::{ALL_ROLES, Issuer, NAME, REVISION, VERIFIER, agent, eventually, result};
use pairing_fixture::{Sponsor, cell};
use wire::{Client, Response, request};

const RESOURCE_METADATA: &str = "/.well-known/oauth-protected-resource";

#[tokio::test]
async fn metadata_names_this_host_and_s256() {
    let cell = cell();
    let issuer = Issuer::start(&cell).await;
    let resource = issuer
        .get(RESOURCE_METADATA)
        .await
        .json(200, "application/json");
    assert_eq!(resource["resource"], issuer.resource);
    assert_eq!(resource["authorization_servers"], json!([issuer.origin]));
    assert_eq!(resource["bearer_methods_supported"], json!(["header"]));
    assert_eq!(
        resource["scopes_supported"],
        json!(["read", "send", "react", "ask", "files"])
    );
    let auth = issuer
        .get("/.well-known/oauth-authorization-server")
        .await
        .json(200, "application/json");
    assert_eq!(auth["issuer"], issuer.origin);
    assert_eq!(
        auth["authorization_endpoint"],
        format!("{}/authorize", issuer.origin)
    );
    assert_eq!(auth["token_endpoint"], format!("{}/token", issuer.origin));
    assert_eq!(
        auth["revocation_endpoint"],
        format!("{}/revoke", issuer.origin)
    );
    assert_eq!(auth["code_challenge_methods_supported"], json!(["S256"]));
    assert_eq!(
        auth["grant_types_supported"],
        json!(["authorization_code", "refresh_token"])
    );
    assert_eq!(auth["response_types_supported"], json!(["code"]));
    assert_eq!(auth["scopes_supported"], resource["scopes_supported"]);
    assert_eq!(auth["client_id_metadata_document_supported"], true);
    assert_eq!(auth["authorization_response_iss_parameter_supported"], true);
    assert!(auth["registration_endpoint"].is_null());
}

#[tokio::test]
async fn sign_in_pairs_and_issues_tokens() {
    let cell = cell();
    let sponsor = Sponsor::start(&cell).await;
    let issuer = Issuer::start(&cell).await;
    let client = Client::start(NAME).await;
    let (id, code) = issuer.pair(&sponsor, &client, ALL_ROLES).await;
    let tokens = issuer.redeem(&client, &code).await;
    assert_eq!(tokens.scope, "read send react ask");
    let initialize = issuer
        .rpc(
            Some(&tokens.access),
            Some(&client.origin),
            "initialize",
            json!({"protocolVersion": REVISION}),
        )
        .await;
    assert_eq!(result(&initialize)["protocolVersion"], REVISION);
    mcp_http_envelope(&issuer, &tokens.access).await;
    let list = issuer
        .rpc(
            Some(&tokens.access),
            Some(&issuer.origin),
            "tools/list",
            json!({}),
        )
        .await;
    assert!(
        result(&list)["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "conversations_list")
    );
    let private = issuer
        .tool(&tokens.access, "conversations_list", json!({}))
        .await;
    assert!(
        tool_data(&private)
            .as_array()
            .unwrap()
            .iter()
            .any(|chat| chat["with_sponsor"] == true)
    );
    let signed = agent(&sponsor, &id, Some("127.0.0.1")).await;
    assert_eq!(signed.roles, ALL_ROLES);
    assert_eq!(signed.proven_url.as_deref(), Some(client.id.as_str()));
    assert_eq!(signed.ai.unwrap().name, NAME);
}

#[tokio::test]
async fn code_rejects_wrong_verifier_redirect_resource_and_reuse() {
    let cell = cell();
    let sponsor = Sponsor::start(&cell).await;
    let issuer = Issuer::start(&cell).await;
    let client = Client::start(NAME).await;
    let (_, code) = issuer.pair(&sponsor, &client, ALL_ROLES).await;
    for (verifier, redirect, resource) in [
        (
            "abcdefghijabcdefghijklmnopqrstuvwxyz0123456789",
            client.redirect.as_str(),
            issuer.resource.as_str(),
        ),
        (
            VERIFIER,
            &format!("{}-other", client.redirect),
            &issuer.resource,
        ),
        (
            VERIFIER,
            &client.redirect,
            &format!("{}/other", issuer.origin),
        ),
    ] {
        invalid_grant(
            &issuer
                .exchange(&client, &code, verifier, redirect, resource)
                .await,
        );
    }
    issuer.redeem(&client, &code).await;
    invalid_grant(
        &issuer
            .exchange(&client, &code, VERIFIER, &client.redirect, &issuer.resource)
            .await,
    );
}

#[tokio::test]
async fn no_token_is_401_with_resource_metadata() {
    let cell = cell();
    let issuer = Issuer::start(&cell).await;
    unauthorized(&issuer, None).await;
}

#[tokio::test]
async fn foreign_origin_and_ungranted_role_are_403() {
    let cell = cell();
    let sponsor = Sponsor::start(&cell).await;
    let issuer = Issuer::start(&cell).await;
    let client = Client::start(NAME).await;
    let foreign = Client::start("A different loopback origin").await;
    let (_, code) = issuer
        .pair(
            &sponsor,
            &client,
            Roles {
                read: true,
                ..Roles::default()
            },
        )
        .await;
    let tokens = issuer.redeem(&client, &code).await;
    assert_eq!(tokens.scope, "read");
    let allowed = issuer
        .rpc(
            Some(&tokens.access),
            Some(&client.origin),
            "tools/list",
            json!({}),
        )
        .await;
    let _ = result(&allowed);
    let denied = issuer
        .rpc(
            Some(&tokens.access),
            Some(&foreign.origin),
            "tools/list",
            json!({}),
        )
        .await;
    let _ = denied.json(403, "application/problem+json");
    let rooms = tool_data(
        &issuer
            .tool(&tokens.access, "conversations_list", json!({}))
            .await,
    );
    let room = rooms
        .as_array()
        .unwrap()
        .iter()
        .find(|chat| chat["with_sponsor"] == true)
        .unwrap();
    let denied = issuer
        .tool(
            &tokens.access,
            "message_send",
            json!({"conversation_id": room["conversation_id"], "text": "No send consent"}),
        )
        .await;
    let _ = denied.json(403, "application/problem+json");
    assert_eq!(
        denied.header("www-authenticate"),
        "Bearer error=\"insufficient_scope\", scope=\"send\""
    );
    // Engagement tools: create and close act for the sponsor; list reads.
    let create = json!({"title":"Q","purpose":"","opener":""});
    let close = json!({"engagement_id":"any"});
    for (name, arguments) in [("engagement_create", create), ("engagement_close", close)] {
        let denied = issuer.tool(&tokens.access, name, arguments).await;
        let _ = denied.json(403, "application/problem+json");
        let scope = denied.header("www-authenticate");
        assert!(scope.ends_with("scope=\"send\""));
    }
    let listed = issuer.tool(&tokens.access, "engagement_list", json!({}));
    assert_eq!(tool_data(&listed.await), json!([]));
}

#[tokio::test]
async fn authorize_rejects_unsafe_metadata_redirect_and_audience_before_pairing() {
    let cell = cell();
    let issuer = Issuer::start(&cell).await;
    let client = Client::start(NAME).await;
    for (id, redirect, resource) in [
        (
            client.id.as_str(),
            format!("{}-other", client.redirect),
            issuer.resource.as_str(),
        ),
        (
            &format!("{}/oversized.json", client.origin),
            client.redirect.clone(),
            &issuer.resource,
        ),
        (
            &format!("{}/redirect.json", client.origin),
            client.redirect.clone(),
            &issuer.resource,
        ),
        (
            &format!("{}#fragment", client.id),
            client.redirect.clone(),
            &issuer.resource,
        ),
        (
            &client.id,
            client.redirect.clone(),
            &format!("{}/elsewhere", issuer.origin),
        ),
    ] {
        let denied = issuer.authorize(id, &redirect, resource).await;
        let _ = denied.json(400, "application/problem+json");
        assert!(!denied.body.contains("data-code"));
        assert!(!denied.body.contains("/authorize/wait"));
    }
}

#[tokio::test]
async fn sign_out_leaves_the_private_room_but_revocation_ends_new_tokens() {
    let cell = cell();
    let sponsor = Sponsor::start(&cell).await;
    let issuer = Issuer::start(&cell).await;
    let client = Client::start(NAME).await;
    let (id, code) = issuer.pair(&sponsor, &client, ALL_ROLES).await;
    let tokens = issuer.redeem(&client, &code).await;
    let chat = agent(&sponsor, &id, Some("127.0.0.1"))
        .await
        .chat_id
        .unwrap();
    assert!(sponsor.core.sign_out_app(&id).await);
    let signed_out = agent(&sponsor, &id, None).await;
    assert_eq!(signed_out.chat_id.as_deref(), Some(chat.as_str()));
    assert!(!signed_out.revoked);
    unauthorized(&issuer, Some(&tokens.access)).await;
    invalid_grant(&issuer.refresh(&client, &tokens.refresh).await);

    let code = issuer.reauthorize(&sponsor, &client, &chat).await;
    let tokens = issuer.redeem(&client, &code).await;
    assert_eq!(
        issuer
            .rpc(Some(&tokens.access), None, "tools/list", json!({}))
            .await
            .status,
        200
    );
    assert!(matches!(
        sponsor.core.revoke_agent(&id).await,
        RevokeAgent::Revoked { .. }
    ));
    eventually(|| async {
        let response = issuer
            .rpc(Some(&tokens.access), None, "tools/list", json!({}))
            .await;
        match response.status {
            200 => None,
            401 => Some(()),
            status => panic!("unexpected status after retiring credential: {status}"),
        }
    })
    .await;
    // The host can already fail closed while its independent mailbox
    // challenge still distinguishes a broken stream from verified revoke.
    eventually(|| async {
        let refresh = issuer.refresh(&client, &tokens.refresh).await;
        match refresh.status {
            400 => {
                invalid_grant(&refresh);
                Some(())
            }
            503 => {
                assert_eq!(
                    refresh.json(503, "application/json")["error"],
                    "temporarily_unavailable"
                );
                None
            }
            status => panic!("unexpected refresh status after retiring credential: {status}"),
        }
    })
    .await;
    unauthorized(&issuer, Some(&tokens.access)).await;
}

fn invalid_grant(response: &Response) {
    assert_eq!(
        response.json(400, "application/json")["error"],
        "invalid_grant"
    );
}

async fn unauthorized(issuer: &Issuer, token: Option<&str>) {
    let response = issuer
        .rpc(
            token,
            None,
            "initialize",
            json!({"protocolVersion": REVISION}),
        )
        .await;
    let _ = response.json(401, "application/problem+json");
    assert_eq!(
        response.header("www-authenticate"),
        format!(
            "Bearer resource_metadata=\"{}{RESOURCE_METADATA}\", scope=\"read\"",
            issuer.origin
        )
    );
}

fn tool_data(response: &Response) -> Value {
    let mut value = result(response);
    assert_eq!(value["isError"], false);
    value["structuredContent"].take()
}

async fn mcp_http_envelope(issuer: &Issuer, token: &str) {
    let auth = format!("Bearer {token}");
    let notification = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
    let mut headers = [
        ("Authorization", auth.as_str()),
        ("Content-Type", "application/json"),
        ("Accept", "application/json, text/event-stream"),
        ("MCP-Protocol-Version", REVISION),
        ("Mcp-Method", "notifications/initialized"),
    ];
    let reply = request(issuer.addr, "POST", "/mcp", &headers, notification).await;
    assert_eq!(reply.status, 202);
    assert!(reply.body.is_empty());
    headers[4].1 = "tools/list";
    let denied = request(issuer.addr, "POST", "/mcp", &headers, notification).await;
    let _ = denied.json(400, "application/problem+json");
    headers[4].1 = "notifications/initialized";
    headers[3].1 = "2025-03-26";
    let denied = request(issuer.addr, "POST", "/mcp", &headers, notification).await;
    let _ = denied.json(400, "application/problem+json");
}
