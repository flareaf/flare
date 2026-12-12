//! The push providers' settings (docs/guidelines/push.md; docs/deployment-roadmap.md
//! rules 2 and 4), through the helpers of `config::tests`.

use super::*;

#[test]
fn push_settings_default_to_none() -> Result<(), ConfigError> {
    let push = from(&[])?.push;
    assert!(push.apns.is_none() && push.fcm.is_none() && !push.insecure_targets);
    assert_eq!(push.apns_url, "https://api.push.apple.com");
    assert_eq!(push.fcm_url, "https://fcm.googleapis.com");
    Ok(())
}

const APNS: Pairs = &[
    ("FLARE_APNS_KEY", "/keys/apns.p8"),
    ("FLARE_APNS_KEY_ID", "KEY123"),
    ("FLARE_APNS_TEAM_ID", "TEAM123"),
    ("FLARE_APNS_TOPIC", "app.flare"),
];

#[test]
fn partial_apns_settings_stop_the_start() {
    for left_out in 0..APNS.len() {
        let some: Vec<_> = (0..APNS.len())
            .filter(|i| *i != left_out)
            .map(|i| APNS[i])
            .collect();
        assert_eq!(refused(some.leak()), Some("FLARE_APNS_KEY"));
    }
}

#[test]
fn full_apns_settings_parse() -> Result<(), ConfigError> {
    let all: Vec<_> = [APNS, &[("FLARE_FCM_SERVICE_ACCOUNT", "/keys/fcm.json")]].concat();
    let push = from(all.leak())?.push;
    let apns = push.apns.ok_or(ConfigError::Invalid {
        name: "test",
        reason: "no apns",
    })?;
    assert_eq!(
        (apns.key, apns.key_id, apns.team_id),
        (
            PathBuf::from("/keys/apns.p8"),
            "KEY123".into(),
            "TEAM123".into()
        )
    );
    assert_eq!(apns.topic, "app.flare");
    assert_eq!(
        push.fcm.map(|fcm| fcm.service_account),
        Some(PathBuf::from("/keys/fcm.json"))
    );
    Ok(())
}

#[test]
fn provider_urls_are_https_or_loopback() -> Result<(), ConfigError> {
    let local = from(&[
        ("FLARE_APNS_URL", "http://127.0.0.1:9/"),
        ("FLARE_FCM_URL", "http://localhost:9"),
    ])?;
    assert_eq!(
        (local.push.apns_url.as_str(), local.push.fcm_url.as_str()),
        ("http://127.0.0.1:9", "http://localhost:9")
    );
    assert_eq!(
        refused(&[("FLARE_APNS_URL", "http://push.test")]),
        Some("FLARE_APNS_URL")
    );
    assert_eq!(
        refused(&[("FLARE_FCM_URL", "ftp://fcm.test")]),
        Some("FLARE_FCM_URL")
    );
    assert_eq!(
        refused(&[("FLARE_PUSH_INSECURE_TARGETS", "yes")]),
        Some("FLARE_PUSH_INSECURE_TARGETS")
    );
    Ok(())
}

#[test]
fn insecure_targets_are_for_a_local_cell() -> Result<(), ConfigError> {
    for host in [
        "localhost",
        "127.0.0.1:8443",
        "::1",
        "cell.test",
        "a.cell.test:9",
    ] {
        let pairs = [
            ("FLARE_CELL_HOST", host),
            ("FLARE_PUSH_INSECURE_TARGETS", "1"),
        ];
        assert!(from(pairs.to_vec().leak())?.push.insecure_targets, "{host}");
    }
    for host in ["cell.example", "test", "cell.test.example", "10.0.0.1"] {
        let pairs = [
            ("FLARE_CELL_HOST", host),
            ("FLARE_PUSH_INSECURE_TARGETS", "1"),
        ];
        assert_eq!(
            refused(pairs.to_vec().leak()),
            Some("FLARE_PUSH_INSECURE_TARGETS"),
            "{host}"
        );
    }
    Ok(())
}
