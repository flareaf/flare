//! The rate-limit classes and what each allows (ARCHITECTURE.md §6, §7;
//! docs/guidelines/delivery.md D4, D14): what `ratelimit` counts, by class.

/// What is limited. Each class has its own buckets, one per key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Class {
    /// Accounts made, by network.
    AccountCreate,
    /// Nonces asked for, by network.
    ChallengeCreate,
    /// Devices added, by account.
    DeviceAdd,
    /// Devices added, by network: before the signature is verified.
    DeviceAddNetwork,
    /// Signed requests, by device.
    DeviceRequests,
    /// Claims, by contact token.
    ContactToken,
    /// Requests to connect, by account.
    ConnectRequest,
    /// Link windows opened, by network.
    LinkWindowOpen,
    /// Pairings opened, by network.
    PairingOpen,
    /// Messages sent, by group.
    GroupSend,
    /// Commits, by group.
    GroupCommit,
    /// Groups opened, by account.
    GroupCreate,
    /// Bytes sent and committed, in KiB, by group.
    GroupBytes,
    /// Handles taken and freed, by account.
    HandleChange,
    /// Requests to connect, by network.
    ConnectRequestNetwork,
    /// Handle lookups, log heads, the monitor and the unsigned upload
    /// calls, by network.
    PublicRead,
    /// Pairing codes tried that found nothing, by account.
    PairingFind,
    /// Bytes of the uploads a group starts, in MiB, by its owner.
    BlobBytes,
    /// Pieces of an upload, by its owner.
    UploadPiece,
    /// Bytes of blobs read, in KiB, by network.
    BlobReadBytes,
    /// Bytes of the uploads started from a network, in MiB, by network.
    BlobBytesNetwork,
    /// Batches of nonces a peer cell asks for, by peer
    /// (docs/guidelines/cells.md C5).
    PeerNonces,
    /// Messages an agent sends, uploads it starts and blobs it reads, at
    /// the rate its own row gives it.
    AgentSend { per_minute: u32 },
    /// Requests this cell forwards to a peer, by the client's network
    /// (docs/guidelines/cells.md C7).
    Forward,
    /// Pairing codes looked up through a peer, by the forwarding cell: one
    /// budget for all its people (docs/guidelines/cells.md C7).
    CellPairingFind,
    /// Requests to connect a peer forwards, by the forwarding cell
    /// (docs/guidelines/cells.md C7).
    CellConnectRequest,
    /// Hand-offs and homes a peer cell posts, by peer
    /// (docs/guidelines/cells.md C11).
    PeerHandoff,
    /// Leaves of the key log, by network, one token per 64 a page holds:
    /// every client polls them, so a carrier's NAT shares this.
    KeyLogLeaves,
    /// Relay credentials minted, by account.
    TurnMint,
    /// Push registrations, by device: a UnifiedPush target's name is
    /// resolved at each one.
    PushRegister,
    /// Engagement invites opened, by account.
    EngagementCreate,
    /// Fetches, declines and joins, by engagement selector.
    EngagementBearer,
}

/// How many classes there are: `Class::index` is below it.
pub(super) const CLASSES: usize = 32;

/// Each class's burst and the tokens it gets back in an hour. `AgentSend`
/// is absent: its rate comes with the check.
pub const TABLE: &[(Class, u32, u32)] = &[
    // Ten at once and one a minute: everyone behind one carrier's NAT
    // shares a network.
    (Class::AccountCreate, 10, 60),
    // Every signed request spends a nonce: five devices' bursts at once,
    // and ten a second after that.
    (Class::ChallengeCreate, 600, 36_000),
    (Class::DeviceAdd, 5, 6),
    // Linking and restoring, a household at a time: what a link window
    // allows.
    (Class::DeviceAddNetwork, 20, 60),
    (Class::DeviceRequests, 120, 7200),
    (Class::ContactToken, 30, 1800),
    (Class::ConnectRequest, 20, 20),
    (Class::LinkWindowOpen, 20, 60),
    (Class::PairingOpen, 20, 60),
    (Class::GroupSend, 120, 7200),
    // A commit adds, removes or updates keys: far rarer than a message, and
    // each one is queued for every member.
    (Class::GroupCommit, 20, 120),
    // A chat is opened once and kept while someone is in it.
    (Class::GroupCreate, 20, 60),
    // What a group's sends and commits write into every member mailbox:
    // two hours of it to fill an offline device's 64 MiB, and what it
    // pushes out then is messages (D19).
    (Class::GroupBytes, 16_384, 32_768),
    // Each take or free of a handle is a leaf the log keeps for ever (K7):
    // a handle is chosen once and changed rarely.
    (Class::HandleChange, 3, 1),
    // Sybil accounts share a network: what all of them may ask strangers
    // together (D10).
    (Class::ConnectRequestNetwork, 60, 120),
    // Lookups and heads, unsigned: every client behind one carrier's NAT
    // checks the log.
    (Class::PublicRead, 600, 36_000),
    // Only a code that finds nothing is counted: one account cannot walk a
    // cell's 1000 codes inside a pairing's ten minutes.
    (Class::PairingFind, 10, 60),
    // What a group may start uploading: the declared lengths, 1 GiB at
    // once and 1 GiB an hour.
    (Class::BlobBytes, 1024, 1024),
    // Pieces of one owner's uploads: a client sends large pieces.
    (Class::UploadPiece, 120, 7200),
    // What one network may read, in KiB: 1 GiB at once and 10 GiB an hour.
    (Class::BlobReadBytes, 1 << 20, 10 << 20),
    // What one network may start uploading, its groups and accounts
    // together: 4 GiB at once and 2 GiB an hour. A relayed blob is held up
    // to 30 days, so the hourly refill is what bounds a network's month:
    // a household's day of 100 MB attachments fits.
    (Class::BlobBytesNetwork, 4096, 2048),
    // Each batch is 64 nonces, so a busy peer asks a few times a minute;
    // a replayed request only gives that peer more of its own.
    (Class::PeerNonces, 60, 3600),
    // Every forward costs a peer cell work: a person's normal traffic, as
    // the nonces every signed request spends.
    (Class::Forward, 600, 36_000),
    // A guard on the code space against a peer that states a new account
    // and network each time, sized for a cell of people who pair rarely.
    (Class::CellPairingFind, 50, 300),
    // A guard on the mailboxes' held requests against such a peer, sized
    // for a cell of people who ask a few a day.
    (Class::CellConnectRequest, 600, 6000),
    // A peer's outbox has 16 hand-offs in flight at once, each answered in
    // a round trip: some hundreds a second at the most. Ten times that,
    // so only a peer gone wrong meets it.
    (Class::PeerHandoff, 20_000, 3_600_000),
    // Every client takes the new leaves every 10 minutes, one token for
    // the tail: a carrier's NAT full of them, and a full page costs 16.
    (Class::KeyLogLeaves, 600, 36_000),
    // A call needs one per device; each is an hour of relayed traffic the
    // operator pays for, however many bytes (D14).
    (Class::TurnMint, 20, 60),
    // A device registers when its provider gives it a new token: rarely.
    (Class::PushRegister, 10, 10),
    // An engagement is a request the sponsor confirmed: 20 at once, then
    // about 100 a day.
    (Class::EngagementCreate, 20, 4),
    // As a contact token's claims: a link is opened a few times, by one
    // person, on a device or two.
    (Class::EngagementBearer, 30, 1800),
];

/// The burst `TABLE` gives `class`: 0 for a class it leaves out.
pub fn burst(class: Class) -> u32 {
    let row = TABLE.iter().find(|(listed, _, _)| *listed == class);
    row.map_or(0, |(_, burst, _)| *burst)
}

impl Class {
    /// Where the class's buckets are. An agent's rate is not part of it:
    /// an agent whose rate changes keeps its bucket.
    pub(super) fn index(self) -> usize {
        match self {
            Class::AccountCreate => 0,
            Class::ChallengeCreate => 1,
            Class::DeviceAdd => 2,
            Class::DeviceRequests => 3,
            Class::ContactToken => 4,
            Class::ConnectRequest => 5,
            Class::LinkWindowOpen => 6,
            Class::PairingOpen => 7,
            Class::GroupSend => 8,
            Class::GroupCommit => 9,
            Class::DeviceAddNetwork => 10,
            Class::GroupCreate => 11,
            Class::GroupBytes => 12,
            Class::HandleChange => 13,
            Class::ConnectRequestNetwork => 14,
            Class::PublicRead => 15,
            Class::PairingFind => 16,
            Class::BlobBytes => 17,
            Class::UploadPiece => 18,
            Class::BlobReadBytes => 19,
            Class::BlobBytesNetwork => 20,
            Class::AgentSend { .. } => 21,
            Class::PeerNonces => 22,
            Class::Forward => 23,
            Class::CellPairingFind => 24,
            Class::CellConnectRequest => 25,
            Class::PeerHandoff => 26,
            Class::KeyLogLeaves => 27,
            Class::TurnMint => 28,
            Class::PushRegister => 29,
            Class::EngagementCreate => 30,
            Class::EngagementBearer => 31,
        }
    }
}
