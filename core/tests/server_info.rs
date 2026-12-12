//! The public cell description, before signup and after an offline
//! restart (ARCHITECTURE.md D9, §7; docs/guidelines/app.md F3, F5).

mod support;

use std::sync::Arc;

use flare_core::outcome::{AccountState, EraseDevice, Event, ServerInfo};
use support::people::create_account;
use support::proxy::{BlobFault, Proxy};
use support::{Cell, Device};
use tokio::sync::Notify;

#[tokio::test]
async fn a_cell_names_itself_and_keeps_no_media_by_default() {
    // The harness turns agents on; the server's own default is off.
    let cell = Cell::start_with(&[("FLARE_AGENTS", "off")]).await;
    let device = Device::new(&cell.addr);
    let (core, _) = device.open();

    assert!(matches!(
        core.server_info().await,
        ServerInfo::Known {
            cell: host,
            media: false,
            calls: false,
            agents: false,
            ..
        } if host == cell.addr.host
    ));
}

#[tokio::test]
async fn the_last_answer_survives_a_restart_and_gates_without_network() {
    let cell = Cell::start_with(&[("FLARE_MEDIA", "on")]).await;
    let mut device = Device::new(&cell.addr);
    let (first, _) = device.open();
    assert!(!first.media_known());
    let description = first.server_info().await;
    assert!(description.agents());
    assert!(first.media_known());
    assert!(!first.calls_known());
    drop(first);
    drop(cell);
    // A fixed unreachable transport avoids racing the kernel's child exit.
    device.addr.base = "http://127.0.0.1:0".to_owned();

    let (offline, _) = device.open();
    assert!(offline.media_known());
    assert!(!offline.calls_known());
    assert_eq!(offline.server_info().await, description);
}

#[tokio::test]
async fn an_unreached_cell_cannot_inherit_another_cells_capabilities() {
    let cell = Cell::start_with(&[("FLARE_MEDIA", "on")]).await;
    let mut device = Device::new(&cell.addr);
    let (first, _) = device.open();
    assert!(first.server_info().await.media());
    drop(first);

    device.addr.host = "other.test".to_owned();
    let (other, _) = device.open();
    assert!(!other.media_known());
    assert_eq!(
        other.server_info().await,
        ServerInfo::Unreached {
            server: "test.server".to_owned(),
            cell: "other.test".to_owned(),
        }
    );
}

#[tokio::test]
async fn capability_reads_do_not_replace_the_cli_bootstrap() -> std::io::Result<()> {
    let cell = Cell::start().await;
    let device = Device::new(&cell.addr);
    let bootstrap = device.dir.path().join("cell.json");
    let recorded = serde_json::json!({
        "url": cell.addr.base,
        "host": cell.addr.host,
        "server": "test.server",
    })
    .to_string();
    std::fs::write(&bootstrap, &recorded)?;
    let (core, _) = device.open();
    assert!(matches!(core.server_info().await, ServerInfo::Known { .. }));
    assert_eq!(std::fs::read_to_string(bootstrap)?, recorded);
    Ok(())
}

#[tokio::test]
async fn a_registered_account_uses_its_home_after_a_build_cell_change() {
    let home = Cell::start_with(&[("FLARE_MEDIA", "on")]).await;
    let mut device = Device::new(&home.addr);
    let (first, _) = device.open();
    create_account(&first, "Ana").await;
    let home_info = first.server_info().await;
    assert!(home_info.media());
    drop(first);

    let other = Cell::start().await;
    let proxy = Proxy::start(other.port).await;
    device.addr = other.addr.clone();
    device.addr.base.clone_from(&proxy.base);
    drop(home);

    let (reopened, _) = device.open();
    assert!(matches!(
        reopened.account().await,
        AccountState::Ready { .. }
    ));
    assert_eq!(reopened.server_info().await, home_info);
    assert!(reopened.media_known());
    assert!(proxy.seen.lock().is_ok_and(|seen| seen.is_empty()));
}

#[tokio::test]
async fn concurrent_screens_share_one_description_read() {
    let cell = Cell::start().await;
    let proxy = Proxy::start(cell.port).await;
    let mut device = Device::new(&cell.addr);
    device.addr.base.clone_from(&proxy.base);
    let (core, _) = device.open();

    let (a, b) = tokio::join!(core.server_info(), core.server_info());
    assert!(matches!(a, ServerInfo::Known { .. }));
    assert_eq!(a, b);
    assert!(proxy.seen.lock().is_ok_and(|seen| seen.len() == 1));
}

/// Whether this test binary was compiled as the private app's core.
const PRIVATE: bool = cfg!(feature = "private-link-previews");

fn cell_reads(proxy: &Proxy) -> usize {
    let seen = proxy
        .seen
        .lock()
        .map(|seen| seen.clone())
        .unwrap_or_default();
    seen.iter()
        .filter(|seen| seen.request.starts_with("GET /v1/cell "))
        .count()
}

#[tokio::test]
async fn profile_and_exact_home_gate_link_previews() -> std::io::Result<()> {
    // A custom cell that offers previews and withholds media.
    let cell = Cell::start_with(&[("FLARE_LINK_PREVIEWS", "on")]).await;
    let proxy = Proxy::start(cell.port).await;
    let mut device = Device::new(&cell.addr);
    device.addr.base.clone_from(&proxy.base);
    let (core, _) = device.open();
    // No account, no origin work.
    assert!(!core.link_previews_fresh().await);
    create_account(&core, "Ana").await;
    let info = core.server_info().await;
    assert_eq!(info.link_previews(), PRIVATE);
    assert!(!info.media());
    let reads = cell_reads(&proxy);
    assert_eq!(core.link_previews_fresh().await, PRIVATE);
    // The storefront build asks nothing more than ordinary discovery.
    assert_eq!(cell_reads(&proxy), reads + usize::from(PRIVATE));
    // Either profile keeps the home's raw offer; only the private one shows it.
    let path = device.dir.path().join("cell-capabilities.json");
    let mut cached: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert_eq!(cached["link_previews"], true);
    drop(core);

    // Offline, the last offer may describe display but never authorizes work.
    device.addr.base = "http://127.0.0.1:0".to_owned();
    let (offline, _) = device.open();
    assert!(matches!(
        offline.account().await,
        AccountState::Ready { .. }
    ));
    assert_eq!(offline.server_info().await.link_previews(), PRIVATE);
    assert!(!offline.link_previews_fresh().await);
    drop(offline);

    // A cache written before the field existed reads as off.
    if let Some(fields) = cached.as_object_mut() {
        fields.remove("link_previews");
    }
    std::fs::write(&path, cached.to_string())?;
    let (old, _) = device.open();
    assert!(!old.server_info().await.link_previews());
    drop(old);

    // A different home, even one routed to the offering cell, inherits nothing.
    cached["link_previews"] = true.into();
    std::fs::write(&path, cached.to_string())?;
    let mut other = Device::new(&cell.addr);
    other.addr.base.clone_from(&proxy.base);
    other.addr.host = "other.test".to_owned();
    std::fs::write(
        other.dir.path().join("cell-capabilities.json"),
        cached.to_string(),
    )?;
    let (other, _) = other.open();
    assert!(!other.server_info().await.link_previews());
    assert!(!other.link_previews_fresh().await);
    drop(other);

    // A home that does not offer them refuses, media or not.
    let plain = Cell::start_with(&[("FLARE_MEDIA", "on")]).await;
    let device = Device::new(&plain.addr);
    let (core, _) = device.open();
    create_account(&core, "Bo").await;
    let info = core.server_info().await;
    assert!(info.media() && !info.link_previews());
    assert!(!core.link_previews_fresh().await);
    Ok(())
}

fn host(info: &ServerInfo) -> &str {
    match info {
        ServerInfo::Known { cell, .. } | ServerInfo::Unreached { cell, .. } => cell,
    }
}

#[tokio::test]
async fn an_account_erased_during_the_check_gets_no_preview_answer() {
    let cell = Cell::start_with(&[("FLARE_LINK_PREVIEWS", "on")]).await;
    let proxy = Proxy::start(cell.port).await;
    let mut device = Device::new(&cell.addr);
    device.addr.base.clone_from(&proxy.base);
    let (core, _) = device.open();
    create_account(&core, "Ana").await;
    assert_eq!(core.link_previews_fresh().await, PRIVATE);
    let home = core.cached_server_info();

    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    proxy.fault(
        "GET /v1/cell ",
        BlobFault::Hold {
            arrived: Arc::clone(&arrived),
            release: Arc::clone(&release),
        },
    );
    let check = tokio::spawn({
        let core = core.clone();
        async move { core.link_previews_fresh().await }
    });
    if PRIVATE {
        arrived.notified().await;
    }
    // The same cell address, a different (no) account.
    assert_eq!(core.erase_device().await, EraseDevice::Done);
    assert_eq!(core.account().await, AccountState::None);
    release.notify_one();
    assert!(!check.await.unwrap_or(true));
    assert_eq!(host(&core.cached_server_info()), host(&home));
}

#[tokio::test]
async fn a_preview_only_change_wakes_no_capability_work() -> std::io::Result<()> {
    let cell = Cell::start_with(&[("FLARE_LINK_PREVIEWS", "on")]).await;
    let device = Device::new(&cell.addr);
    let (first, _) = device.open();
    first.server_info().await;
    drop(first);
    // The last answer had previews off; the cell now offers them.
    let path = device.dir.path().join("cell-capabilities.json");
    let mut cached: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    cached["link_previews"] = false.into();
    std::fs::write(&path, cached.to_string())?;

    let (core, events) = device.open();
    let before = core.cached_server_info();
    if let Ok(mut events) = events.lock() {
        events.clear();
    }
    assert_eq!(core.server_info().await.link_previews(), PRIVATE);
    let told = events.lock().map_or(usize::MAX, |events| {
        events
            .iter()
            .filter(|event| **event == Event::ServerInfoChanged)
            .count()
    });
    // Baseline: nothing visible changed, so nothing is said; private: the
    // views alone hear of it.
    assert_eq!(told, usize::from(PRIVATE));
    assert_eq!(core.cached_server_info() != before, PRIVATE);
    let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert_eq!(raw["link_previews"], true);
    Ok(())
}
