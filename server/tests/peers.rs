//! Peers files, cell numbers and the homes of accounts from before homes
//! were kept (docs/guidelines/cells.md C5, C6): what needs no served cell.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Bytes;
use flare_server::cells::peers::{ANSWER_CAP, Peers, read_capped};
use flare_server::config::{Config, ConfigError};
use flare_server::error::ApiError;
use flare_server::store::SqliteStore;
use flare_server::store::accounts::{AccountStore, DeviceKind, NewDeviceRow};
use flare_server::store::homes::HomesStore;
use support::cells::PeerFile;

const OWN: [u8; 32] = [1; 32];

type Entry<'a> = (&'a str, [u8; 32], u8, Option<&'a str>);

/// This cell's own entry.
const SELF: Entry<'static> = ("c1.test", OWN, 0, None);

fn config(settings: &[(&str, String)]) -> Result<Config, ConfigError> {
    Config::from_lookup(|name| {
        let found = settings.iter().find(|(key, _)| *key == name);
        found.map(|(_, value)| value.clone())
    })
}

/// The peers of cell `c1.test`, number 0, with key `OWN`, from a file of
/// `entries` that marks `directory`, with `extra` settings.
fn load_with(
    entries: &[Entry<'_>],
    directory: &str,
    extra: &[(&str, String)],
) -> Result<Peers, ConfigError> {
    let file = PeerFile::write(entries, directory);
    let mut settings = vec![
        ("FLARE_CELL_HOST", "c1.test".to_owned()),
        ("FLARE_PEERS", file.setting()),
    ];
    settings.extend(extra.iter().cloned());
    Peers::load(&config(&settings).unwrap(), &OWN)
}

/// The peers of `c1.test`, the directory, from a file listing it and
/// `entries`.
fn load(entries: &[Entry<'_>]) -> Result<Peers, ConfigError> {
    let mut listed = vec![SELF];
    listed.extend_from_slice(entries);
    load_with(&listed, "c1.test", &[])
}

fn refused(peers: Result<Peers, ConfigError>) -> bool {
    refused_as(peers, "FLARE_PEERS")
}

fn refused_as(peers: Result<Peers, ConfigError>, setting: &str) -> bool {
    matches!(peers.err(), Some(ConfigError::Invalid { name, .. }) if name == setting)
}

#[test]
fn peers_file_skips_own_host_and_rejects_a_duplicate() {
    let (two, three) = ([2; 32], [3; 32]);
    let peers = load(&[("C2.test", two, 1, None)]).unwrap();
    assert_eq!(peers.hosts().collect::<Vec<_>>(), ["c2.test"]);
    let peer = peers.get("c2.test").unwrap();
    assert_eq!(peer.url.as_str(), "https://c2.test/");
    assert!(peers.get("c1.test").is_none());
    assert!(load(&[]).unwrap().is_empty());

    // A host twice, a number twice, this cell's own number included.
    assert!(refused(load(&[
        ("c2.test", two, 1, None),
        ("c2.test", three, 2, None)
    ])));
    assert!(refused(load(&[
        ("c2.test", two, 1, None),
        ("c3.test", three, 1, None)
    ])));
    assert!(refused(load(&[("c2.test", two, 0, None)])));
    // This cell with another key or another number, its key under another
    // host, a number above 9, a key that is not 32 bytes.
    let own =
        |key: [u8; 32], number: u8| load_with(&[("c1.test", key, number, None)], "c1.test", &[]);
    assert!(refused(own(three, 0)));
    assert!(refused(own(OWN, 5)));
    assert!(refused(load(&[("c9.test", OWN, 4, None)])));
    assert!(refused(load(&[("c2.test", two, 10, None)])));
    let file = PeerFile::write(&[], "c1.test");
    std::fs::write(
        &file.path,
        r#"[{"host": "c1.test", "public_key": "AAAA", "number": 0, "directory": true}]"#,
    )
    .unwrap();
    let settings = [
        ("FLARE_CELL_HOST", "c1.test".to_owned()),
        ("FLARE_PEERS", file.setting()),
    ];
    assert!(refused(Peers::load(&config(&settings).unwrap(), &OWN)));
    // An unreadable file.
    let missing = [("FLARE_PEERS", "/nonexistent/peers.json".to_owned())];
    assert!(refused(Peers::load(&config(&missing).unwrap(), &OWN)));
}

#[test]
fn a_peers_file_without_this_cell_or_one_directory_is_refused() {
    let two = ("c2.test", [2; 32], 1, None);
    // The file of another tier: this cell is not in it.
    assert!(refused(load_with(&[two], "c2.test", &[])));
    // No directory, and two.
    assert!(refused(load_with(&[SELF, two], "nobody.test", &[])));
    let file = PeerFile::write(&[SELF, two], "c1.test");
    let mut cells: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file.path).unwrap()).unwrap();
    cells[1]["directory"] = serde_json::json!(true);
    std::fs::write(&file.path, serde_json::to_vec(&cells).unwrap()).unwrap();
    let settings = [
        ("FLARE_CELL_HOST", "c1.test".to_owned()),
        ("FLARE_PEERS", file.setting()),
    ];
    assert!(refused(Peers::load(&config(&settings).unwrap(), &OWN)));
    // The file names the directory; a FLARE_DIRECTORY that disagrees stops
    // the cell, one that agrees is taken.
    let peers = load_with(&[SELF, two], "c2.test", &[]).unwrap();
    assert_eq!(peers.directory(), Some("c2.test"));
    let named = |host: &str| [("FLARE_DIRECTORY", host.to_owned())];
    let other = load_with(&[SELF, two], "c2.test", &named("c1.test"));
    assert!(refused_as(other, "FLARE_DIRECTORY"));
    let agreed = load_with(&[SELF, two], "c2.test", &named("c2.test"));
    assert_eq!(agreed.unwrap().directory(), Some("c2.test"));
}

#[test]
fn a_key_listed_twice_is_refused() {
    let shared = [7; 32];
    let twice = load(&[("c2.test", shared, 1, None), ("c3.test", shared, 2, None)]);
    assert!(refused(twice));
}

#[test]
fn an_http_peer_url_is_refused_unless_it_is_this_machine() {
    let at = |url: &'static str| load(&[("c2.test", [2; 32], 1, Some(url))]);
    for local in [
        "http://127.0.0.1:8080",
        "http://[::1]:8080",
        "http://localhost:8080",
    ] {
        assert!(at(local).is_ok(), "{local}");
    }
    for other in ["http://c2.test", "http://10.0.0.2:8080", "ftp://c2.test"] {
        assert!(refused(at(other)), "{other}");
    }
    assert!(at("https://10.0.0.2:8443").is_ok());
}

#[tokio::test]
async fn an_answer_over_its_cap_is_unreachable() {
    let answer = |len: usize, length_header: bool| {
        let mut response = axum::http::Response::new(Bytes::from(vec![b'x'; len]));
        if length_header {
            response.headers_mut().insert("content-length", len.into());
        }
        reqwest::Response::from(response)
    };
    let read = read_capped(answer(ANSWER_CAP, true), ANSWER_CAP).await;
    assert_eq!(read.unwrap().len(), ANSWER_CAP);
    for length_header in [true, false] {
        let over = read_capped(answer(ANSWER_CAP + 1, length_header), ANSWER_CAP).await;
        assert!(matches!(over, Err(ApiError::Unavailable(_))));
    }
}

#[test]
fn cell_number_defaults_to_0_and_refuses_10() {
    assert_eq!(config(&[]).unwrap().cell_number, 0);
    let number = |value: &str| config(&[("FLARE_CELL_NUMBER", value.to_owned())]);
    assert_eq!(number("9").unwrap().cell_number, 9);
    for bad in ["10", "-1", "three"] {
        let refused = number(bad).err();
        let name = match refused {
            Some(ConfigError::Invalid { name, .. }) => name,
            _ => panic!("FLARE_CELL_NUMBER={bad} was taken"),
        };
        assert_eq!(name, "FLARE_CELL_NUMBER");
    }

    let peers = load(&[("c2.test", [2; 32], 4, None), ("c3.test", [3; 32], 7, None)]).unwrap();
    assert_eq!(peers.by_number(4).unwrap().host, "c2.test");
    assert_eq!(peers.by_number(7).unwrap().host, "c3.test");
    assert!(peers.by_number(5).is_none());
}

#[tokio::test]
async fn accounts_from_before_homes_are_adopted() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("flare.db")).unwrap();
    let device = NewDeviceRow {
        device_id: "aaaaaaaaaaaaaaaaaaaaaaaaaa@c1.test".parse().unwrap(),
        identity_key: [1; 32],
        kind: DeviceKind::Device,
        subject_key: [2; 32],
        credential: b"credential".to_vec(),
        not_after: None,
    };
    store
        .account_create(device, Vec::new(), None, 1_767_225_600)
        .await
        .unwrap();
    assert_eq!(store.home_get([1; 32]).await.unwrap(), None);
    // Made without a home, it got no key-log leaf here either.
    assert!(!store.holds_directory_rows().unwrap());

    assert_eq!(store.homes_adopt("c1.test").unwrap(), 1);
    assert_eq!(
        store.home_get([1; 32]).await.unwrap().as_deref(),
        Some("c1.test")
    );
    assert_eq!(store.homes_adopt("c1.test").unwrap(), 0);
    assert!(!store.holds_directory_rows().unwrap());
}
