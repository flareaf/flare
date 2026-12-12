//! Provider bounds and stable refusal codes (docs/guidelines/push.md P3, P6).

use super::{PushProvider, RegisterPush, registration_failure};
use crate::net::NetError;

#[test]
fn provider_bounds() {
    assert!(PushProvider::Apns.valid(&"aB".repeat(100)));
    assert!(!PushProvider::Apns.valid(&"aB".repeat(101)));
    assert!(!PushProvider::Apns.valid("abc"));
    assert!(!PushProvider::Apns.valid("zz"));
    assert!(PushProvider::Fcm.valid(&"a9_:-".repeat(819)));
    assert!(PushProvider::Fcm.valid(&"a".repeat(4096)));
    assert!(!PushProvider::Fcm.valid(&"a".repeat(4097)));
    assert!(!PushProvider::Fcm.valid("token="));
    assert!(PushProvider::Unifiedpush.valid(&"é".repeat(1024)));
    assert!(!PushProvider::Unifiedpush.valid(&"é".repeat(1025)));
}

#[test]
fn refusals_use_status_and_code() {
    let cases = [
        (503, "push_target_unavailable", None, RegisterPush::Pending),
        (422, "push_target_invalid", None, RegisterPush::Invalid),
        (
            422,
            "push_provider_not_set_up",
            None,
            RegisterPush::NotSetUp,
        ),
        (503, "push_target_invalid", None, RegisterPush::Failed),
        (
            429,
            "rate_limited",
            Some(7),
            RegisterPush::RateLimited {
                retry_after: Some(7),
            },
        ),
    ];
    for (status, code, retry_after, expected) in cases {
        let refusal = NetError::Refused {
            status,
            code: Some(code.to_owned()),
            retry_after,
        };
        assert_eq!(registration_failure(refusal.into()), expected);
    }
}
