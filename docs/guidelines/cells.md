# Cells (C)

How the cells of one server, one or several, name what they hold, decide what
is their own, and forward and hand off to each other.

**C1. Every identifier is an address.** Every id the API carries is
`local@host`, where the host is the cell that is its home.
`server/src/address.rs` is the only code that parses or prints one: no other
module splits an id on `@` or builds one from its parts. Source:
ARCHITECTURE.md D13.

**C2. A cell answers for its own addresses.** A cell is the home of an address
when the host equals its `FLARE_CELL_HOST`, and only then does it look the
address up in its own storage. An address with another host belongs to another
cell. Source: ARCHITECTURE.md D14.

**C3. A new id is random and says nothing.** The local part of a new id is 16
bytes from the operating system's random source, written as 26 characters of
lowercase base32. It holds no time, no counter and no type, so an id reveals
nothing about what it names or when it was made. Source: ARCHITECTURE.md D13,
§7.

**C4. A database belongs to one key.** A cell is its database and its signing
key together. The key file is its owner's alone: the program makes it with
mode 0600 and refuses one its group or anyone else can read. It makes the
database file the same way. The database records the public half of the key
at its first start, and beside a missing key or another cell's key the program
does not start: with a different key the cell would be a different cell.
The directory's VRF key is kept the same way: its file is `FLARE_VRF_KEY`,
the database records its public half at the first start, and beside a
missing or another VRF key the directory does not start
(docs/guidelines/keys.md K5). Source: ARCHITECTURE.md D14, D16.

**C5. A cell trusts a statement only from a peer it lists.** A statement from
another cell is accepted only behind a `cellSignature` by a key in this cell's
peers file, made for this cell's host over a nonce this cell gave, and over
`flare-statement-digest`, the digest of every header the request states
(`auth::signature::statement_digest`, which the signer and the verifier
share); a header changed on the way is a signature refused. A cell asks a
peer for nonces with `POST /v1/cells/nonces`, signed with no nonce: the batch
is bound to the asking cell's key and charged to its own `PeerNonces`
bucket, so nobody else can spend or exhaust what it needs. It keeps every
nonce a batch or an answer brings until 240 seconds after the request that
brought it was sent. A peer that refuses this cell's signature, twice or on
a streamed body once, is this cell's 503, never the peer's 403. Cell traffic
is HTTPS to the peer's own TLS endpoint, never through a third party, on a
pool of HTTP/1.1 connections of its own; a peer's answer is read whole only
up to a cap. The peers file is the only source of peer keys: a key dropped
from it is refused from the next start. It must list this cell with its key
and number, mark exactly one cell `"directory": true`, name no key twice,
and give no `http` url but to this machine; a cell whose file breaks any of
these does not start. Source: ARCHITECTURE.md §7, §9; decisions 31, 32.

**C6. Handles, the key log and homes have one writer, the directory cell.**
It is the cell the peers file marks as the directory (a `FLARE_DIRECTORY`
that names another stops the cell), or on a server of one cell the cell
itself. The others ask it and fail closed while it is away. The directory
records a home only for the cell that signs for it, and a cell that is not
the directory and holds handles, key-log leaves or a VRF key does not
start. Source: ARCHITECTURE.md D14, §9; decision 36.

**C7. A cell forwards what it can vouch for, and says no more than the home
needs.** A forward is charged to the client's network (`Forward`) before
anything is read or sent, and its body is capped by its route (a message at
`FLARE_MAX_MESSAGE_BYTES`, a commit at `FLARE_MAX_HANDSHAKE_BYTES`, others at
the body limit), 413 past it. Each row of `ROUTES` says whether it states a
device: only a blob read by signature, a pairing answer and a link offer do,
and the statement names the device, never its account; a handle write, to
the directory, names the account too. Everywhere else the signature is not
read and not passed on, so a group's home never learns which device sent into
it (D9). Where the home cannot see the account, the forwarding cell charges
the operation's own per-account and per-network classes before it forwards (a
pairing lookup: `PairingFind`), and the home charges one bucket per
forwarding cell, sized for a cell of people, for what guards a secret space
or a mailbox (`CellPairingFind`, `CellConnectRequest`). A per-account limit
on the home of a stated device is keyed `"{by}/{device_id}"`. It passes a
bearer through for the target to judge, and
never forwards a forwarded request. Source: ARCHITECTURE.md §7, §9; decision
33.

**C8. A statement is taken only from a verified peer, and only where a cell
forwards.** `Flare-Forwarded-By`, `Flare-Authenticated`, `Flare-Network` and
`Flare-Request-Id` are removed from a client's request. From a peer they are
accepted only on a route a cell forwards to this one, and a statement about a
device is accepted only for a device homed on the signer, on a route whose
row states one, and with its account only on a handle write. Source:
ARCHITECTURE.md §9.

**C9. Items for another cell enter the outbox in the transaction that
accepts them.** So do the notices a member's cell owes a group's home: an
agent revoked, a device that left; and those a home owes a member's cell:
a member removed, a group deleted. No row is written for a host that is
not in the peers file. Source: ARCHITECTURE.md §5, §9.

**C10. One group's rows for a peer are delivered in order.** Each peer has
a task of its own, so no peer waits on another, and it has the first rows
of up to 16 groups in flight at once, the groups it served longest ago
first, so no group waits on another's. That bounds what one peer takes:
16 rows a round trip in all, about 180 a second at 90 ms, and one row a
round trip for any one group. A row is deleted only after the peer
answered 202, and one carrying a welcome only once the receipt is read:
its references the receipt does not name leave the group. It is also
deleted by the sweeper when it has waited as long as a mailbox item may,
unless it is a membership notice (`left`, `agent_revoked`): a notice waits
until it is delivered or set aside, or its peer leaves the peers file, so
a member's cell never keeps a removed member live;
when it is the first of its group's rows and has been refused for an hour
with one of `cell_handoff`'s own refusals (413, 422), or with a receipt
that could not be read, which sets a welcome's references as left too;
when its peer is no longer in the peers file, at once, and at start, when
that peer's members of this cell's groups leave them; and to keep the
outbox within a mailbox's caps (D19): 64 MiB per peer and group, and
`FLARE_OUTBOX_MAX_BYTES` (1 GiB unless set) per peer, past which its
oldest messages go and never a commit, a welcome or a notice, counted on a
`handoff_dropped` line. Source: ARCHITECTURE.md §5; decision 32.

**C11. A hand-off is applied once per `Idempotency-Key`, and only within
what the signer holds.** Items, and a `left` from the home, only for groups
homed on the cell that signed; items only to mailboxes a welcome of that
group reached. `agent_revoked`, and a `left` from a member's cell, only for
groups homed here and only to member rows of the cell that signed. A
hand-off carries one item, and each list of references what a commit could
make: at most 1000, none twice, none over 300 bytes; else 422. A peer's
hand-offs and homes share a rate, `PeerHandoff`. A receipt is taken only
for devices homed on the peer, and a statement about an agent only for a
reference whose reported device is that agent. Source: ARCHITECTURE.md §9.
