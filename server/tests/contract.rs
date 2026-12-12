//! Contract: every decided or implied operation of the delivery document is built (ARCHITECTURE.md §5; server/src/api/annotate.rs).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::collections::BTreeSet;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use flare_server::refusal;
use serde_json::Value;
use support::{TestCell, TestResponse};

fn document() -> Value {
    serde_json::to_value(flare_server::api::delivery().1).unwrap()
}

/// A syntactically valid sample for one path parameter.
fn sample(cell: &TestCell, name: &str) -> String {
    match name {
        "handle" | "selector" | "code_selector" => "x".to_owned(),
        "identity_key" | "key" | "slot" => "A".repeat(43),
        _ => format!("x@{}", cell.host),
    }
}

/// The request for one operation: samples in the path, `{}` when it takes a
/// body, and nothing else: no credentials.
fn request_for(cell: &TestCell, method: &str, path: &str, operation: &Value) -> Request<Body> {
    let mut uri = String::new();
    let mut rest = path;
    while let Some(open) = rest.find('{') {
        let close = rest[open..].find('}').unwrap() + open;
        uri.push_str(&rest[..open]);
        uri.push_str(&sample(cell, &rest[open + 1..close]));
        rest = &rest[close + 1..];
    }
    uri.push_str(rest);
    let query: Vec<String> = operation["parameters"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["in"] == "query" && p["required"] == true)
        .map(|p| format!("{}=0", p["name"].as_str().unwrap_or_default()))
        .collect();
    if !query.is_empty() {
        uri.push('?');
        uri.push_str(&query.join("&"));
    }
    let builder = Request::builder()
        .method(method.to_uppercase().as_str())
        .uri(uri);
    if operation.get("requestBody").is_some() {
        let builder = builder.header(header::CONTENT_TYPE, "application/json");
        builder.body(Body::from("{}")).unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    }
}

/// Every operation of the document with its answer to a credential-free call,
/// each on the one cell: (method, path, id, proposed, answer).
async fn walk() -> Vec<(String, String, String, bool, TestResponse)> {
    let cell = TestCell::start().await;
    let document = document();
    let mut answers = Vec::new();
    for (path, item) in document["paths"].as_object().into_iter().flatten() {
        for (method, operation) in item.as_object().into_iter().flatten() {
            if operation.get("responses").is_none() {
                continue; // not an operation
            }
            let id = operation["operationId"].as_str().unwrap_or_default();
            let proposed = operation["x-flare"]["status"] == "proposed";
            let answer = cell.send(request_for(&cell, method, path, operation)).await;
            answers.push((
                method.clone(),
                path.clone(),
                id.to_owned(),
                proposed,
                answer,
            ));
        }
    }
    assert!(!answers.is_empty(), "the document has no operation");
    answers
}

/// Whether the router itself refused the call, because no route took the
/// path or the method. Its code is the generic one of the status
/// (`refusal::GENERIC`); a handler's own 404 names what is missing. A HEAD
/// answer has no body to read, so only its 405 tells.
fn unrouted(method: &str, answer: &TestResponse) -> bool {
    match answer.status {
        StatusCode::METHOD_NOT_ALLOWED => true,
        StatusCode::NOT_FOUND if method != "head" => {
            answer.json()["code"] == refusal::generic(StatusCode::NOT_FOUND.as_u16())
        }
        _ => false,
    }
}

#[tokio::test]
async fn every_operation_is_served() {
    for (method, path, id, _, answer) in walk().await {
        let status = answer.status;
        assert!(
            !unrouted(&method, &answer),
            "{method} {path} ({id}) answered {status}: no route took it"
        );
    }
}

#[tokio::test]
async fn built_operations_never_answer_501() {
    for (method, path, id, proposed, answer) in walk().await {
        let status = answer.status;
        assert_eq!(
            status == StatusCode::NOT_IMPLEMENTED,
            proposed,
            "{method} {path} ({id}) answered {status}"
        );
    }
}

#[tokio::test]
async fn proposed_operations_are_exactly_these_four() {
    let document = document();
    let proposed: BTreeSet<&str> = document["paths"]
        .as_object()
        .into_iter()
        .flatten()
        .flat_map(|(_, item)| item.as_object().into_iter().flatten())
        .filter(|(_, operation)| operation["x-flare"]["status"] == "proposed")
        .map(|(_, operation)| operation["operationId"].as_str().unwrap_or_default())
        .collect();
    let expected = BTreeSet::from([
        "group_link_set",
        "group_link_remove",
        "group_link_open",
        "group_join_request",
    ]);
    assert_eq!(proposed, expected);
}

#[tokio::test]
async fn no_unauthenticated_call_is_a_500() {
    for (method, path, id, _, answer) in walk().await {
        let status = answer.status;
        assert_ne!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{method} {path} ({id})"
        );
        if status.as_u16() >= 400 {
            assert_eq!(
                answer.headers[header::CONTENT_TYPE],
                "application/problem+json",
                "{method} {path} ({id}) answered {status}"
            );
        }
    }
}

#[tokio::test]
async fn stub_answer_is_a_problem() {
    let cell = TestCell::start().await;
    let request = Request::get("/v1/group-links/aaaaaaaaaaaaaaaaaaaaaaaaaa")
        .body(Body::empty())
        .unwrap();
    let answer = cell.send(request).await;
    assert_eq!(answer.status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(
        answer.headers[header::CONTENT_TYPE],
        "application/problem+json"
    );
    assert_eq!(
        answer.json(),
        serde_json::json!({
            "type": "about:blank",
            "title": "Not Implemented",
            "status": 501,
            "code": "not_built",
            "detail": "This operation is proposed and not built.",
        })
    );
}
