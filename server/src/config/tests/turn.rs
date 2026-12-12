//! The relay provider's settings (docs/guidelines/delivery.md D14;
//! docs/deployment-roadmap.md rules 2 and 4), through the helpers of
//! `config::tests`.

use super::*;

const TURN: Pairs = &[
    ("FLARE_TURN_KEY_ID", "key"),
    ("FLARE_TURN_API_TOKEN", "word"),
];

#[test]
fn turn_defaults_to_none() -> Result<(), ConfigError> {
    assert!(from(&[])?.turn.is_none());
    Ok(())
}

#[test]
fn turn_needs_both_settings() -> Result<(), ConfigError> {
    let turn = from(TURN)?.turn.ok_or(ConfigError::Invalid {
        name: "FLARE_TURN_KEY_ID",
        reason: "absent",
    })?;
    assert_eq!(
        (turn.key_id.as_str(), turn.api_token.as_str()),
        ("key", "word")
    );
    for one in TURN {
        assert_eq!(
            refused(std::slice::from_ref(one)),
            Some("FLARE_TURN_KEY_ID")
        );
    }
    Ok(())
}

#[test]
fn turn_url_defaults_to_cloudflare() -> Result<(), ConfigError> {
    let url = from(TURN)?.turn.map(|turn| turn.url);
    assert_eq!(url.as_deref(), Some("https://rtc.live.cloudflare.com"));
    Ok(())
}

#[test]
fn turn_url_is_https_or_loopback() -> Result<(), ConfigError> {
    let with = |url: &'static str| -> Vec<(&'static str, &'static str)> {
        let mut pairs = TURN.to_vec();
        pairs.push(("FLARE_TURN_URL", url));
        pairs
    };
    for (url, kept) in [
        ("https://turn.test/", "https://turn.test"),
        ("http://127.0.0.1:9/", "http://127.0.0.1:9"),
    ] {
        let pairs: Pairs = with(url).leak();
        assert_eq!(
            from(pairs)?.turn.map(|turn| turn.url).as_deref(),
            Some(kept)
        );
    }
    let plain: Pairs = with("http://turn.test").leak();
    assert_eq!(refused(plain), Some("FLARE_TURN_URL"));
    Ok(())
}
