//! Task 08: engagements that do not run their course, between an MCP
//! harness, its sponsor and terminals: a person declines, and a link made
//! for one person is refused to another (docs/guidelines/agents.md A8–A10;
//! docs/guidelines/envelopes.md E7, E8; docs/guidelines/keys.md K13).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "mcp_engagement/fixture.rs"]
#[allow(dead_code)]
mod fixture;
#[path = "mcp_stdio/pair.rs"]
#[allow(dead_code)]
mod pair;
#[path = "agent_pair/fixture.rs"]
#[allow(dead_code)]
mod pairing_fixture;
#[path = "mcp_stdio/process.rs"]
#[allow(dead_code)]
mod process;
mod support;

use flare_core::engagement::AcceptEngagement;
use flare_core::outcome::TakeHandle;
use serde_json::{Value, json};

use fixture::{ask, confirm, states, until, with_link};
use pair::{Paired, eventually};
use pairing_fixture::{Sponsor, cell};
use process::{MCP, Mcp, data, error_code, private_chat};
use support::Terminal;

#[tokio::test]
async fn a_person_declines_from_a_terminal_and_the_harness_hears_it() {
    let cell = cell();
    let pairing = Paired::start(&cell).await;
    let mut host = Mcp::start(&pairing.terminal, MCP);
    private_chat(&mut host).await;
    let created = host.tool("engagement_create", ask()).await;
    let id = data(&created)["engagement_id"].as_str().unwrap().to_owned();
    let link = confirm(&pairing.sponsor.core, &id).await;
    let mut heard = Vec::new();
    until(&mut host, "ready", &mut heard).await;

    // No account is needed to see or decline what a link offers.
    let person = Terminal::new(&cell);
    let (code, preview) = with_link(&person, &["engagement", "open", "-"], &link);
    assert_eq!(code, 0);
    assert_eq!(preview[0]["recipientIsMe"], Value::Null);
    let (code, declined) = with_link(&person, &["engagement", "decline", "-"], &link);
    assert_eq!(code, 0);
    assert_eq!(declined[0]["status"], "declined");
    let (code, again) = with_link(&person, &["engagement", "decline", "-"], &link);
    assert_eq!((code, &again[0]["code"]), (1, &json!("gone")));

    let event = until(&mut host, "closed", &mut heard).await;
    assert_eq!(event["id"], id.as_str());
    assert_eq!(states(&heard), ["ready", "declined", "closed"]);
    let list = host.tool("engagement_list", json!({})).await;
    assert_eq!(data(&list)[0]["state"], "closed");
    host.finish().await;
}

#[tokio::test]
async fn a_link_for_one_handle_is_refused_to_another_person() {
    let cell = cell();
    let pairing = Paired::start(&cell).await;
    let recipient = Sponsor::start(&cell).await;
    // A new cell's key log takes a few seconds to sign its first head.
    eventually(|| async {
        matches!(
            recipient.core.take_handle("rae_engaged").await,
            TakeHandle::Taken { .. }
        )
        .then_some(())
    })
    .await;
    let mut host = Mcp::start(&pairing.terminal, MCP);
    private_chat(&mut host).await;
    let mut nobody = ask();
    nobody["recipient_handle"] = json!("nobody_holds_this");
    let refused = host.tool("engagement_create", nobody).await;
    assert_eq!(error_code(&refused), "no_such_recipient");

    let mut for_rae = ask();
    for_rae["recipient_handle"] = json!("rae_engaged");
    // The key log's head names a new handle within moments.
    let mut tries = 0;
    let id = loop {
        let created = host.tool("engagement_create", for_rae.clone()).await;
        if created["isError"] == false {
            break data(&created)["engagement_id"].as_str().unwrap().to_owned();
        }
        assert_eq!(error_code(&created), "no_such_recipient");
        tries += 1;
        assert!(tries < 150, "the handle never became provable");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    };
    let link = confirm(&pairing.sponsor.core, &id).await;
    let mut heard = Vec::new();
    until(&mut host, "ready", &mut heard).await;

    let other = Terminal::new(&cell);
    assert_eq!(other.one(&["create", "Ben"])["state"], "ready");
    let (code, preview) = with_link(&other, &["engagement", "open", "-"], &link);
    assert_eq!(code, 0);
    assert_eq!(preview[0]["recipientIsMe"], false);
    let (code, refused) = with_link(&other, &["engagement", "accept", "-"], &link);
    assert_eq!((code, &refused[0]["code"]), (1, &json!("not_for_you")));

    assert!(matches!(
        recipient.core.accept_engagement(&link).await,
        AcceptEngagement::Joined { .. }
    ));
    until(&mut host, "joined", &mut heard).await;
    assert_eq!(states(&heard), ["ready", "joined"]);
    host.finish().await;
}
