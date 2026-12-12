//! Guarded metadata fetch and exact redirect binding (docs/guidelines/agents.md A5).
#![allow(clippy::unwrap_used)]

use super::*;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[test]
fn public_resolution_refuses_any_non_public_answer() {
    let public: SocketAddr = "8.8.8.8:443".parse().unwrap();
    let public_v6 = "[2606:4700::1111]:443".parse().unwrap();
    assert!(vetted(vec![public, public_v6]).is_ok());
    assert!(vetted(Vec::new()).is_err());
    for private in [
        "0.1.0.2:443",
        "10.0.0.1:443",
        "100.64.0.1:443",
        "127.0.0.2:443",
        "169.254.169.254:443",
        "172.31.0.1:443",
        "192.0.0.1:443",
        "192.0.2.1:443",
        "192.168.0.1:443",
        "198.18.0.1:443",
        "198.51.100.1:443",
        "203.0.113.1:443",
        "224.0.0.1:443",
        "240.0.0.1:443",
        "[::]:443",
        "[::1]:443",
        "[::ffff:8.8.8.8]:443",
        "[64:ff9b::c000:201]:443",
        "[2001:db8::1]:443",
        "[2002:c0a8:1::1]:443",
        "[3fff::1]:443",
        "[fc00::1]:443",
        "[fe80::1]:443",
    ] {
        assert!(
            vetted(vec![public, private.parse().unwrap()]).is_err(),
            "{private}"
        );
    }
}

#[test]
fn only_explicit_local_cells_can_allow_explicit_loopback() {
    let mut cell = CellAddr {
        host: "localhost:4181".into(),
        base: "http://127.0.0.1:4181".into(),
    };
    assert!(local_cell(&cell));
    cell.host = "cell.example:4181".into();
    assert!(!local_cell(&cell));
    assert!(parse("http://127.0.0.1:4101/client", false, true).is_err());
    assert!(parse("http://localhost:4101/client", true, true).is_ok());
    for invalid in [
        "http://127.1/client",
        "http://2130706433/client",
        "http://[::1]/client",
        "http://localhost./client",
        "https://127.0.0.1/client",
        "https://127.1/client",
        "https://[::ffff:127.0.0.1]/client",
        "https://device.local/client",
        "https://@app.example/client",
        "https:///app.example/client",
        "https://app.example/",
        "https://app.example/client#",
        "https://app.example/client name",
        "//app.example/client",
    ] {
        assert!(parse(invalid, true, true).is_err(), "{invalid}");
    }
}

#[test]
fn metadata_must_name_the_literal_client_and_registered_redirect() {
    let id = "https://app.example:443/client";
    let redirect = "https://app.example:443/callback?entry=one";
    let url = parse(id, false, true).unwrap();
    let doc = |client_id| {
        json!({
            "client_id": client_id,
            "client_name": "  A\u{202E}pp  Example ",
            "redirect_uris": [redirect],
        })
        .to_string()
    };
    let body = doc(id);
    let client = from_document(id, &url, Some(redirect), false, body.as_bytes()).unwrap();
    assert_eq!(
        (client.client_id(), client.name(), client.origin()),
        (id, "App Example", "https://app.example")
    );
    assert!(
        from_document(
            id,
            &url,
            Some("https://app.example/callback?entry=one"),
            false,
            body.as_bytes()
        )
        .is_err()
    );
    assert!(from_document(id, &url, None, false, doc(url.as_str()).as_bytes()).is_err());
}

async fn local_response(response: impl FnOnce(&str) -> String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/client", listener.local_addr().unwrap());
    let response = response(&url);
    let _server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(socket.read_u8().await.unwrap());
        }
        // Rejection may close the socket before the server sends the body.
        let _ = socket.write_all(response.as_bytes()).await;
    });
    url
}

#[tokio::test]
async fn metadata_get_does_not_follow_redirects_or_read_past_its_cap() {
    let url = local_response(|url| {
        let body = json!({"client_id": url, "redirect_uris": ["https://app.example/callback"]});
        format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{body}")
    })
    .await;
    assert_eq!(verify(&url, None, true).await.unwrap().host(), "127.0.0.1");
    let redirect = local_response(|_| {
        "HTTP/1.1 302 Found\r\nLocation: /another\r\nContent-Length: 0\r\n\r\n".into()
    })
    .await;
    assert!(matches!(
        verify(&redirect, None, true).await,
        Err(NetError::Unexpected)
    ));
    let oversized = local_response(|url| {
        let body = json!({"client_id": url, "redirect_uris": ["https://app.example/callback"]});
        format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}{}",
            " ".repeat(MAX_BODY),
            body
        )
    })
    .await;
    assert!(matches!(
        verify(&oversized, None, true).await,
        Err(NetError::Unexpected)
    ));
}
