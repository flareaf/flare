//! Tests of the settings (docs/threesix-lineage.md "Kept as is"): every
//! default, every variable, and each value that stops the program. They go
//! through `from_lookup`, never the process environment.

use super::*;

type Pairs = &'static [(&'static str, &'static str)];

fn from(pairs: Pairs) -> Result<Config, ConfigError> {
    Config::from_lookup(|name| {
        let found = pairs.iter().find(|(key, _)| *key == name);
        found.map(|(_, value)| (*value).to_owned())
    })
}

/// The variable a refusal names.
fn refused(pairs: Pairs) -> Option<&'static str> {
    match from(pairs).err() {
        Some(ConfigError::Invalid { name, .. }) => Some(name),
        _ => None,
    }
}

#[test]
fn defaults_when_nothing_is_set() -> Result<(), ConfigError> {
    let config = from(&[])?;
    assert_eq!(config.listen, SocketAddr::from(([127, 0, 0, 1], 8080)));
    assert_eq!(config.cell_host, "localhost");
    assert_eq!(config.server, "localhost");
    assert_eq!(config.directory, "localhost");
    assert_eq!(config.db, PathBuf::from("flare.db"));
    assert_eq!(config.cell_key, PathBuf::from("flare-cell.key"));
    assert_eq!(
        config.blobs,
        BlobLocation::File(PathBuf::from("flare-blobs"))
    );
    assert_eq!(config.upload_dir, PathBuf::from("flare-uploads"));
    assert_eq!(config.s3_endpoint, None);
    assert_eq!(config.s3_access_key, None);
    assert_eq!(config.s3_secret_key, None);
    assert_eq!(config.peers, None);
    assert_eq!(config.max_message_bytes, 262_144);
    assert_eq!(config.max_handshake_bytes, 1_048_576);
    assert_eq!(config.max_blob_bytes, 104_857_600);
    assert_eq!(config.blob_min_free_bytes, 2 << 30);
    assert_eq!(config.blob_retention, BlobRetention::Relay);
    assert_eq!(config.s3_region, "auto");
    assert_eq!(config.mailbox_ttl_days, 30);
    assert_eq!(config.outbox_max_bytes, 1 << 30);
    assert_eq!(config.group_blob_bytes, 4 << 30);
    assert_eq!(config.metrics_dir, None);
    assert_eq!(config.metrics_tier, MetricsTier::Local);
    Ok(())
}

#[test]
fn reads_every_setting() -> Result<(), ConfigError> {
    let config = from(&[
        ("FLARE_LISTEN", "[::1]:9000"),
        ("FLARE_CELL_HOST", "EU1.flare.test"),
        ("FLARE_SERVER", "flare.test"),
        ("FLARE_DIRECTORY", "eu2.flare.test"),
        ("FLARE_DB", "/var/lib/flare/cell.db"),
        ("FLARE_CELL_KEY", "/etc/flare/cell.key"),
        ("FLARE_VRF_KEY", "/run/secrets/vrf.key"),
        ("FLARE_BLOBS", "s3://flare-blobs"),
        ("FLARE_S3_ENDPOINT", "https://s3.test"),
        ("FLARE_S3_ACCESS_KEY", "access"),
        ("FLARE_S3_SECRET_KEY", "secret"),
        ("FLARE_UPLOAD_DIR", "/var/lib/flare/uploads"),
        ("FLARE_PEERS", "/etc/flare/peers.json"),
        ("FLARE_MAX_MESSAGE_BYTES", "1000"),
        ("FLARE_MAX_HANDSHAKE_BYTES", "1500"),
        ("FLARE_MAX_BLOB_BYTES", "2000"),
        ("FLARE_BLOB_MIN_FREE_BYTES", "5000"),
        ("FLARE_BLOB_RETENTION", "keep"),
        ("FLARE_S3_REGION", "eu-central-1"),
        ("FLARE_MAILBOX_TTL_DAYS", "4"),
        ("FLARE_OUTBOX_MAX_BYTES", "6000"),
        ("FLARE_GROUP_BLOB_BYTES", "2000"),
        ("FLARE_METRICS_DIR", "/var/lib/flare/metrics"),
        ("FLARE_METRICS_TIER", "production"),
    ])?;
    assert_eq!(
        config.listen,
        SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], 9000))
    );
    assert_eq!(config.cell_host, "eu1.flare.test");
    assert_eq!(config.server, "flare.test");
    assert_eq!(config.directory, "eu2.flare.test");
    assert_eq!(config.db, PathBuf::from("/var/lib/flare/cell.db"));
    assert_eq!(config.cell_key, PathBuf::from("/etc/flare/cell.key"));
    assert_eq!(config.vrf_key, PathBuf::from("/run/secrets/vrf.key"));
    let bucket = "flare-blobs".to_owned();
    assert_eq!(config.blobs, BlobLocation::S3 { bucket });
    assert_eq!(config.s3_endpoint.as_deref(), Some("https://s3.test"));
    assert_eq!(config.s3_access_key.as_deref(), Some("access"));
    assert_eq!(config.s3_secret_key.as_deref(), Some("secret"));
    assert_eq!(config.upload_dir, PathBuf::from("/var/lib/flare/uploads"));
    assert_eq!(config.peers, Some(PathBuf::from("/etc/flare/peers.json")));
    assert_eq!(config.max_message_bytes, 1000);
    assert_eq!(config.max_handshake_bytes, 1500);
    assert_eq!(config.max_blob_bytes, 2000);
    assert_eq!(config.blob_min_free_bytes, 5000);
    assert_eq!(config.blob_retention, BlobRetention::Keep);
    assert_eq!(config.s3_region, "eu-central-1");
    assert_eq!(config.mailbox_ttl_days, 4);
    assert_eq!(config.outbox_max_bytes, 6000);
    assert_eq!(config.group_blob_bytes, 2000);
    assert_eq!(
        config.metrics_dir,
        Some(PathBuf::from("/var/lib/flare/metrics"))
    );
    assert_eq!(config.metrics_tier, MetricsTier::Production);
    Ok(())
}

#[test]
fn the_vrf_key_defaults_beside_the_cell_key() -> Result<(), ConfigError> {
    assert_eq!(from(&[])?.vrf_key, PathBuf::from("flare-vrf.key"));
    let beside = from(&[("FLARE_CELL_KEY", "/var/lib/flare/cell.key")])?;
    assert_eq!(
        beside.vrf_key,
        PathBuf::from("/var/lib/flare/flare-vrf.key")
    );
    Ok(())
}

#[test]
fn metrics_tier_is_a_closed_operator_setting() -> Result<(), ConfigError> {
    assert_eq!(
        from(&[("FLARE_METRICS_TIER", "staging")])?.metrics_tier,
        MetricsTier::Staging
    );
    assert_eq!(
        refused(&[("FLARE_METRICS_TIER", "hosted")]),
        Some("FLARE_METRICS_TIER")
    );
    Ok(())
}

#[test]
fn server_and_directory_default_to_the_cell_host() -> Result<(), ConfigError> {
    let config = from(&[("FLARE_CELL_HOST", "eu1.flare.test")])?;
    assert_eq!(config.server, "eu1.flare.test");
    assert_eq!(config.directory, "eu1.flare.test");
    Ok(())
}

#[test]
fn empty_value_counts_as_unset() -> Result<(), ConfigError> {
    let config = from(&[
        ("FLARE_LISTEN", ""),
        ("FLARE_CELL_HOST", ""),
        ("FLARE_BLOBS", ""),
    ])?;
    assert_eq!(config.listen, SocketAddr::from(([127, 0, 0, 1], 8080)));
    assert_eq!(config.cell_host, "localhost");
    assert_eq!(
        config.blobs,
        BlobLocation::File(PathBuf::from("flare-blobs"))
    );
    Ok(())
}

#[test]
fn rejects_a_bad_listen_address() {
    assert_eq!(
        refused(&[("FLARE_LISTEN", "localhost")]),
        Some("FLARE_LISTEN")
    );
    assert_eq!(
        refused(&[("FLARE_LISTEN", "127.0.0.1")]),
        Some("FLARE_LISTEN")
    );
}

#[test]
fn rejects_a_non_numeric_or_zero_limit() {
    let name = "FLARE_MAX_MESSAGE_BYTES";
    assert_eq!(refused(&[("FLARE_MAX_MESSAGE_BYTES", "many")]), Some(name));
    assert_eq!(refused(&[("FLARE_MAX_MESSAGE_BYTES", "0")]), Some(name));
    assert_eq!(refused(&[("FLARE_MAX_MESSAGE_BYTES", "-1")]), Some(name));
}

#[test]
fn blobs_are_relayed_or_kept() {
    assert_eq!(
        refused(&[("FLARE_BLOB_RETENTION", "forever")]),
        Some("FLARE_BLOB_RETENTION")
    );
}

#[test]
fn a_blob_limit_over_a_groups_burst_is_refused() {
    let name = Some("FLARE_MAX_BLOB_BYTES");
    assert_eq!(refused(&[("FLARE_MAX_BLOB_BYTES", "1073741825")]), name);
    assert!(from(&[("FLARE_MAX_BLOB_BYTES", "1073741824")]).is_ok());
}

#[test]
fn an_s3_endpoint_is_https_or_loopback() {
    let with = |endpoint: &'static str| {
        Config::from_lookup(|name| {
            let value = match name {
                "FLARE_BLOBS" => "s3://flare-blobs",
                "FLARE_S3_ENDPOINT" => endpoint,
                "FLARE_S3_ACCESS_KEY" | "FLARE_S3_SECRET_KEY" => "key",
                _ => return None,
            };
            Some(value.to_owned())
        })
    };
    for endpoint in [
        "https://s3.test",
        "http://127.0.0.1:9000",
        "http://[::1]:9000",
        "http://localhost",
    ] {
        assert!(with(endpoint).is_ok(), "{endpoint}");
    }
    for endpoint in [
        "http://s3.test",
        "http://10.0.0.2:9000",
        "s3.test",
        "ftp://localhost",
    ] {
        let refused = with(endpoint).err();
        let name = match refused {
            Some(ConfigError::Invalid { name, .. }) => name,
            _ => "",
        };
        assert_eq!(name, "FLARE_S3_ENDPOINT", "{endpoint}");
    }
}

#[test]
fn a_handshake_limit_under_the_message_limit_is_refused() -> Result<(), ConfigError> {
    let name = "FLARE_MAX_HANDSHAKE_BYTES";
    assert_eq!(
        refused(&[("FLARE_MAX_HANDSHAKE_BYTES", "262143")]),
        Some(name)
    );
    let lowered = &[
        ("FLARE_MAX_MESSAGE_BYTES", "1000"),
        ("FLARE_MAX_HANDSHAKE_BYTES", "999"),
    ];
    assert_eq!(refused(lowered), Some(name));
    let equal = from(&[
        ("FLARE_MAX_MESSAGE_BYTES", "1000"),
        ("FLARE_MAX_HANDSHAKE_BYTES", "1000"),
    ])?;
    assert_eq!(equal.max_handshake_bytes, 1000);
    Ok(())
}

#[test]
fn rejects_an_unknown_blob_scheme() {
    assert_eq!(
        refused(&[("FLARE_BLOBS", "ftp://host/blobs")]),
        Some("FLARE_BLOBS")
    );
    assert_eq!(
        refused(&[("FLARE_BLOBS", "file://relative")]),
        Some("FLARE_BLOBS")
    );
    assert_eq!(refused(&[("FLARE_BLOBS", "s3://")]), Some("FLARE_BLOBS"));
}

#[test]
fn rejects_s3_without_credentials() {
    let refusal = refused(&[
        ("FLARE_BLOBS", "s3://flare-blobs"),
        ("FLARE_S3_ENDPOINT", "https://s3.test"),
        ("FLARE_S3_ACCESS_KEY", "access"),
    ]);
    assert_eq!(refusal, Some("FLARE_S3_SECRET_KEY"));
    assert_eq!(
        refused(&[("FLARE_BLOBS", "s3://flare-blobs")]),
        Some("FLARE_S3_ENDPOINT")
    );
}

#[test]
fn rejects_a_host_with_an_at_sign() {
    assert_eq!(
        refused(&[("FLARE_CELL_HOST", "user@host")]),
        Some("FLARE_CELL_HOST")
    );
    assert_eq!(
        refused(&[("FLARE_SERVER", "flare.test/x")]),
        Some("FLARE_SERVER")
    );
    assert_eq!(
        refused(&[("FLARE_DIRECTORY", "eu 1")]),
        Some("FLARE_DIRECTORY")
    );
    // An address could not carry it, so the cell could not make an id.
    assert_eq!(
        refused(&[("FLARE_CELL_HOST", "eu_1.test")]),
        Some("FLARE_CELL_HOST")
    );
}

#[test]
fn an_error_names_the_variable_and_not_its_value() {
    let error = from(&[
        ("FLARE_S3_SECRET_KEY", "hunter2"),
        ("FLARE_LISTEN", "hunter2"),
    ])
    .err();
    let text = error.map(|error| error.to_string()).unwrap_or_default();
    assert!(text.starts_with("FLARE_LISTEN "));
    assert!(!text.contains("hunter2"));
}

#[test]
fn a_groups_blob_bytes_hold_at_least_the_largest_blob() {
    let refused = from(&[
        ("FLARE_MAX_BLOB_BYTES", "2000"),
        ("FLARE_GROUP_BLOB_BYTES", "1999"),
    ]);
    assert_eq!(
        refused.err(),
        Some(ConfigError::Invalid {
            name: "FLARE_GROUP_BLOB_BYTES",
            reason: "must be at least FLARE_MAX_BLOB_BYTES",
        })
    );
    let equal = from(&[
        ("FLARE_MAX_BLOB_BYTES", "2000"),
        ("FLARE_GROUP_BLOB_BYTES", "2000"),
    ]);
    assert_eq!(equal.map(|config| config.group_blob_bytes).ok(), Some(2000));
}

#[test]
fn media_is_off_unless_turned_on() -> Result<(), ConfigError> {
    assert!(!from(&[])?.media);
    assert!(from(&[("FLARE_MEDIA", "on")])?.media);
    assert!(!from(&[("FLARE_MEDIA", "off")])?.media);
    assert_eq!(refused(&[("FLARE_MEDIA", "true")]), Some("FLARE_MEDIA"));
    Ok(())
}

mod push;

mod turn;
