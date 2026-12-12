//! The refusals every operation shares, in the reference (ARCHITECTURE.md
//! §5; docs/guidelines/keys.md K1): what the layers of `lib.rs::app`, the
//! extractors and the rate limiter answer before a handler's own work. They
//! are stated once, in the document's introduction, and each operation gets
//! the two lines that point there: `401` where it asks for proof other than
//! a cell's signature, which is refused with `403`, and `default`. An
//! operation's own `responses(...)` list what only it
//! answers, and its own words for a status are kept.

use serde_json::{Value, json};

use super::annotate::METHODS;
use super::problem::PROBLEM_JSON;
use crate::refusal;

/// The part of the introduction that states them, with the two rules every
/// body follows.
const SECTION: &str = "
## Refusals and limits

Every refusal is an RFC 9457 problem body, `application/problem+json`, with
a `type`, a `title`, the `status`, a `code` and usually a `detail`. The
`code` says which refusal it is, one of the closed list in the `Problem`
schema: match on the operation, the status and the code, never on
`detail`, which is prose and may change. A code this document does not list
is a newer server's: treat it by its status. An operation lists the
refusals that are its own. Every operation can also answer:

| Status | When |
|---|---|
| `400` | The body is not JSON, or a query or path value cannot be read. |
| `401` | The operation asks for a signature or a token and the request has none this cell accepts, or the request's `Content-Digest` is not the digest of its body. Every cause is answered alike, so a caller cannot tell an unknown id from a wrong key. A cell's signature that is not accepted is `403`, on the operations between cells. |
| `403` | `account_suspended`: the operator suspended the account. A signature of its devices, and a token of its agents, is refused on every operation, once it proves itself; nothing more is queued for its devices. |
| `404`, `405` | No such path; no such method on it. |
| `408` | The request was not complete within 30 seconds. A write it had started may still have been done; an operation that is safe to send again says so. |
| `413` | The body is over 2 MiB (`body_too_large`, or `payload_too_large` before the body was read). An operation that takes less says so. |
| `415` | A JSON body without `Content-Type: application/json`. |
| `422` | The JSON is not the shape the operation asks for. |
| `429` | A device, an account, a contact token, a group or a network is over its rate. `Retry-After` says in whole seconds when to send again: for one request, when one token is back. The same through any cell of the server. |
| `500` | The server failed. The body does not say why. |
| `503` | Another cell of this server that the request needs did not answer. It may have been done; an operation that is safe to send again says so. |

A signed request with a body names its digest. Without `Content-Digest` the
body is not covered by the signature, and the server does not read it.

A nonce signs one request. The answer to every request a device signature
proved, a refusal included, and to a registration carries `Flare-Nonce`:
the device's next nonce, good for 5 minutes and for that device's key
alone. Keep the last one and sign the next request with it; ask
`POST /v1/auth/challenges` only when there is none or it has ended. An
answer without the header was most often refused before the nonce was
spent: sign again with the nonce you have, and ask for a challenge if that
is refused.

## Bytes and times

Bytes in a JSON body are base64url without padding (RFC 4648 §5): a value
with `=` is refused, and none is sent. The `Signature` and `Content-Digest`
headers are the exception: standard base64 with padding, between colons, as
RFC 9421 and RFC 9530 write them. Times are RFC 3339 in UTC, to the second.
";

const UNPROVEN: &str = "The request did not prove itself: no signature or token, or one this \
                        cell does not accept. Every cause is answered alike.";
const OTHER: &str = "Any other refusal: a problem body. *Refusals and limits* in the \
                     introduction lists the ones every operation shares.";

/// Adds the section to the introduction, the two lines to every operation
/// and the closed list of codes to the `Problem` schema. A document without
/// paths gets nothing.
pub fn document(document: &mut Value) {
    codes(document);
    let Some(paths) = document.get_mut("paths").and_then(Value::as_object_mut) else {
        return;
    };
    for item in paths.values_mut() {
        for method in METHODS {
            let Some(operation) = item.get_mut(*method).and_then(Value::as_object_mut) else {
                continue;
            };
            let schemes = operation.get("security").and_then(Value::as_array);
            // A cell's signature that is refused is a 403 (`PeerCell`), so an
            // operation only cells call gets no 401 line.
            let named = |scheme: &Value| {
                scheme
                    .as_object()
                    .is_some_and(|names| names.keys().any(|name| name != "cellSignature"))
            };
            let proves = schemes.is_some_and(|schemes| schemes.iter().any(named));
            let responses = operation.get_mut("responses");
            let Some(responses) = responses.and_then(Value::as_object_mut) else {
                continue;
            };
            if proves {
                responses.entry("401").or_insert_with(|| problem(UNPROVEN));
            }
            responses.entry("default").or_insert_with(|| problem(OTHER));
        }
    }
    if let Some(Value::String(description)) = document.pointer_mut("/info/description") {
        description.push_str(SECTION);
    }
}

fn problem(description: &str) -> Value {
    json!({
        "description": description,
        "content": {PROBLEM_JSON: {"schema": {"$ref": "#/components/schemas/Problem"}}},
    })
}

/// The `Problem` schema's `code`: every code, in `refusal::codes()`'s
/// order, and required.
fn codes(document: &mut Value) {
    let Some(schema) = document.pointer_mut("/components/schemas/Problem") else {
        return;
    };
    if let Some(code) = schema.pointer_mut("/properties/code") {
        code["enum"] = refusal::codes().collect();
    }
    if let Some(Value::Array(required)) = schema.get_mut("required") {
        if !required.iter().any(|name| name == "code") {
            required.push(Value::from("code"));
        }
    } else {
        schema["required"] = json!(["code"]);
    }
}
