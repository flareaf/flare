//! Host paths never over HTTP: every path answers `files_off`, even for a
//! loopback client on a loopback origin, and `--files` is refused there
//! (docs/guidelines/agents.md A11; ARCHITECTURE.md §6).

use flare_core::outcome::Roles;
use serde_json::json;

use crate::fixture::{ALL_ROLES, Issuer, NAME, result};
use crate::pairing_fixture::{Sponsor, cell};
use crate::support::Terminal;
use crate::wire::Client;

#[tokio::test]
async fn http_host_paths_are_always_files_off() {
    let cell = cell();
    let sponsor = Sponsor::start(&cell).await;
    // A loopback origin and a client whose only redirect is loopback.
    let issuer = Issuer::start(&cell).await;
    let client = Client::start(NAME).await;
    let roles = Roles {
        send_files: true,
        ..ALL_ROLES
    };
    let (_, code) = issuer.pair(&sponsor, &client, roles).await;
    let tokens = issuer.redeem(&client, &code).await;
    let calls = [
        (
            "attachment_get",
            json!({"conversation_id":"chat","message_id":"m","index":0,"save_to":"a.bin"}),
        ),
        (
            "attachment_send",
            json!({"conversation_id":"chat","path":"a.bin","media_type":"text/plain"}),
        ),
        (
            "document_send",
            json!({"conversation_id":"chat","path":"plan.md"}),
        ),
    ];
    for (tool, args) in calls {
        let off = issuer.tool(&tokens.access, tool, args).await;
        assert_eq!(
            result(&off)["structuredContent"]["error"],
            "files_off",
            "{tool}"
        );
    }

    // The flag itself is refused next to --http, before anything starts.
    let terminal = Terminal::new(&cell);
    let root = tempfile::tempdir().unwrap();
    let args = [
        "mcp",
        "--http",
        "--public-url",
        "http://127.0.0.1:8740",
        "--files",
        root.path().to_str().unwrap(),
    ];
    let refused = terminal.command(&args).output().unwrap();
    assert_eq!(refused.status.code(), Some(2));
}
