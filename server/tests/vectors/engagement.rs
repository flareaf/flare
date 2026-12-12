//! Makes `contracts/engagement.json` (docs/guidelines/envelopes.md E7, E8,
//! E9; docs/guidelines/agents.md A8; docs/guidelines/keys.md K13) from fixed
//! test keys, a fixed bundle key and a fixed nonce.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use ed25519_dalek::{Signer, SigningKey};
use flare_server::auth::tokens::{b64, sha256};
use serde::Serialize;
use serde_json::{Value, json};

pub const LANDER: &[u8] = b"flare engagement lander v1\0";
pub const GRANT: &[u8] = b"flare engagement grant v1\0";
pub const SEAT: &[u8] = b"flare engagement seat v1\0";
pub const BUNDLE: &[u8] = b"flare engagement bundle v1\0";
pub const VERSION: u8 = 1;
pub const HEADER: usize = 3;
pub const SIGNATURE: usize = 64;
pub const MAX_LANDER: usize = 4096;
pub const MAX_GRANT: usize = 1024;
pub const NONCE: usize = 12;
pub const TAG: usize = 16;
pub const LANDER_FIELDS: &[&str] = &[
    "v",
    "sponsor",
    "sponsor_name",
    "agent_key",
    "agent_label",
    "ai",
    "title",
    "purpose",
    "opener",
    "opener_format",
    "recipient",
    "expires_at",
    "lifetime_days",
];
pub const GRANT_FIELDS: &[&str] = &["v", "agent_key", "sponsor", "group", "roles", "closes_at"];

/// 2026-01-01T00:00:00Z.
const NOW: u64 = 1_767_225_600;
const DAY: u64 = 86_400;
const SERVER: &str = "flareaf.com";
const HOST: &str = "eu1.flareaf.com";
const SELECTOR: &str = "1k7qm3xw9tbr4hzd";
/// Chosen so its base64url holds `-` and `_`.
const BUNDLE_KEY: [u8; 32] = [0xfb; 32];
const BUNDLE_NONCE: [u8; NONCE] = [0x0d; NONCE];
const GROUP: [u8; 32] = [0x0b; 32];

const ABOUT: &str = "Engagement formats (docs/guidelines/envelopes.md E7, E8, E9; docs/guidelines/agents.md A8; \
docs/guidelines/keys.md K13). One object per format: link, lander, grant, seat and bundle, each with its own format text \
and its cases. Every case has name and expect; expect is ok (engagement for a link) or the reason a reader refuses it. \
Bytes are base64url without padding unless a field says hex. keys lists the Ed25519 test keys by role: each is the seed \
in hex (32 equal bytes) and its public key. The cell reads none of these formats; server/tests/vectors_engagement.rs \
makes the file (FLARE_WRITE_VECTORS=1) and reads every case back with a reference reader.";

const LINK_FORMAT: &str = "The engagement link (E7): https://<server>/e#t=<selector>@<host>/<secret>&k=<key>, or \
flare://e#t=…&k=… (the desktop hand-off). The fragment's pairs are split on & and each on its first =, values \
percent-decoded as in E5, in either order; other keys are ignored. t is the bearer token: the selector, 1 to 64 of A-Z a-z \
0-9 _ and -, minted by the cell; the host of the cell that holds the invite; and the secret, 32 random bytes in base64url \
without padding (43 characters). k is the 32-byte AES-256-GCM bundle key in base64url without padding. A link whose \
scheme, path, t or k is anything else is unknown. In a case, link is the text; an engagement case also gives token \
(selector, host, secret) and key, and is exactly what a client builds from server, token and key, t first.";

const SIGNED_FORMAT: &str = "Wire: version 1 (1 byte), the JSON's length as a big-endian u16 (2), the JSON (UTF-8, \
the fields in the listed order, no whitespace, absent optionals as null), then an Ed25519 signature (64) by the sponsor's \
identity key over the domain string, its zero byte included, followed by every byte before the signature. A reader \
refuses in this order: the whole outside 67..=max bytes, or a length that does not match, is length; a version other than \
1, JSON that does not parse, v other than 1, or a missing or unknown field is format; a sponsor that is not 32 bytes of an \
Ed25519 key is key; a signature that does not verify (strict) under sponsor over the domain is signature. In a case, wire \
is the bytes; an ok case also gives signed (the bytes the signature covers), digest (the SHA-256 of wire) and the JSON.";

const LANDER_FORMAT: &str = "The lander (E8): domain \"flare engagement lander v1\" and a zero byte; at most 4096 bytes. \
Fields: v (1), sponsor (identity key), sponsor_name, agent_key (the agent's device key), agent_label, ai {name, vendor}, \
title, purpose, opener, opener_format (null for plain text, 1 for format v1, text.md T5), recipient (the identity key \
that alone may join, or null), expires_at (unix seconds, the invite's end), lifetime_days (1 to 30). Names are cleaned \
per T1 and texts drawn per T3 by the reader; the room's GroupState.engagement.lander_digest is digest. The signer is the \
sponsor key, the agent the agent key, recipient the recipient key.";

const GRANT_FORMAT: &str = "The grant (A8): domain \"flare engagement grant v1\" and a zero byte; at most 1024 bytes. \
Fields: v (1), agent_key, sponsor, group (the MLS group id), roles (of read, send, react, ask, send_files), closes_at \
(unix seconds). Every case has now: after the signature, a grant with now >= closes_at is expired.";

const SEAT_FORMAT: &str = "The seat (K13): the link's secret is 32 bytes; its text is their base64url without padding. \
The cell is given secret_hash, the SHA-256 of the text (K3, as for a contact token). The room holds seat, the SHA-256 of \
\"flare engagement seat v1\", a zero byte and the 32 bytes. The external commit's authenticated data is the 32 bytes. In a \
case, aad is the authenticated data a commit carried; expect is ok when SHA-256(domain || aad) equals seat.";

const BUNDLE_FORMAT: &str = "The bundle (E9): AES-256-GCM under the link's key k, a fresh random 12-byte nonce per seal, \
additional data \"flare engagement bundle v1\", a zero byte and the selector's ASCII bytes. sealed is nonce || ciphertext \
|| the 16-byte tag, at most 262144 bytes. The plaintext is JSON: lander (the lander's wire), group_info (the MLS GroupInfo \
message) and tree (the ratchet tree, always inline: an engagement room is the sponsor's devices, one agent and \
one client, and a room whose sealed bundle would not fit is refused at create); no other field. group_info and tree here are placeholder bytes, not MLS. In a case, key and selector are \
what the reader opens with; ok cases give nonce, aad and plaintext (text).";

fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn public(seed: u8) -> String {
    b64(key(seed).verifying_key().as_bytes())
}

#[derive(Serialize)]
struct Ai {
    name: &'static str,
    vendor: &'static str,
}

#[derive(Serialize)]
struct Lander {
    v: u8,
    sponsor: String,
    sponsor_name: &'static str,
    agent_key: String,
    agent_label: &'static str,
    ai: Ai,
    title: &'static str,
    purpose: String,
    opener: &'static str,
    opener_format: Option<u8>,
    recipient: Option<String>,
    expires_at: u64,
    lifetime_days: u8,
}

#[derive(Serialize)]
struct Grant {
    v: u8,
    agent_key: String,
    sponsor: String,
    group: String,
    roles: Vec<&'static str>,
    closes_at: u64,
}

fn lander(recipient: Option<u8>, purpose: &str) -> Vec<u8> {
    serde_json::to_vec(&Lander {
        v: 1,
        sponsor: public(7),
        sponsor_name: "Jordan",
        agent_key: public(8),
        agent_label: "Jordan's agent",
        ai: Ai {
            name: "Claude",
            vendor: "Anthropic",
        },
        title: "Kitchen remodel quote",
        purpose: purpose.to_owned(),
        opener: "Hi! Jordan asked me to collect **two things**:\n- your dates\n- your budget",
        opener_format: recipient.is_none().then_some(1),
        recipient: recipient.map(public),
        expires_at: NOW + 7 * DAY,
        lifetime_days: 14,
    })
    .unwrap()
}

fn grant(group: &[u8]) -> Vec<u8> {
    serde_json::to_vec(&Grant {
        v: 1,
        agent_key: public(8),
        sponsor: public(7),
        group: b64(group),
        roles: vec!["read", "send", "react"],
        closes_at: NOW + 14 * DAY,
    })
    .unwrap()
}

fn sign(domain: &[u8], version: u8, signer: u8, json: &[u8]) -> Vec<u8> {
    let mut wire = vec![version];
    wire.extend_from_slice(&u16::try_from(json.len()).unwrap().to_be_bytes());
    wire.extend_from_slice(json);
    let signature = key(signer).sign(&[domain, &wire].concat());
    wire.extend_from_slice(&signature.to_bytes());
    wire
}

fn signed_case(
    section: &str,
    domain: &[u8],
    name: &str,
    wire: &[u8],
    expect: &str,
    now: Option<u64>,
) -> Value {
    let mut case = json!({"name": name, "wire": b64(wire), "expect": expect});
    if let Some(now) = now {
        case["now"] = json!(now);
    }
    if expect == "ok" {
        let len = wire.len() - SIGNATURE;
        case["signed"] = json!(b64(&[domain, &wire[..len]].concat()));
        case["digest"] = json!(b64(&sha256(wire)));
        case[section] = serde_json::from_slice(&wire[HEADER..len]).unwrap();
    }
    case
}

/// The lander whose wire is exactly `total` bytes, padding its purpose.
fn lander_of(total: usize) -> Vec<u8> {
    let short = lander(None, "").len() + HEADER + SIGNATURE;
    sign(LANDER, 1, 7, &lander(None, &"a".repeat(total - short)))
}

fn lander_vectors() -> Value {
    let json = lander(None, "Gather dates and a budget for the quote.");
    let case = |name, wire: &[u8], expect| signed_case("lander", LANDER, name, wire, expect, None);
    let mut short_len = sign(LANDER, 1, 7, &json);
    short_len[2] -= 1;
    let unknown = [b"{\"extra\":1,".as_slice(), &json[1..]].concat();
    let not_a_key = String::from_utf8(json.clone())
        .unwrap()
        .replace(&public(7), "c3BvbnNvcg");
    json!({
        "format": format!("{LANDER_FORMAT} {SIGNED_FORMAT}"),
        "cases": [
            case("ok", &sign(LANDER, 1, 7, &json), "ok"),
            case("ok_for_one_recipient", &sign(LANDER, 1, 7, &lander(Some(10), "For Sara only.")), "ok"),
            case("largest", &lander_of(MAX_LANDER), "ok"),
            case("too_long", &lander_of(MAX_LANDER + 1), "length"),
            case("length_does_not_match", &short_len, "length"),
            case("version_2", &sign(LANDER, 2, 7, &json), "format"),
            case("unknown_field", &sign(LANDER, 1, 7, &unknown), "format"),
            case("signed_under_the_grant_domain", &sign(GRANT, 1, 7, &json), "signature"),
            case("sponsor_not_a_key", &sign(LANDER, 1, 7, not_a_key.as_bytes()), "key"),
            case("signed_by_another_key", &sign(LANDER, 1, 9, &json), "signature"),
        ],
    })
}

fn grant_vectors() -> Value {
    let json = grant(&GROUP);
    let case =
        |name, wire: &[u8], expect, now| signed_case("grant", GRANT, name, wire, expect, Some(now));
    let closes_at = NOW + 14 * DAY;
    let mut short_len = sign(GRANT, 1, 7, &json);
    short_len[2] -= 1;
    json!({
        "format": format!("{GRANT_FORMAT} {SIGNED_FORMAT}"),
        "cases": [
            case("ok", &sign(GRANT, 1, 7, &json), "ok", NOW),
            case("ok_until_its_last_second", &sign(GRANT, 1, 7, &json), "ok", closes_at - 1),
            case("expired", &sign(GRANT, 1, 7, &json), "expired", closes_at),
            case("too_long", &sign(GRANT, 1, 7, &grant(&[0x0b; 800])), "length", NOW),
            case("version_2", &sign(GRANT, 2, 7, &json), "format", NOW),
            case("signed_under_the_lander_domain", &sign(LANDER, 1, 7, &json), "signature", NOW),
            case("signed_by_another_key", &sign(GRANT, 1, 9, &json), "signature", NOW),
        ],
    })
}

fn secret() -> [u8; 32] {
    std::array::from_fn(|i| u8::try_from(i).unwrap() * 7 + 3)
}

fn link_vectors() -> Value {
    let secret = b64(&secret());
    let key = b64(&BUNDLE_KEY);
    let token = format!("{SELECTOR}@{HOST}/{secret}");
    let ok = |name: &str, link: String| {
        json!({"name": name, "link": link, "expect": "engagement", "key": key,
               "token": {"selector": SELECTOR, "host": HOST, "secret": secret}})
    };
    let unknown =
        |name: &str, link: String| json!({"name": name, "link": link, "expect": "unknown"});
    let standard = key.replace('-', "+").replace('_', "/");
    json!({
        "format": LINK_FORMAT,
        "cases": [
            ok("app_link", format!("https://{SERVER}/e#t={token}&k={key}")),
            ok("desktop_scheme", format!("flare://e#t={token}&k={key}")),
            ok("key_first", format!("https://{SERVER}/e#k={key}&t={token}")),
            unknown("wrong_path", format!("https://{SERVER}/i#t={token}&k={key}")),
            unknown("plain_http", format!("http://{SERVER}/e#t={token}&k={key}")),
            unknown("missing_k", format!("https://{SERVER}/e#t={token}")),
            unknown("missing_t", format!("https://{SERVER}/e#k={key}")),
            unknown("k_padded", format!("https://{SERVER}/e#t={token}&k={key}=")),
            unknown("k_standard_base64", format!("https://{SERVER}/e#t={token}&k={standard}")),
            unknown("k_16_bytes", format!("https://{SERVER}/e#t={token}&k={}", b64(&[0xfb; 16]))),
            unknown("secret_16_bytes", format!("https://{SERVER}/e#t={SELECTOR}@{HOST}/{}&k={key}", b64(&[3; 16]))),
        ],
    })
}

fn seat_vectors() -> Value {
    let bytes = secret();
    let text = b64(&bytes);
    let seat = b64(&sha256(&[SEAT, &bytes].concat()));
    let case = |name: &str, aad: &[u8], seat: &str, expect: &str| {
        json!({"name": name, "secret": text, "secret_hash": b64(&sha256(text.as_bytes())),
               "aad": b64(aad), "seat": seat, "expect": expect})
    };
    json!({
        "format": SEAT_FORMAT,
        "cases": [
            case("ok", &bytes, &seat, "ok"),
            case("aad_is_the_secret_text", text.as_bytes(), &seat, "refused"),
            case("aad_is_another_secret", &[0x0e; 32], &seat, "refused"),
            case("seat_without_the_domain", &bytes, &b64(&sha256(&bytes)), "refused"),
        ],
    })
}

fn seal(selector: &str, plaintext: &[u8]) -> Vec<u8> {
    let cipher = Aes256Gcm::new_from_slice(&BUNDLE_KEY).unwrap();
    let aad = [BUNDLE, selector.as_bytes()].concat();
    let payload = Payload {
        msg: plaintext,
        aad: &aad,
    };
    let sealed = cipher
        .encrypt(Nonce::from_slice(&BUNDLE_NONCE), payload)
        .unwrap();
    [BUNDLE_NONCE.as_slice(), &sealed].concat()
}

fn bundle_vectors() -> Value {
    let lander = b64(&sign(
        LANDER,
        1,
        7,
        &lander(None, "Gather dates and a budget for the quote."),
    ));
    let group_info = b64(b"placeholder group info");
    let inline = format!(
        r#"{{"lander":"{lander}","group_info":"{group_info}","tree":"{}"}}"#,
        b64(b"placeholder tree")
    );
    let key = b64(&BUNDLE_KEY);
    let ok = |name: &str, plaintext: &str| {
        json!({"name": name, "key": key, "selector": SELECTOR, "sealed": b64(&seal(SELECTOR, plaintext.as_bytes())),
               "expect": "ok", "nonce": b64(&BUNDLE_NONCE), "aad": b64(&[BUNDLE, SELECTOR.as_bytes()].concat()),
               "plaintext": plaintext})
    };
    let refused = |name: &str, key: &[u8], selector: &str, sealed: &[u8]| json!({"name": name, "key": b64(key), "selector": selector, "sealed": b64(sealed), "expect": "refused"});
    let sealed = seal(SELECTOR, inline.as_bytes());
    let mut tag = sealed.clone();
    *tag.last_mut().unwrap() ^= 1;
    json!({
        "format": BUNDLE_FORMAT,
        "cases": [
            ok("ok", &inline),
            refused("another_selector", &BUNDLE_KEY, "2k7qm3xw9tbr4hzd", &sealed),
            refused("tampered_tag", &BUNDLE_KEY, SELECTOR, &tag),
            refused("another_key", &[0xfc; 32], SELECTOR, &sealed),
            refused("shorter_than_nonce_and_tag", &BUNDLE_KEY, SELECTOR, &sealed[..NONCE + TAG - 1]),
        ],
    })
}

pub fn vectors() -> Value {
    let role = |seed: u8| json!({"seed_hex": hex(&[seed; 32]), "public": public(seed)});
    json!({
        "about": ABOUT,
        "keys": {"sponsor": role(7), "agent": role(8), "other": role(9), "recipient": role(10)},
        "link": link_vectors(),
        "lander": lander_vectors(),
        "grant": grant_vectors(),
        "seat": seat_vectors(),
        "bundle": bundle_vectors(),
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
