# Delivery (D)

How ciphertext waits for a device and leaves the server. These numbers are
this file's own: a header cites them as `docs/guidelines/delivery.md D1`, and
ARCHITECTURE.md's decisions keep their numbers under its name.

**D1. An item and its sequence number are written in one transaction.** Each
mailbox counts its own items from 1, with no gap and no number used twice,
also after items are deleted. `enqueue_tx` in `server/src/store/mailbox.rs`
takes the number and writes the item inside the caller's transaction, and
nothing else inserts an item or moves the counter. Source: ARCHITECTURE.md
§5; ThreeSix G1.

**D2. Acknowledged means deleted.** When a device says it has stored
everything through a sequence number, the server deletes those items. It
keeps nothing it has delivered. Source: ARCHITECTURE.md §5; ThreeSix G2.

**D3. Ciphertext nobody collects is deleted after 30 days.** The sweeper, one
loop in the server process, deletes mailbox items older than
`FLARE_MAILBOX_TTL_DAYS`. Every other thing that expires is a job in that
same loop: no area runs its own. Source: ARCHITECTURE.md §5.

**D4. The server never parses, logs or inspects ciphertext.** An item's kind
and group are what its sender stated; its bytes are opaque. A log line about
mailbox items carries a count or an error's text, never an item's bytes.
Source: ARCHITECTURE.md §1, §7.

**D5. A stream takes its wake-up before it reads.** A wake-up reaches only a
reader that has already asked for one, so in every turn a followed stream
takes its wake-up first and reads the table second: an item queued while it
reads wakes it, and none is missed. Whoever queues an item says so through
`service::mailbox::arrived`, after its transaction commits, and runs the two
as one piece through `service::mailbox::uninterrupted`: a sender that hangs
up must not leave an item queued and nobody told. Source: ARCHITECTURE.md
§5; ThreeSix G6.

**D6. `reset` means items were deleted before the reader had them, or
`since_seq` is not a place in this mailbox.** On connecting it is the first
line when items after `since_seq` were deleted (`since_seq + 1` is less than
the oldest number held, or than the next number when nothing is held), and
when the mailbox has not reached `since_seq` at all: a mailbox restored from
its copy counts from where the copy stopped, and a number kept from another
mailbox means nothing here; the stream then starts from the oldest item
held. In a read, it comes before the first item after a gap: a full
mailbox keeps commits and welcomes below the requests and messages it gave
up (D19), so a gap can lie between two items held. What came before it in
the same answer stands, and an answer may carry more than one. Source:
ARCHITECTURE.md §5, §8; ThreeSix G6.

**D7. An idle stream sends `ping` every 25 seconds.** A reader that hears
nothing for longer knows the connection is dead and opens another with the
last sequence number it has. Source: ARCHITECTURE.md §5; ThreeSix G6.

**D8. A send is queued in every member mailbox and recorded under its
idempotency key in one transaction.** `fan_out` in
`server/src/store/groups.rs` writes one item for each mailbox of the group
and the answer kept for a retry together, so a retry sees the whole fan-out
or none of it. A device that is a member under two references gets the item
once. Source: ARCHITECTURE.md §5; ThreeSix G1.

**D9. A send carries no sender.** The server checks the group's delivery
token and never a device: it learns that the group got a message, not who
sent it. Nothing on the path reads, stores or logs a device id, and the
sender's own mailbox gets the item like every other member's. An agent's
send is the one that names its sender to the server: its own token says
which agent, so the server can hold it to its groups and its rate
(`docs/guidelines/agents.md` A1). What it queues carries no sender either.
A send, commit, claim or upload forwarded from another cell carries no
device statement: the forwarding cell does not read its signature
(`docs/guidelines/cells.md` C7). Source: ARCHITECTURE.md §5, §7.

**D10. A request to connect has one size and no content, and a mailbox
keeps the newest hundred.** `sealed` is exactly `SEALED_REQUEST_BYTES`
(512) bytes the server never reads. The asker learns nothing a lookup does
not already tell it: the limits (by its account, then by its network, so
Sybil accounts share one budget), the size check and the answer (202) come
before anything that depends on the handle. A request beyond
`MAX_HELD_REQUESTS` (100) in a mailbox pushes out its oldest, so a flood of
strangers costs a device a hundred to open and the newest stay. Source:
ARCHITECTURE.md D4, §7.

**D11. A blob is opaque bytes, a size and the group it was sent to.** The
device encrypts a file in the format of `contracts/blob_stream.json` and
puts the blob's id, its key and a digest inside a message. The server never
stores a blob's key, name or type and never reads the format. A row holds
the id, the declared size, whether the upload has finished, when the blob
ends, how many devices are to read it and how many distinct member devices
read its last byte, and its owner: the group whose token started it, never
which member or agent uploaded it. While the blob is held, `blob_reads`
records device ids solely to count signed reads once per device (D13).
`Upload-Length` is a Padmé length, so a size says little more
than its bucket. The backend is given the bytes under the id and nothing
else. No log line holds an upload id, and none holds a blob id beside a
network. Source: ARCHITECTURE.md §1, §5, §7.

**D12. An upload id continues an upload; a blob id with its group's token
reads a blob.** Both are new ids (`docs/guidelines/cells.md` C3): 16
random bytes. The upload id is a secret only the uploader has, and an
unknown id and a malformed one are the same 404. Starting an upload takes
the group's current delivery token, or an agent token for the group, with
the group named in `Flare-Group` because the path names none. Reading a
blob takes the same, or the signature of a device with a live member row
in the blob's group: a joiner reads the ratchet tree before it can derive
the token, and a device one commit behind still reads. A device of another
cell reads by its signature through its own cell, which states the device
it authenticated; the home checks the member row whose device address that
cell reported when the welcome reached it. For a held blob, a
removed device and a blob of another group are the same 404 as an unknown
one. A gone id keeps no owner and answers 410 to an authenticated reader.
A token one epoch old is answered 401 here, where a send is answered 409 (D16).
A group's files live on its home cell: an upload for a group homed on
another cell, every call on that upload and every read of its blobs are
forwarded there (`docs/guidelines/cells.md` C7), so a group has one budget
and one count of readers. One piece is
written at a time, at the offset the server holds. A piece that loses its
connection, stalls or meets a stop keeps what arrived: the offset moves
only after the bytes are synced, and it alone says when the blob is
whole. A piece that moves less than 64 KiB in a 60-second window ends with
408. A HEAD or piece past the upload's 24-hour end answers 410, even before
a sweep. An I/O failure other than a missing or too-short staging file
answers 503 and keeps the upload for retry. A read may begin as soon as
the upload has: it is served what has arrived and waits for the rest.
Only signed device reads count toward early deletion; delivery-token and
agent-token reads remain valid but never count.

Every download, even a HEAD or a refused proof, first spends `PublicRead`.
One network may hold 64 blob requests (pieces and read bodies) at once;
the next is 429. Upload starts cost at least 8 MiB against both their
group's 1 GiB burst and hourly budget and their network's 4 GiB burst,
2 GiB hourly budget: a relayed blob is held up to 30 days (D13), so the
hourly refill is what bounds a network's month. Reads cost their served length in KiB, rounded up:
1 GiB at once and 10 GiB an hour by network. Bytes not yielded by an
ended read are refunded, never above the burst.

Starts and pieces answer 503 `no room for blobs` unless the free space
on the upload filesystem and, for a directory backend, the blob
filesystem, less what remains to write there, leaves
`FLARE_BLOB_MIN_FREE_BYTES` (2 GiB by default). The monitor reports that
floor as `blobs` degraded (O5). `FLARE_MAX_BLOB_BYTES` cannot exceed the
group's upload burst. An S3 endpoint must be https except on loopback,
uses HTTP/1.1 so slow reads do not share a flow-control window, and must
answer a range with 206. Source: ARCHITECTURE.md §5, §7.

**D13. A blob is relayed, not kept.** At completion its reader target is the
number of group-member devices less one (the uploader has the file).
Distinct member devices count once each, only on device-signed reads
whose last byte is yielded by the response body to the connection, never
merely queued. An agent's device signature counts in the same way. A tail
range followed by a whole read or a resumed read by the same device is
still one read. A positive target ends the blob once that many devices
have read it. A target of zero lives the full 30 days, and no relayed blob
lives longer than 30 days, as long as undelivered ciphertext waits (the
owner's question 17 in wireframes/README.md). `FLARE_BLOB_RETENTION=keep`
holds it 30 days whoever reads it. This records which devices read a blob
until it is gone; it is not an acknowledgement that bytes reached a remote
device's disk. A blob ended while its last piece is written stays ended:
the piece is answered 404 and the sweeper deletes it.

A progressive download (envelopes.md E12, app.md F8) reads each committed
group with the group's token, as one exact bounded range, so none of its
reads counts toward the blob's end, even of the final group. Only after
the whole verified copy is renamed, synced and settled `cached` does the
device send the existing signed GET of the stream's final byte, which the
relay counts as the device's read; a 404 or 410 then owes nothing and the
local copy stays. The read owed is kept in the device's store until it is
counted, retried with backoff and Retry-After, and dropped when the row no
longer holds that whole copy. The cell's retention rules are unchanged.

A cell tells clients in `GET /v1/cell` whether it offers media
(`FLARE_MEDIA=on`; off unless set) and calls (true exactly when
`FLARE_TURN_KEY_ID` and `FLARE_TURN_API_TOKEN` are set, D14), and whether it
offers agents (`FLARE_AGENTS=on`;
docs/guidelines/agents.md A7). `media` changes no rule of this file:
blobs are kept and served the same either way, because a group's tree and a
history archive are blobs too.

A group's blobs not yet ended, uploading or complete, hold at most
`FLARE_GROUP_BLOB_BYTES` by their declared sizes (4 GiB unless set, never
under `FLARE_MAX_BLOB_BYTES`), counted at the start with its declared
length through an index of the group's rows (migration 0022). Past it the
start answers 429 `group_blob_quota` with `Retry-After` the seconds until
the group's oldest blob ends, at least 1, and is charged nothing. The
operator ends a group's blobs with `flare-server blobs end <group_id>`: it
opens the database `FLARE_DB` names as the server does, needs no running
server, marks every blob of the group not ended yet as ended now, and
prints how many; the sweeper deletes their bytes on its next pass. What many
accounts, groups and networks hold together is bounded by the
free-space floor (D12): uploads stop, messages do not, and the monitor
names `blobs`.

An upload not finished within a day is discarded. From its end a blob
answers 410. The sweeper's `blobs` job (D3) walks bounded pages and skips
uploads whose piece holds their lock. It removes expired staging bytes
even when a backend delete fails. It deletes backend bytes before marking
the row gone, so failures keep a row for retry. A gone row keeps only its
id, state and end for 30 more days; owner, size, counts and device reads
are erased. Before accepting requests after startup, the cell removes
local upload and blob files no row names. A directory backend removes
failed partial copies, deletes both final and partial names, and syncs its
directory after a completed rename. Source: ARCHITECTURE.md §5;
`tmp/flare-backend/roadmap/index.md` rows 25 to 27.

**D14. For a call the server mints relay credentials and nothing else.** It
stores nothing, sends the provider nothing that names a device, passes on
only `stun:`, `turn:` and `turns:` URLs, and mints for a person's device
only, a bounded number per account (20 at once, 60 an hour; a failed mint
is given back), because each credential is relayed traffic the operator
pays for. A credential lasts an hour, and the app mints again during a
longer call. The bound is per credential and per hour, not per byte: one
credential relays as much as its link carries for that hour. Source:
ARCHITECTURE.md §7.

**D15. Exactly one commit is accepted per epoch.** A group's epoch is
checked and bumped in the transaction that fans the commit out, adds the
members it welcomes, drops the ones it removes and rolls the delivery token
(`group_commit` in `server/src/store/groups.rs`), on the one writer. Of two
commits for one epoch the second finds the epoch moved and is refused 409.
Source: ARCHITECTURE.md D14, §5.

**D16. The delivery token's hash is kept for two epochs.** The server holds
the SHA-256 of the token for the current epoch and for the one before it,
never a token. A token one epoch old is a member one commit behind and is
answered 409, or the stored answer when it retries the commit that won or a
send that was delivered; an older or unknown one is a stranger's and is
answered 401. A token one epoch old has a commit bucket of its own, so a
member the last commit removed cannot use up the group's. Source:
ARCHITECTURE.md §5.

**D17. A repeated `Idempotency-Key` is answered from the stored answer and
changes nothing.** The work and the row that keeps its answer are written in
one transaction (`once_tx` in `server/src/store/idempotency.rs`), so a key
has an answer exactly when its work was done. A send's answer is kept a day
(`SEND_ANSWER_KEPT` in `server/src/service/fanout.rs`): a retry comes within
seconds, or when the client is back online, and a copy delivered after that
is dropped by the client's MLS state. Every other answer is kept as long as
undelivered ciphertext (D3). A commit's answer is kept under its key and the
digest of the commit, so another commit sent under a key already used is
ordered like any other and is not told it won. Source: ARCHITECTURE.md §5.

The client leans on this rule for a person's failed text
(`core/src/store/outbox/dispatch.rs`). Each send records what the cell may
have seen of it. A send that may have reached the cell keeps its key and
sealed bytes, and a retry replays them unchanged. Its words can be replaced
only when no post of it ever left the device, or when the message route
itself refused every post, and the replacement gets a new key. On upgrade, a
text queued with sealed bytes counts as possibly sent. One queued without
them counts as never sent and is sealed and sent as usual. An older
release's Retry also cleared the bytes of a send that may have been taken,
and that row cannot be told apart from one queued offline. Stranding every
offline message would be a certain loss, while that narrow window keeps only
the risk it already had. Media, pins and reactions keep no record and behave
as before.

An original device prepares its own MLS group in the encrypted store before
calling signed `PUT /v1/groups/creation/{key}`. That route atomically binds a
device-scoped tag, SHA-256 of a label, the authenticated device id and the
creation key, to the original request digest and the resulting group id;
neither the device nor the key is stored, so the row does not name who
opened the group. The creator's `member_ref` must be a canonical reference
(32 bytes, base64url without padding, at the cell). An exact replay returns that id even
after an epoch change; a changed request conflicts. The binding lasts
while the group exists. Every current client uses the same route and body
for all chat kinds; the earlier `POST /v1/groups` is for older clients.
For pre-F1 direct chats, `GET /v1/groups/{id}/self-reference` returns only
the caller's own live, canonical routing reference on its home cell, with
`Cache-Control: no-store` on every answer. The two upgraded
devices authenticate and acknowledge the reference pair inside MLS before
installing it. Normal chat traffic continues if one peer has not upgraded.

**D18. A mailbox has four followed streams and two drains at most, six
bodies alive, and a reader that takes too little is let go.** A followed
stream holds one place on its mailbox, taken with `Waiters::park_within`
(`MAX_FOLLOWED` in `server/src/service/stream.rs`). A fifth takes the place
of the oldest, whose body closes with no `end` line, as at a stop. A drain
holds one of two places of its own (`MAX_DRAINS`), so drains nobody reads
cannot pile up in memory, and never displaces a followed stream. A body
outlives its stream while its connection holds it, so a mailbox counts its
live bodies too (`MAX_BODIES`, six) and answers a seventh 429. What waits
for a slow reader is bounded: 16 lines and 2 MiB of them (`BUFFERED`,
`BUFFERED_BYTES`), a larger line alone. Every line is given 60 seconds
(`SEND_WITHIN`) to be taken; after that the stream ends and gives its place
back. Below it, a connection whose writes find no room must take 64 KiB in
those 60 seconds or be closed (`server/src/stalled.rs`), so a reader that
takes a byte now and then holds nothing for long. Reads are never timed.
Either reader connects again with the last sequence number it has and
misses nothing: ending a stream deletes nothing (D2). Source:
ARCHITECTURE.md §5.

**D19. A mailbox holds 64 MiB or 50,000 items at most, and its oldest give
way.** The mailbox row counts what it holds (`held_items`, `held_bytes`),
and every insert and delete of an item changes the count in the same
transaction. An item that takes a mailbox past either bound is queued, and
items are deleted until it fits (`make_room_tx` in
`server/src/store/mailbox/room.rs`): requests to connect first, which come
from strangers, then messages, each oldest first; a commit or a welcome
only when neither is left, because a device that loses one is out of a
group, and then from the group that holds the most of them first, so
whoever floods a mailbox with commits loses its own. The new item is never
one of them. So anyone who can send to a device can push its pending
requests out, by design: they are a stranger's. Requests are read through
`mailbox_requests`, an index only they pay for, so a full mailbox holding
none costs one seek and its fullness takes no time to see. A reader behind
what was deleted is told `reset` (D6), when it connects or, on a stream
already open, before the first item after the gap. A sender is told
nothing: it cannot learn that someone's mailbox is full. Source:
ARCHITECTURE.md §5.

**D20. A group has 1000 members at most, its commits have a rate, its
bytes a budget, and a group nobody is left in is deleted.** A member is a
key-package reference; every send writes one row per member mailbox in one
transaction. A commit that would leave more than `MAX_MEMBERS`
(`server/src/store/groups.rs`) is refused 422, counted after its welcomes
and removals. Commits are limited per group by `Class::GroupCommit` (20 at
once, 120 an hour), checked once the delivery token has proved itself. A
group's sends and commits share `Class::GroupBytes`, a KiB a token, 16 MiB
at once and 32 MiB an hour, charged once the size is known: at that rate one
group needs two hours to fill an offline device's mailbox, and what it
pushes out is messages (D19). Sends leave 2 MiB, one commit's body, so a
member that floods cannot keep the others from removing it; a send retried
under its key is charged again. A commit the store refuses gives back what
it was charged, bytes and commit alike, so refused commits cannot use up
the group's. The sweeper's `groups` job deletes a group none of whose
members is a live device (removed, an agent whose credential has ended, or
a member on another cell that left: its cell reported it `left`, its
welcome reached no device there, or its cell left the peers file), with
its member rows and the answers kept for its retries, and tells each cell
that held members of it that they left (cells.md C9); a quiet group
someone is still in stays. Source: ARCHITECTURE.md §5, §8.

**D21. A commit and a Welcome may be 1 MiB; a message 256 KiB.** With a
post-quantum key in every key package and leaf, a commit that adds 100
devices is about 290 KB and a Welcome to a group of 201 about 310 KB,
because the ratchet tree travels in it (`spikes/mls-roundtrip/FINDINGS.md`,
finding 3). So a commit and each of its Welcomes are measured against
`FLARE_MAX_HANDSHAKE_BYTES` (1 MiB unless set, never under the message
limit), the body as a whole against `MAX_BODY` (2 MiB), and a message keeps
`FLARE_MAX_MESSAGE_BYTES`: a message is text, and a file is a blob. A
Welcome whose ratchet tree would pass 256 KiB carries the tree as an
encrypted blob instead (ring 1), so a group of 1000 fits. Source:
ARCHITECTURE.md §5.
