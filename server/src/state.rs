//! Shared application state (docs/threesix-lineage.md "Kept as is";
//! ARCHITECTURE.md §5): the one value every handler receives, built once by
//! `AppState::open`. The clock and the stop signal are `clock.rs`.

use std::collections::HashMap;
use std::fmt;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Arc;

use tokio::sync::Notify;

use crate::blobs::{self, BlobBackend};
use crate::cell_key::CellKey;
use crate::cells::directory::is_directory;
use crate::cells::handoff::MAX_ITEM_BYTES;
use crate::cells::peers::{PeerClient, Peers};
use crate::config::{Config, ConfigError};
use crate::delivery_metrics::DeliveryMetrics;
use crate::keylog::vrf_key::{self, VrfKey};
use crate::push::Pusher;
use crate::ratelimit::Limiter;
use crate::store::{SqliteStore, Store, StoreError};
use crate::turn::Turn;
use crate::waiters::{Places, Waiters};

mod clock;

pub(crate) use clock::ClockSample;
pub use clock::{Clock, Closing};

/// What every handler shares. Each part is built in `open`, so the binary
/// and the tests start a cell the same way.
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub clock: Clock,
    pub cell_key: Arc<CellKey>,
    /// The directory's VRF key (docs/guidelines/keys.md K5): none on any
    /// other cell.
    pub vrf: Option<Arc<VrfKey>>,
    pub store: Arc<dyn Store>,
    /// Followed mailbox streams, parked by mailbox id.
    pub streams: Waiters<i64>,
    /// Mailbox drains (`follow=false`), parked by mailbox id only to count
    /// them: nothing wakes a drain.
    pub drains: Waiters<i64>,
    /// Mailbox response bodies that are alive, by mailbox id: a body
    /// outlives its stream while its connection still holds it.
    pub bodies: Places<i64>,
    /// Requests waiting on a link window, parked by its id.
    pub windows: Waiters<String>,
    /// Requests waiting on a pairing, parked by its id.
    pub pairings: Waiters<String>,
    /// Uploads a piece is being written to, by upload id: one place each.
    pub upload_locks: Places<String>,
    /// Reads waiting on an upload's next piece, parked by blob id.
    pub blob_pieces: Waiters<String>,
    /// Blob requests held open, by network: pieces being written and reads
    /// whose body has not ended (docs/guidelines/delivery.md D12).
    pub blob_requests: Places<String>,
    pub closing: Closing,
    /// Shared outbound client; S3 uses its own HTTP/1.1-only pool.
    pub http: reqwest::Client,
    /// Where blobs' bytes are kept (docs/guidelines/delivery.md D11).
    pub blobs: Arc<dyn BlobBackend>,
    /// The monitor's last look at `blobs` (docs/guidelines/observability.md
    /// O5).
    pub blob_probe: Arc<blobs::probe::BlobProbe>,
    /// Every rate limit's buckets (ARCHITECTURE.md §6, §7).
    pub limiter: Arc<Limiter>,
    pub(crate) delivery_metrics: Option<Arc<DeliveryMetrics>>,
    /// The server's other cells, from `FLARE_PEERS` (docs/guidelines/cells.md
    /// C5).
    pub peers: Arc<Peers>,
    /// The one client that calls them.
    pub peer_client: Arc<PeerClient>,
    /// Wakes each peer's outbox task, by host: something was put in the
    /// outbox (docs/guidelines/cells.md C9).
    pub outbox_kick: Arc<HashMap<String, Notify>>,
    /// The cell's sender of wakes (docs/guidelines/push.md).
    pub push: Arc<Pusher>,
    /// The cell's minter of relay credentials (docs/guidelines/delivery.md
    /// D14).
    pub turn: Arc<Turn>,
}

impl AppState {
    pub fn open(mut config: Config, clock: Clock) -> Result<AppState, StartError> {
        // Everything that needs neither the key nor the database is opened
        // first: a provider refused here leaves no database made and none
        // migrated, so the image before this one can still open it.
        let client = || {
            reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(10))
                .timeout(std::time::Duration::from_secs(30))
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .user_agent("flare-server")
        };
        let http = client().build().map_err(io::Error::other)?;
        let push = Arc::new(Pusher::open(&config.push, http.clone())?);
        let turn = Arc::new(Turn::new(http.clone(), config.turn.clone()));
        let blobs = blobs::open(&config)?;
        // Then, on a first start, the key is made before the database, so
        // a key that cannot be written leaves no database behind.
        if !config.db.exists() {
            load_key(&config)?;
            create_private(&config)?;
        }
        // After that, a key is never made beside a database that has had
        // one. A restore that brings the database back without its key
        // stops here: with a new key the cell would be a different cell.
        let key_exists = config.cell_key.exists();
        let store = SqliteStore::open(&config.db)?;
        let files = || (config.db.clone(), config.cell_key.clone());
        if !store.was_new() && !key_exists {
            let (db, key) = files();
            return Err(ConfigError::MissingCellKey { db, key }.into());
        }
        let cell_key = load_key(&config)?;
        // And a restore that brings it back beside another cell's key stops
        // here: the database remembers the key it was first served with.
        if !store.pin_cell_key(cell_key.verifying_key().as_bytes())? {
            let (db, key) = files();
            return Err(ConfigError::WrongCellKey { db, key }.into());
        }
        let peers = Arc::new(Peers::load(&config, cell_key.verifying_key().as_bytes())?);
        if let Some(directory) = peers.directory() {
            config.directory = directory.to_owned();
        }
        let cell_public = cell_key.verifying_key().to_bytes();
        let vrf = vrf_key::open(&config, &store, is_directory(&config), &cell_public)?;
        directory_rows(&config, &peers, &store, vrf.as_deref(), &clock)?;
        outbox_rows(&config, &peers, &store, clock.unix())?;
        let hosts = peers.hosts().map(str::to_owned);
        let store = store.with_outbox(hosts.collect(), config.outbox_max_bytes);
        let kicks = peers.hosts().map(|host| (host.to_owned(), Notify::new()));
        let kicks = kicks.collect();
        let delivery_metrics = config
            .metrics_dir
            .as_ref()
            .map(|_| Arc::new(DeliveryMetrics::new(clock.clone())));
        let cell_key = Arc::new(cell_key);
        // The cells' own pool: HTTP/1.1 only, so one slow relayed body
        // holds one connection and never the window of every other request
        // to that peer. `http` keeps HTTP/2 for push.
        let cells_http = client().http1_only().build();
        let cells_http = cells_http.map_err(io::Error::other)?;
        let peer_client = Arc::new(PeerClient::new(
            cells_http,
            Arc::clone(&cell_key),
            Arc::clone(&peers),
            clock.clone(),
            config.cell_host.clone(),
        ));
        Ok(AppState {
            config: Arc::new(config),
            clock,
            cell_key,
            vrf,
            store: Arc::new(store.with_delivery_metrics(delivery_metrics.clone())),
            streams: Waiters::new(),
            drains: Waiters::new(),
            bodies: Places::default(),
            windows: Waiters::new(),
            pairings: Waiters::new(),
            upload_locks: Places::default(),
            blob_pieces: Waiters::new(),
            blob_requests: Places::default(),
            closing: Closing::new(),
            http,
            push,
            turn,
            blobs,
            blob_probe: Arc::default(),
            limiter: Arc::new(Limiter::new()),
            delivery_metrics,
            peers,
            peer_client,
            outbox_kick: Arc::new(kicks),
        })
    }
}

/// The directory is this cell or a peer. The directory gives the accounts
/// made before homes were kept their home, this cell, and starts its key
/// log when it has none; any other cell must hold none of what only a
/// directory writes, or it was one (C6).
fn directory_rows(
    config: &Config,
    peers: &Peers,
    store: &SqliteStore,
    vrf: Option<&VrfKey>,
    clock: &Clock,
) -> Result<(), StartError> {
    let invalid = |reason| ConfigError::Invalid {
        name: "FLARE_DIRECTORY",
        reason,
    };
    if let Some(vrf) = vrf {
        store.homes_adopt(&config.cell_host)?;
        let (accounts, handles) = store.key_log_adopt(vrf, clock.unix())?;
        let count = accounts + handles;
        if count != 0 {
            tracing::info!(code = "key_log_adopted", count, "key log");
        }
        return Ok(());
    }
    if peers.get(&config.directory).is_none() {
        return Err(invalid("names neither this cell nor a cell in FLARE_PEERS").into());
    }
    if store.holds_directory_rows()? {
        return Err(invalid(
            "this cell holds handles, key-log leaves or a VRF key: it was the directory",
        )
        .into());
    }
    Ok(())
}

/// What a server of several cells needs of the outbox at start
/// (docs/guidelines/cells.md C10): every item fits one hand-off; the rows
/// for a host no longer in the peers file, which nothing could ever
/// deliver, are set aside and logged once, and its members of this cell's
/// groups leave them.
fn outbox_rows(
    config: &Config,
    peers: &Peers,
    store: &SqliteStore,
    now: i64,
) -> Result<(), StartError> {
    if !peers.is_empty() && config.max_handshake_bytes > MAX_ITEM_BYTES {
        return Err(ConfigError::Invalid {
            name: "FLARE_MAX_HANDSHAKE_BYTES",
            reason: "must be at most 1572096 on a server with several cells",
        }
        .into());
    }
    let keep: Vec<&str> = peers.hosts().collect();
    for (host, count) in store.outbox_set_aside(&keep, now)? {
        let cell = host.as_str();
        tracing::warn!(code = "handoff_set_aside", cell, count, "outbox");
    }
    Ok(())
}

/// The cell's key, read or made. An I/O error names no file, so this one
/// names the setting.
fn load_key(config: &Config) -> io::Result<CellKey> {
    CellKey::load_or_create(&config.cell_key)
        .map_err(|error| io::Error::new(error.kind(), format!("FLARE_CELL_KEY: {error}")))
}

/// Makes the database file, for its owner alone: SQLite would make it with
/// the process's default mode, and gives the files it keeps beside it the
/// mode of this one. The error names the setting, as the key's does.
fn create_private(config: &Config) -> io::Result<()> {
    let made = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&config.db);
    made.map(drop)
        .map_err(|error| io::Error::new(error.kind(), format!("FLARE_DB: {error}")))
}

/// Why the program could not start.
#[derive(Debug)]
pub enum StartError {
    Config(ConfigError),
    Io(io::Error),
    Store(StoreError),
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StartError::Config(error) => error.fmt(f),
            StartError::Io(error) => error.fmt(f),
            StartError::Store(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for StartError {}

impl From<ConfigError> for StartError {
    fn from(error: ConfigError) -> StartError {
        StartError::Config(error)
    }
}

impl From<io::Error> for StartError {
    fn from(error: io::Error) -> StartError {
        StartError::Io(error)
    }
}

impl From<StoreError> for StartError {
    fn from(error: StoreError) -> StartError {
        StartError::Store(error)
    }
}
