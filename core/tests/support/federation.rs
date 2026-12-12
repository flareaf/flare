//! A bootstrap cell and a different account home on one server, with real
//! signed forwarding and distinguishable discovery capabilities
//! (docs/guidelines/cells.md C4–C8; docs/guidelines/keys.md K8).

use std::fs::OpenOptions;
use std::io::Write;
use std::net::TcpListener;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::SigningKey;
use rand::rngs::OsRng;
use serde_json::json;

use super::{CELL_START, Cell};

pub struct CellPair {
    /// The directory and intended account home: media on, calls off.
    pub home: Cell,
    /// The other cell where the new device opens its window: media off, calls on.
    pub other: Cell,
    _dir: tempfile::TempDir,
}

impl CellPair {
    pub async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let peers = dir.path().join("peers.json");
        let keys = [dir.path().join("home.key"), dir.path().join("other.key")];
        let public = keys.each_ref().map(|path| write_cell_key(path));
        let _start = CELL_START.lock().await;
        // Both slots are held while generating the roster; the second stays
        // reserved throughout the first child's startup.
        let listeners = [(); 2].map(|()| TcpListener::bind("127.0.0.1:0").unwrap());
        let sockets = listeners
            .each_ref()
            .map(|listener| listener.local_addr().unwrap());
        let hosts = sockets.map(|socket| format!("localhost:{}", socket.port()));
        let urls = sockets.map(|socket| format!("http://{socket}"));
        let entries = [0, 1].map(|i| {
            json!({
                "host": hosts[i],
                "public_key": public[i],
                "number": i,
                "url": urls[i],
                "directory": i == 0,
            })
        });
        std::fs::write(&peers, serde_json::to_vec(&entries).unwrap()).unwrap();
        let [home, other] = listeners;
        let common = [
            ("FLARE_SERVER", "test.server"),
            ("FLARE_PEERS", peers.to_str().unwrap()),
            ("FLARE_DIRECTORY", hosts[0].as_str()),
            ("FLARE_APNS_KEY", ""),
            ("FLARE_APNS_KEY_ID", ""),
            ("FLARE_APNS_TEAM_ID", ""),
            ("FLARE_APNS_TOPIC", ""),
            ("FLARE_FCM_SERVICE_ACCOUNT", ""),
        ];
        let vrf = [dir.path().join("home.vrf"), dir.path().join("other.vrf")];
        let home = Cell::start_reserved(
            home,
            &[
                common.as_slice(),
                &[
                    ("FLARE_CELL_KEY", keys[0].to_str().unwrap()),
                    ("FLARE_VRF_KEY", vrf[0].to_str().unwrap()),
                    ("FLARE_CELL_NUMBER", "0"),
                    ("FLARE_MEDIA", "on"),
                    ("FLARE_TURN_KEY_ID", ""),
                    ("FLARE_TURN_API_TOKEN", ""),
                ],
            ]
            .concat(),
        )
        .await;
        let other = Cell::start_reserved(
            other,
            &[
                common.as_slice(),
                &[
                    ("FLARE_CELL_KEY", keys[1].to_str().unwrap()),
                    ("FLARE_VRF_KEY", vrf[1].to_str().unwrap()),
                    ("FLARE_CELL_NUMBER", "1"),
                    ("FLARE_MEDIA", "off"),
                    // Discovery uses this setting. Even an accidental relay
                    // credential request stays on loopback.
                    ("FLARE_TURN_KEY_ID", "fixture-key"),
                    ("FLARE_TURN_API_TOKEN", "fixture-token"),
                    ("FLARE_TURN_URL", &urls[1]),
                ],
            ]
            .concat(),
        )
        .await;
        Self {
            home,
            other,
            _dir: dir,
        }
    }

    pub fn ports(&self) -> [u16; 2] {
        [self.home.port, self.other.port]
    }
}

fn write_cell_key(path: &Path) -> String {
    let key = SigningKey::generate(&mut OsRng);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(key.as_bytes())
        .unwrap();
    URL_SAFE_NO_PAD.encode(key.verifying_key().to_bytes())
}
