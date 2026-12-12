//! TURN reply validation and renewal scheduling (delivery.md D14; app.md F5).

use super::*;

#[test]
fn relay_credentials_are_usable_only_with_allowed_urls() {
    let reply = |urls| Reply {
        urls,
        username: "synthetic".into(),
        credential: "synthetic".into(),
        ttl: 3600,
    };
    let good = reply(vec![
        "https://blocked.test".into(),
        "turns:relay.test:443".into(),
    ])
    .usable();
    assert!(
        matches!(good, Ok(Mint { servers, .. }) if servers[0].urls == ["turns:relay.test:443"])
    );
    assert!(reply(vec!["https://blocked.test".into()]).usable().is_err());
    assert_eq!(
        renew_after(Duration::from_secs(3600)),
        Duration::from_secs(3480)
    );
}
