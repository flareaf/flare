//! The API reference as it is generated (ARCHITECTURE.md §5): every
//! operation of the delivery service says what refuses it, in the files a
//! client is written from.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;

use flare_server::api::docs;
use serde_json::Value;

const PROBLEM: &str = "application/problem+json";

fn document(dir: &Path, slug: &str) -> Value {
    let bytes = std::fs::read(dir.join(format!("{slug}.openapi.json"))).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// Every operation of a document: what calls it, and the operation.
fn operations(document: &Value) -> Vec<(String, &Value)> {
    let mut found = Vec::new();
    for (path, item) in document["paths"].as_object().unwrap() {
        for (method, operation) in item.as_object().unwrap() {
            if operation.get("responses").is_some() {
                found.push((format!("{method} {path}"), operation));
            }
        }
    }
    found
}

#[test]
fn every_delivery_operation_says_what_refuses_it() {
    let dir = tempfile::tempdir().unwrap();
    docs::write(dir.path()).unwrap();
    let delivery = document(dir.path(), "delivery");
    let operations = operations(&delivery);
    assert!(operations.len() > 50);

    let mut proving = 0;
    for (call, operation) in &operations {
        let responses = &operation["responses"];
        let other = &responses["default"]["content"][PROBLEM]["schema"]["$ref"];
        assert_eq!(other, "#/components/schemas/Problem", "{call}");
        let schemes = operation["security"].as_array().unwrap();
        // A refused cell signature is 403: only the other schemes ask for
        // proof with a 401.
        let named = |scheme: &Value| {
            let names = scheme.as_object().unwrap();
            names.keys().any(|name| name != "cellSignature")
        };
        if schemes.iter().any(named) {
            proving += 1;
            assert!(responses["401"]["content"][PROBLEM].is_object(), "{call}");
        } else {
            assert!(responses.get("401").is_none(), "{call}");
        }
    }
    assert!(proving > 30);

    // An operation only cells call is refused with 403, never 401.
    let home_set = &delivery["paths"]["/v1/cells/homes/{identity_key}"]["put"]["responses"];
    assert!(home_set["403"]["content"][PROBLEM].is_object());
    assert!(home_set.get("401").is_none());

    // An operation's own words for a refusal are kept.
    let claim = &delivery["paths"]["/v1/key-packages/claim"]["post"]["responses"];
    let own = "The token is unknown, spent, reset or expired, or the device signature is not one this cell accepts. Every cause is answered alike.";
    assert_eq!(claim["401"]["description"], own);

    // The introduction states the shared refusals once, before the table
    // of every operation.
    let introduction = delivery["info"]["description"].as_str().unwrap();
    let section = introduction.find("## Refusals and limits").unwrap();
    let table = introduction.find("## Every operation and its transport");
    assert!(table.is_some_and(|table| section < table));
    assert_eq!(introduction.matches("## Refusals and limits").count(), 1);
    assert!(introduction.contains("base64url without padding"));

    // The rate limits are stated there too, once for every operation. One
    // with its own words for the refusal keeps them, and none gains a line.
    assert!(introduction.contains("| `429` |"));
    let paths = &delivery["paths"];
    let create = &paths["/v1/accounts"]["post"]["responses"]["429"]["description"];
    assert_eq!(create, "Too many accounts from this network for now.");
    let challenge = &paths["/v1/auth/challenges"]["post"]["responses"];
    assert!(challenge.get("429").is_none());
}

#[test]
fn the_other_documents_are_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    docs::write(dir.path()).unwrap();
    // The content document has no operation: it answers with none of these
    // refusals.
    let content = document(dir.path(), "content");
    let text = serde_json::to_string(&content).unwrap();
    assert!(!text.contains("Refusals and limits"));
    assert!(!dir.path().join("agent-host.openapi.json").exists());
}

#[test]
fn reach_updates_are_closed_and_a_reach_generation_is_never_null() {
    let dir = tempfile::tempdir().unwrap();
    docs::write(dir.path()).unwrap();
    let delivery = document(dir.path(), "delivery");
    let schemas = &delivery["components"]["schemas"];
    let branches = schemas["ContactReachUpdate"]["oneOf"].as_array().unwrap();
    let mut actions: Vec<&str> = Vec::new();
    for branch in branches {
        assert_eq!(branch["additionalProperties"], false, "{branch}");
        actions.push(branch["properties"]["action"]["enum"][0].as_str().unwrap());
    }
    actions.sort_unstable();
    assert_eq!(actions, ["mint", "reopen", "retire_legacy", "revoke"]);
    assert_eq!(
        schemas["ContactReachPrevious"]["additionalProperties"],
        false
    );
    let statuses = &schemas["ContactReachStatus"]["enum"];
    assert_eq!(statuses, &serde_json::json!(["ready", "live", "revoked"]));

    let content = document(dir.path(), "content");
    let reach = &content["components"]["schemas"]["Reach"];
    let generation = &reach["properties"]["generation"];
    assert_eq!(generation["type"], "integer", "{generation}");
    let required = reach["required"].as_array().unwrap();
    assert!(!required.iter().any(|field| field == "generation"));
    assert!(required.iter().any(|field| field == "contact_token"));
}
