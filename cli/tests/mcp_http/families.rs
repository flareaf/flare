//! OAuth token family isolation and MCP notification delivery (RFC 6749;
//! ARCHITECTURE.md §6; docs/guidelines/agents.md A4).

use flare_core::outcome::Send;

use super::fixture::Tokens;
use super::*;

#[tokio::test]
async fn refresh_reuse_only_kills_its_own_family_and_cursors_are_independent() {
    let cell = cell();
    let sponsor = Sponsor::start(&cell).await;
    let issuer = Issuer::start(&cell).await;
    let client = Client::start(NAME).await;
    let (id, code) = issuer.pair(&sponsor, &client, ALL_ROLES).await;
    let first = issuer.redeem(&client, &code).await;
    let chat = agent(&sponsor, &id, Some("127.0.0.1"))
        .await
        .chat_id
        .unwrap();
    let second_code = issuer.reauthorize(&sponsor, &client, &chat).await;
    let second = issuer.redeem(&client, &second_code).await;

    for token in [&first.access, &second.access] {
        let _ = messages(&issuer, token, 1).await;
    }
    let Send::Queued { message } = sponsor
        .core
        .send(&chat, "Independent notification".into())
        .await
    else {
        panic!("sponsor message not queued");
    };
    for token in [&first.access, &second.access] {
        let page = messages(&issuer, token, 8).await;
        assert!(
            page.as_array()
                .unwrap()
                .iter()
                .any(|row| row["message_id"] == message.id)
        );
    }
    let later = messages(&issuer, &first.access, 1).await;
    assert!(
        !later
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["message_id"] == message.id)
    );

    let rotated = Tokens::read(&issuer.refresh(&client, &first.refresh).await);
    assert!(
        rotated.access != first.access && rotated.refresh != first.refresh,
        "refresh must rotate secrets"
    );
    assert_eq!(rotated.scope, first.scope);
    assert_eq!(
        issuer
            .rpc(Some(&rotated.access), None, "tools/list", json!({}))
            .await
            .status,
        200
    );
    invalid_grant(&issuer.refresh(&client, &first.refresh).await);
    invalid_grant(&issuer.refresh(&client, &rotated.refresh).await);
    unauthorized(&issuer, Some(&rotated.access)).await;
    assert_eq!(
        issuer
            .rpc(Some(&second.access), None, "tools/list", json!({}))
            .await
            .status,
        200
    );

    let revoke = issuer
        .post(
            "/revoke",
            &[("client_id", &client.id), ("token", &second.refresh)],
        )
        .await;
    let unknown = issuer
        .post(
            "/revoke",
            &[("client_id", &client.id), ("token", "unknown")],
        )
        .await;
    assert_eq!(revoke.status, 200);
    assert_eq!(unknown.status, 200);
    assert!(
        revoke.body == unknown.body,
        "revocation leaked token existence"
    );
    unauthorized(&issuer, Some(&second.access)).await;
}

async fn messages(issuer: &Issuer, token: &str, seconds: u32) -> Value {
    let reply = issuer
        .tool(token, "messages_wait", json!({"timeout_seconds": seconds}))
        .await;
    tool_data(&reply)["messages"].take()
}
