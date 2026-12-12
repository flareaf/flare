//! This cell, as it describes itself and its server: its host, key,
//! directory, peers, and whether it offers media, calls, agents and
//! link previews (ARCHITECTURE.md D9, D13, §7, §9; roadmap decision 30;
//! docs/guidelines/release.md R7).

use axum::Json;
use axum::extract::State;
use serde::Serialize;
use utoipa::ToSchema;

use super::TAG;
use crate::auth::tokens::b64;
use crate::state::AppState;

/// A cell, as it describes itself and its server.
#[derive(Serialize, ToSchema)]
pub struct Cell {
    /// This cell's host: the part after `@` in every address it is home to.
    #[schema(example = "eu1.flareaf.com")]
    pub host: String,
    /// The server it belongs to: one namespace of handles and one key log.
    #[schema(example = "flareaf.com")]
    pub server: String,
    /// Base64url Ed25519 public key this cell signs with.
    pub public_key: String,
    /// The cell that writes the server's handles, key log and record of
    /// homes. The others ask it.
    pub directory: String,
    /// Every cell of the server, this one included.
    pub cells: Vec<Peer>,
    /// Whether this cell offers media: photos, video, files and voice notes.
    /// A client offers none of them when false or absent.
    #[schema(example = false)]
    pub media: bool,
    /// Whether this cell offers calls: true exactly when it has a TURN relay
    /// to give credentials for. A client offers none when false or absent.
    #[schema(example = false)]
    pub calls: bool,
    /// Whether this cell offers agents: pairing, renewal, and agents'
    /// tokens and signatures. A client offers no pairing when false or
    /// absent; revoking an agent works either way.
    #[schema(example = false)]
    pub agents: bool,
    /// Whether this cell lets a private build offer link previews. Policy
    /// only: the cell fetches no URL and learns none, and the flag confers
    /// neither media nor consent. A client offers none when false or absent,
    /// and a storefront build offers none either way.
    #[schema(example = false)]
    pub link_previews: bool,
    /// The largest attachment this cell accepts, in sealed bytes: the
    /// stored stream an upload reserves, not the file before sealing. A
    /// client refuses a larger file before staging it; when absent, it
    /// keeps its own limit.
    #[schema(example = 104_857_600)]
    pub max_attachment_bytes: u64,
}

/// Another cell of the same server.
#[derive(Serialize, ToSchema)]
pub struct Peer {
    pub host: String,
    /// Base64url Ed25519 public key.
    pub public_key: String,
}

/// This cell
///
/// The cell's own description and the list of its server's cells, and what
/// it offers: media, calls, agents and link previews. A client
/// reads it once at sign-up to learn which cell it is talking to; cells
/// read each other's to learn the keys they verify signatures with.
#[utoipa::path(
    get,
    path = "/v1/cell",
    tag = TAG,
    operation_id = "cell_describe",
    responses((status = 200, description = "This cell and its server.", body = Cell)),
    security(()),
    extensions(("x-flare" = json!({"transport": "https", "ring": 2, "status": "implied", "source": "ARCHITECTURE.md D13, §9"}))),
)]
pub async fn cell_describe(State(app): State<AppState>) -> Json<Cell> {
    let host = app.config.cell_host.clone();
    let public_key = app.cell_key.public_key_b64();
    let own = Peer {
        host: host.clone(),
        public_key: public_key.clone(),
    };
    let peers = app.peers.iter().map(|peer| Peer {
        host: peer.host.clone(),
        public_key: b64(&peer.public_key),
    });
    Json(Cell {
        host,
        server: app.config.server.clone(),
        public_key,
        directory: app.config.directory.clone(),
        cells: std::iter::once(own).chain(peers).collect(),
        media: app.config.media,
        calls: app.config.turn.is_some(),
        agents: app.config.agents,
        link_previews: app.config.link_previews,
        max_attachment_bytes: app.config.max_blob_bytes,
    })
}
