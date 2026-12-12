//! Tests of the target a signature must name (docs/guidelines/keys.md K1):
//! this cell's host, whole and without regard to case.

use std::error::Error;

use axum::http::{HeaderMap, HeaderValue, Uri, header};
use tempfile::TempDir;

use super::signed_target;
use crate::config::Config;
use crate::state::{AppState, Clock};

type Tested = Result<(), Box<dyn Error>>;

/// A cell named `host`, in a directory that goes away with it.
fn cell(host: &str) -> Result<(TempDir, AppState), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let at = |name: &str| dir.path().join(name).display().to_string();
    let config = Config::from_lookup(|name| match name {
        "FLARE_CELL_HOST" => Some(host.to_owned()),
        "FLARE_DB" => Some(at("flare.db")),
        "FLARE_CELL_KEY" => Some(at("cell.key")),
        "FLARE_UPLOAD_DIR" => Some(at("uploads")),
        "FLARE_BLOBS" => Some(format!("file://{}", at("blobs"))),
        _ => None,
    })?;
    Ok((dir, AppState::open(config, Clock::system())?))
}

/// The target of a request with these `Host` headers and this URI.
fn target(
    app: &AppState,
    hosts: &[&'static str],
    uri: &str,
) -> Result<Option<String>, Box<dyn Error>> {
    let mut headers = HeaderMap::new();
    for host in hosts {
        headers.append(header::HOST, HeaderValue::from_static(host));
    }
    Ok(signed_target(app, &headers, &uri.parse::<Uri>()?))
}

#[test]
fn signed_target_is_the_target_of_a_request_to_this_cell() -> Tested {
    let (_dir, app) = cell("cell.test")?;
    let expected = Some("https://cell.test/v1/mailbox?after=7".to_owned());
    let over_http1 = target(&app, &["cell.test"], "/v1/mailbox?after=7")?;
    assert_eq!(over_http1, expected);
    // HTTP/2 has no `Host` header: the URI carries the name.
    let over_http2 = target(&app, &[], "https://cell.test/v1/mailbox?after=7")?;
    assert_eq!(over_http2, expected);
    Ok(())
}

#[test]
fn signed_target_refuses_another_host() -> Tested {
    let (_dir, app) = cell("cell.test")?;
    let path = "/v1/mailbox";
    for host in ["other.test", "cell.test.other.test", "cell.test:443"] {
        assert_eq!(target(&app, &[host], path)?, None, "{host}");
    }
    assert_eq!(target(&app, &[], path)?, None);
    assert_eq!(target(&app, &["cell.test", "cell.test"], path)?, None);
    // The authority is compared whole.
    let with_user = "https://user@cell.test/v1/mailbox";
    assert_eq!(target(&app, &[], with_user)?, None);
    Ok(())
}

#[test]
fn signed_target_compares_the_host_without_case() -> Tested {
    let (_dir, app) = cell("cell.test")?;
    // Accepted, and written as the request wrote it: those are the bytes
    // the client signed.
    let found = target(&app, &["CELL.Test"], "/v1/devices")?;
    assert_eq!(found.as_deref(), Some("https://CELL.Test/v1/devices"));
    Ok(())
}

#[test]
fn signed_target_compares_a_port_with_the_host() -> Tested {
    let (_dir, app) = cell("localhost:4181")?;
    let path = "/v1/devices";
    let found = target(&app, &["localhost:4181"], path)?;
    assert_eq!(found.as_deref(), Some("https://localhost:4181/v1/devices"));
    assert_eq!(target(&app, &["localhost"], path)?, None);
    assert_eq!(target(&app, &["localhost:4182"], path)?, None);
    Ok(())
}
