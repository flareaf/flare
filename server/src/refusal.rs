//! Refusals a client can tell apart (ARCHITECTURE.md §5; docs/threesix-lineage.md
//! "Kept as is"): each one a closed snake_case code and the prose detail it
//! is answered with, and the codes of what axum answers by itself. The
//! `Problem` schema's enum is made from these lists.
//!
//! A code is one meaning: a meaning has one constant, used at every site
//! that means it, and a text that stands for two meanings gets two
//! constants. A code, once released, never changes meaning.

/// A refusal the server writes itself: `code` is what a client matches,
/// `detail` is prose it never matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub detail: &'static str,
}

macro_rules! refusals {
    ($($name:ident = $code:literal, $detail:literal;)*) => {
        $(pub const $name: Refusal = Refusal { code: $code, detail: $detail };)*
        /// Every refusal, in the order written.
        pub const ALL: &[Refusal] = &[$($name),*];
    };
}

refusals! {
    // Proof: signatures, tokens, the digest (401).
    SIGNATURE = "signature", "signature";
    DIGEST = "digest", "digest";
    CONTACT_TOKEN = "contact_token", "contact token";
    DELIVERY_TOKEN = "delivery_token", "delivery token";
    AGENT_TOKEN = "agent_token", "agent token";
    ENGAGEMENT_TOKEN = "engagement_token", "engagement token";
    // Who may do what (403).
    AGENTS_MAY_NOT = "agents_may_not", "agents may not do this";
    NOT_YOUR_DEVICE = "not_your_device", "not your device";
    AGENT_NOT_FOR_GROUP = "agent_not_for_group", "agent token not valid for this group";
    PAIRING_CLAIM = "pairing_claim", "pairing claim";
    ACCOUNT_SUSPENDED = "account_suspended", "the operator suspended this account";
    // Generic answers of the store.
    NO_SUCH_RECORD = "no_such_record", "not found";
    ALREADY_EXISTS = "already_exists", "conflict";
    // Accounts, devices and handles.
    IDENTITY_KEY = "identity_key", "identity key";
    CREDENTIAL = "credential", "credential";
    DEVICE = "device", "device";
    ACCOUNT_OR_DEVICE_EXISTS = "account_or_device_exists", "account or device exists";
    DEVICE_EXISTS = "device_exists", "device exists";
    NO_SUCH_HANDLE = "no_such_handle", "no one has this handle";
    HANDLE_INVALID = "handle_invalid", "handle must be 3 to 32 of a-z, 0-9 and _, and not reserved";
    HANDLE_TAKEN = "handle_taken", "someone else has it";
    SEALED_WRONG_SIZE = "sealed_wrong_size", "sealed has the wrong size";
    FROM_AHEAD_OF_LOG = "from_ahead_of_log", "from is ahead of the log";
    OPENING = "opening", "opening";
    PAGE_SIZE = "page_size", "count must be 1 to 1024";
    START_BEYOND_LOG = "start_beyond_log", "start is past the log";
    // Keys: key packages, contact selectors, link windows.
    TOO_MANY_KEY_PACKAGES = "too_many_key_packages", "too many key packages";
    KEY_PACKAGE_INVALID = "key_package_invalid", "key package";
    KEY_PACKAGE_TOO_LARGE = "key_package_too_large", "key package";
    KEY_PACKAGES_WAITING = "key_packages_waiting", "key packages waiting";
    SELECTOR = "selector", "selector";
    SECRET_HASH = "secret_hash", "secret hash";
    EXPIRES_AT = "expires_at", "expires_at";
    SELECTOR_TAKEN = "selector_taken", "selector taken";
    REACH_CHANGED = "reach_changed", "contact reach changed; fetch its current state";
    REACH_CAPACITY = "reach_capacity", "contact reach capacity reached";
    REACH_SLOT = "reach_slot", "contact reach slot";
    NO_SUCH_WINDOW = "no_such_window", "no such window";
    SEALED_INVALID = "sealed_invalid", "sealed is not acceptable";
    WINDOW_ENDED = "window_ended", "the window ended";
    ALREADY_OFFERED = "already_offered", "already offered";
    // Groups and messages.
    GROUP = "group", "group";
    IDEMPOTENCY_KEY = "idempotency_key", "idempotency key";
    KEY_PACKAGE_REF = "key_package_ref", "key package ref";
    DELIVERY_TOKEN_HASH = "delivery_token_hash", "delivery token hash";
    MEMBER_REF = "member_ref", "member ref";
    EPOCH = "epoch", "epoch";
    GROUP_FULL = "group_full", "group is full";
    COMMIT_INVALID = "commit_invalid", "commit";
    COMMIT_TOO_LARGE = "commit_too_large", "commit";
    WELCOME_INVALID = "welcome_invalid", "welcome";
    WELCOME_TOO_LARGE = "welcome_too_large", "welcome";
    NEXT_TOKEN_HASH = "next_token_hash", "next token hash";
    TOO_MANY_KEY_PACKAGE_REFS = "too_many_key_package_refs", "too many key package refs";
    WELCOME_WITHOUT_KEY_PACKAGE_REF = "welcome_without_key_package_ref", "welcome without a key package ref";
    EPOCH_MOVED_ON = "epoch_moved_on", "another commit ended this epoch";
    REVOKED_AGENT_IN_GROUP = "revoked_agent_in_group", "remove the revoked agent";
    GROUP_MOVED_ON = "group_moved_on", "a commit moved the group on";
    MESSAGE_TOO_LARGE = "message_too_large", "larger than a message may be";
    EMPTY_MESSAGE = "empty_message", "empty message";
    // Mailbox.
    TOO_MANY_STREAMS = "too_many_streams", "too many streams";
    // Blobs: uploads, pieces, reads.
    UPLOAD_LENGTH_INVALID = "upload_length_invalid", "Upload-Length is not a number";
    UPLOAD_COMPLETE_INVALID = "upload_complete_invalid", "Upload-Complete is not ?0";
    UPLOAD_OFFSET_MISSING = "upload_offset_missing", "Upload-Offset is missing";
    NO_SUCH_UPLOAD = "no_such_upload", "no such upload";
    OFFSET_MISMATCH = "offset_mismatch", "the offset does not match";
    BLOB = "blob", "blob";
    OVER_ATTACHMENT_LIMIT = "over_attachment_limit", "over the attachment limit";
    EMPTY_UPLOAD = "empty_upload", "an upload has at least one byte";
    UPLOAD_LENGTH_NOT_PADME = "upload_length_not_padme", "Upload-Length is not a Padmé length";
    PIECE_TOO_SLOW = "piece_too_slow", "the piece made too little progress";
    PIECE_ENDED_EARLY = "piece_ended_early", "the piece ended early";
    PIECE_TOO_LONG = "piece_too_long", "the piece passes the declared length";
    FILE_GONE = "file_gone", "the file is no longer held";
    TOO_MANY_BLOB_REQUESTS = "too_many_blob_requests", "too many blob requests";
    GROUP_BLOB_QUOTA = "group_blob_quota", "the group holds as many blob bytes as it may";
    UPLOAD_NOT_STORED = "upload_not_stored", "the upload could not be stored";
    UPLOAD_UNREADABLE = "upload_unreadable", "the upload could not be read";
    BLOB_STORE_UNAVAILABLE = "blob_store_unavailable", "the blob store did not answer";
    BLOB_STORE_REFUSED = "blob_store_refused", "the blob store did not take the file";
    NO_ROOM_FOR_BLOBS = "no_room_for_blobs", "no room for blobs";
    BLOB_FILES_NOT_REMOVED = "blob_files_not_removed", "blob files could not be removed";
    BLOB_DIRECTORY_UNSCANNED = "blob_directory_unscanned", "blob directory could not be scanned";
    SERVER_STOPPING = "server_stopping", "the server is stopping";
    // Push and calls.
    PUSH_PROVIDER_NOT_SET_UP = "push_provider_not_set_up", "this push provider is not set up on this server";
    PUSH_TARGET_INVALID = "push_target_invalid", "push target not acceptable";
    PUSH_TARGET_UNAVAILABLE = "push_target_unavailable", "the push target could not be checked now";
    CALLS_NOT_SET_UP = "calls_not_set_up", "calls are not set up on this server";
    RELAY_PROVIDER_UNAVAILABLE = "relay_provider_unavailable", "the relay provider did not answer";
    // Agents and pairings.
    AGENTS_NOT_OFFERED = "agents_not_offered", "agents are not offered on this server";
    NO_SUCH_AGENT = "no_such_agent", "no such agent";
    SPONSOR_SIGNATURE = "sponsor_signature", "not signed by the sponsor, or more than 30 days ahead";
    KEY_PACKAGES_KEPT = "key_packages_kept", "key packages kept";
    AGENT_KEY_EXISTS = "agent_key_exists", "agent key exists";
    RENEWAL_OUTDATED = "renewal_outdated", "the agent's credential already ends as late or later";
    TOO_MANY_AGENTS = "too_many_agents", "the account has 20 agents";
    NO_SUCH_PAIRING = "no_such_pairing", "no such pairing";
    NO_AGENT_WAITING = "no_agent_waiting", "no agent is waiting with that code";
    NO_CODE_FREE = "no_code_free", "no code is free";
    CLAIM_HASH = "claim_hash", "claim_hash";
    HELLO = "hello", "hello";
    ANSWER = "answer", "answer";
    DETAILS = "details", "details";
    REPLY = "reply", "reply";
    AGENT_KEY = "agent_key", "agent key";
    VERDICT_AGENT_ID = "verdict_agent_id", "agent_id";
    VERDICT_AGENT_KEY = "verdict_agent_key", "agent_key";
    CREDENTIAL_OTHER_KEY = "credential_other_key", "credential is not for the key the host proved";
    ALREADY_ANSWERED = "already_answered", "another device already answered";
    NOT_WAITING = "not_waiting", "not waiting for a decision, or another device answered";
    DETAILS_NOT_EXPECTED = "details_not_expected", "there is no answer yet, or details were already left";
    PAIRING_ENDED = "pairing_ended", "the pairing ended";
    // Engagements: invites to one seat in a room.
    ENGAGEMENT_GONE = "engagement_gone", "the invite was taken, declined, withdrawn or ended";
    NOT_A_MEMBER = "not_a_member", "the signer is not a member of the room";
    BUNDLE_TOO_LARGE = "bundle_too_large", "a sealed bundle is at most 262144 bytes";
    STALE_EPOCH = "stale_epoch", "the room or its invite is at a later epoch";
    NOT_RECIPIENT = "not_recipient", "the seat is for another account";
    // Cells: peers, forwards, the directory, hand-offs.
    NOT_A_CELL = "not_a_cell", "not a cell of this server";
    NOT_THE_DIRECTORY = "not_the_directory", "not the directory cell";
    NO_SUCH_ACCOUNT = "no_such_account", "no account on this server has that key";
    ACCOUNT_ON_ANOTHER_CELL = "account_on_another_cell", "the account lives on another cell";
    NO_HOME_CELL = "no_home_cell", "no cell of this server is its home";
    STATEMENT_NAMES_NO_ACCOUNT = "statement_names_no_account", "the statement names no account";
    FORWARDED_BY_ANOTHER_CELL = "forwarded_by_another_cell", "forwarded by another cell than the signer";
    FORWARD_LOOP = "forward_loop", "forward loop";
    ROUTE_STATES_NO_DEVICE = "route_states_no_device", "this route states no device";
    DEVICE_NOT_OF_SIGNER = "device_not_of_signer", "the statement is not about a device of the signer";
    AGENT_NOT_OF_SIGNER = "agent_not_of_signer", "the statement is not about an agent of the signer";
    NOT_THE_ACCOUNTS_HOME = "not_the_accounts_home", "not the account's home";
    NETWORK_INVALID = "network_invalid", "the stated network is not one";
    NOT_HOMED_ON_SIGNER = "not_homed_on_signer", "the device or the agent is not homed on the cell that signed";
    HOME_NOT_SIGNER = "home_not_signer", "the home is not the signer";
    HANDOFF_GROUP_NOT_OF_SIGNER = "handoff_group_not_of_signer", "not a group the signer may hand off for";
    HANDOFF_WITHOUT_REFERENCE = "handoff_without_reference", "hand-off without a reference";
    HANDOFF_ITEM_KIND = "handoff_item_kind", "hand-off item kind";
    HANDOFF_BEYOND_BOUNDS = "handoff_beyond_bounds", "hand-off beyond its bounds";
    CIPHERTEXT = "ciphertext", "ciphertext";
    DIRECTORY_UNAVAILABLE = "directory_unavailable", "the directory cell did not answer";
    PAIRING_CELL_UNAVAILABLE = "pairing_cell_unavailable", "the pairing's cell did not answer";
    PEER_UNREACHABLE = "peer_unreachable", "peer cell unreachable";
    PEER_REFUSED = "peer_refused", "peer refused this cell";
    CELL_STOPPING = "cell_stopping", "this cell is stopping";
    // Layers, limits and the server itself.
    BODY_TOO_LARGE = "body_too_large", "body";
    REQUEST_TIMEOUT = "request_timeout", "the request was not complete in time";
    RATE_LIMITED = "rate_limited", "too many requests";
    STORAGE = "storage", "storage";
    NOT_BUILT = "not_built", "This operation is proposed and not built.";
    INTERNAL = "internal", "The server could not complete the request.";
}

/// The code of a refusal axum answered by itself, by its status.
pub const GENERIC: &[(u16, &str)] = &[
    (400, "bad_request"),
    (404, "not_found"),
    (405, "method_not_allowed"),
    (413, "payload_too_large"),
    (415, "unsupported_media_type"),
    (422, "invalid_json"),
];

/// The code of any other status axum answered by itself.
pub const GENERIC_OTHER: &str = "refused";

/// The code of what axum answered by itself with `status`.
pub fn generic(status: u16) -> &'static str {
    GENERIC
        .iter()
        .find(|(of, _)| *of == status)
        .map_or(GENERIC_OTHER, |(_, code)| code)
}

/// Every code a problem body can carry, `ALL`'s then `GENERIC`'s.
pub fn codes() -> impl Iterator<Item = &'static str> {
    let generic = GENERIC.iter().map(|(_, code)| *code);
    ALL.iter()
        .map(|refusal| refusal.code)
        .chain(generic)
        .chain([GENERIC_OTHER])
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn snake_case(code: &str) -> bool {
        let starts = code.chars().next().is_some_and(|c| c.is_ascii_lowercase());
        let words = code.split('_').all(|word| {
            !word.is_empty()
                && word
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        });
        starts && words
    }

    #[test]
    fn codes_are_unique_and_snake_case() {
        let mut seen = HashSet::new();
        for code in codes() {
            assert!(snake_case(code), "{code} is not snake_case");
            assert!(code.len() <= 48, "{code} is too long");
            assert!(seen.insert(code), "{code} appears twice");
        }
    }

    #[test]
    fn every_refusal_has_a_detail() {
        for refusal in ALL {
            assert!(!refusal.detail.is_empty(), "{} has no detail", refusal.code);
        }
        let statuses: HashSet<u16> = GENERIC.iter().map(|(status, _)| *status).collect();
        assert_eq!(statuses.len(), GENERIC.len());
        assert_eq!(generic(405), "method_not_allowed");
        assert_eq!(generic(409), GENERIC_OTHER);
    }
}
