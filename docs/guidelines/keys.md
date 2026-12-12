# Keys (K)

How a request proves who sent it, and how the server keeps what it must not
leak. The rules on devices and linking are added with the code that does
them.

**K1. A request proves itself with a signature over a server nonce.** A
device or an agent signs each request with its own Ed25519 key (RFC 9421),
over the method, the target URI, the body's digest and a nonce the server
gave out. There is no password, session or cookie to steal, and a nonce
signs one request: the answer to a request a device signature proved
carries the next one, bound to that device, in `Flare-Nonce` (as does the
answer to a cell's signature), so a captured request cannot be sent again
and a device does not ask for a challenge before each one. A device that is
not registered yet signs its registration with the key in its credential
and names that key as `keyid`, so nobody registers a key they do not hold.
The target URI names the cell the request is sent to, and a cell refuses a
signature made for another host. Source: ARCHITECTURE.md §5.

**K2. A credential counts only if the identity key in it signed it.** A
credential says an identity key vouches for a device's or an agent's key. The
server verifies that one signature and accepts nothing else as proof that an
account wants a device. Source: ARCHITECTURE.md §4.

**K3. A secret is kept as its SHA-256.** A token, or the secret half of one,
is never written to storage or to a log: the server keeps the hash and
compares hashes. Two texts are kept: `pairings.token_once`, an agent's
token between its approval and its host's one read of it
(`docs/guidelines/agents.md` A2), and a push target, which a wake is sent
to (`docs/guidelines/push.md` P4). Source: docs/threesix-lineage.md A2.

An account's devices use an opaque reach slot derived with a private
account key; the derivation key is never sent. A grant's bearer secret
reaches the cell only inside a claim, which hashes it on receipt (a claim
forwarded to another cell carries it there in `Authorization`); it is
never stored or logged. A slot is `ready`, `live` or `revoked`, and the
cell serializes `mint`, `revoke` and `reopen` by generation; every
accepted change advances it, a revoke of a revoked slot included, so an
acknowledged revocation is ordered against a concurrent reopen. A
revocation retires the live selector and leaves a tombstone that does not
say whether it was a block or a removal: that, and whether a removed
contact may be added back, travel only inside the own group. A stale
device's change loses the compare and swap. Devices recover a newly
minted grant from its fresh selector over authenticated access and derive
the same secret locally. Legacy contact grants are migrated before
admission of a first linked device; ordinary invite tokens continue to
use their own registration and reset operations.
A slot retires exactly one F1 grant, named by its selector and the hash of
its secret: a matching token of the account is deleted. If the account
holds no live grant under that selector and hash (its registration has
not arrived, another grant reused the selector, or another account holds
it), the selector is reserved anyway, so the named grant can never be
registered, and any live token of another grant is left alone; a live
token of the account with that hash that is not an F1 grant is refused
(`selector_taken`). An incumbent also retires its saved F1 selector if a
sibling already initialized the slot; that leaves the current grant
unchanged. The cell reserves a commitment to each managed or retired
selector, so no later registration can reissue it, even once its token is
gone. Resetting a managed selector through the ordinary reset revokes its
slot for every device of the account. Allocation is bounded per account
for its lifetime; reaching a limit never prevents revoking an existing
grant, and a revocation that retires a real F1 grant takes no slot.

**K4. Secrets are compared in constant time.** Every comparison of a secret,
a hash of one or a digest goes through `auth::tokens::ct_eq`, so the time an
answer takes says nothing about how much of a guess was right.

**K5. The key log is append-only, and its leaves name no handle and no
key.** A leaf of `log_leaves` is inserted with the next index and never
changed or deleted: the first holds the directory's VRF public key, an
account gets one when it is made, a handle a binding when it is taken and a
tombstone when it is freed. A leaf holds its kind, its slot (the first 32
bytes of the VRF output of its name under the directory's VRF key,
ECVRF-EDWARDS25519-SHA512-TAI, RFC 9381: of the handle, or of the identity
key for an account) and a commitment to the identity key: SHA-256 of a
label, a 32-byte opening and the key. A binding's opening is the
account's, derived on its devices (`contracts/key_log.json`, case
`opening`) and never by the server, and the tombstone that ends it commits
with the same opening under its own label; an account leaf's opening is the
directory's; a tombstone the server makes on its own commits to 32 zero
bytes. The leaf that completes a subtree writes the subtree's hash to
`log_nodes` in its transaction, so a root, a proof or a page reads
O(log² n) rows. Anyone may read the leaves; only a lookup of a handle
someone already knows, or an account's proof asked for by key, gives the
VRF proof and the opening that tie a leaf to a name and a key. Source:
ARCHITECTURE.md D11; RFC 6962 §2.1; RFC 9381; `contracts/key_log.json`,
`contracts/vrf.json`.

**K6. A log head is the size, the root and a time, signed by the directory
cell's key, and covers only leaves `SETTLE_SECS` (10) old.** Every inclusion
and consistency proof is against a signed head, which a client checks with
the key `GET /v1/cell` lists for the cell it names as `directory`; on a
server of one cell that is the cell's own key. `as_of` tells it how old the
head is. A leaf waits ten seconds, far past the second the database's copy
may lag (D16), so a cell restored from its copy never signs a log that lacks
a leaf an earlier head covered: that would be a fork, proof of a dishonest
cell. A lookup answers as the head has it, so a new handle is found ten
seconds after it is taken. A client takes the directory's VRF public key
from the first leaf of the log (kind 4: 32 zero bytes, then the key), never
from a head, a lookup or an account's proof: `GET
/v1/key-log/leaves?start=0&count=1` gives that leaf and a head, and `GET
/v1/key-log/head?from=1` proves that the log of one leaf, whose root is that
leaf's hash, is a prefix of that head. A head or proof that names another
`vrf_key` is refused, and the owner's monitor tells the person of any later
leaf of kind 4. A client checks every lookup and account's proof it relies
on: the VRF proof under that key, for the input built from the handle or
key the client asked for, never from a field of the answer (an answer whose
`handle` differs is refused), the leaf rebuilt from the slot and the
opening, and its inclusion under a head it verified, tied to the head it
holds by `?from=`. Every head a client relies on, a page's, a lookup's or
an account proof's, is refused when its `as_of` is more than an hour from
the device's own clock (which every signed request already needs to be
right to a minute). A key-package claim carries no proof: a client that
wants an account's proof asks `GET /v1/key-log/accounts/{identity_key}?from=`
through its own cell, when it chooses. An account's proof shows that the log
holds that key, not who owns it, and the route tells anyone holding a key
whether its account is on this server. And a client watches its own
handle: it keeps the frontier of the last size it verified, takes the new
leaves (`GET /v1/key-log/leaves`) at start and every 10 minutes while open,
merges them into that frontier and checks they lead to the new head's root,
and keeps the new size, frontier and head only once they do. The page's
served `frontier` is only for a client that holds a verified head of size
`start` and no frontier, which takes it only when folding it gives that
head's root (for `start` 0 it is empty); a served frontier alone proves
nothing about the leaves before `start`. It refuses a head older than the
hour above or smaller than one it kept. Its slot comes from its own take's
proof, or from a lookup verified with its own handle as the input. It
checks the leaves at its handle's slot from the size it had verified before
it took the handle: every binding and every tombstone from there on must be
its own commitment, and must match a take or a free the account made, in
its order (the account's list of its own acts travels with a link). Anything else is a leaf it did not make, and the person is told;
a tombstone the account did not ask for, of 32 zero bytes or of its own
commitment, is shown as the server freeing the handle. A leaf of a kind
other than 1 to 4 at its slot is one it did not make; elsewhere it is only
hashed. Leaves before that size are an
earlier holder's or the migration's; the migration is the one time the
directory is trusted for a handle's binding, and a device that finds the
migration's binding takes its handle again with its own opening. This
catches a rogue leaf in the one log the directory shows every client. It
does not catch a directory that shows different logs to different clients,
a replay of an older binding of a handle that changed hands, or a home cell
that lists another key for the directory in `GET /v1/cell`: the manual
safety-number compare is the answer to those. A database restored from a
copy older than migration 0021 rebuilds the log, which clients see as a
fork: it ends the log, and the operator restores a later copy or announces
a new log, which each person accepts by hand. Lookups, heads and account
proofs are limited by network (`PublicRead`), pages of leaves too
(`KeyLogLeaves`, by leaves returned). Source: ARCHITECTURE.md D11, D16;
`contracts/key_log.json`.

**K7. A handle is unique on its server, and an account holds one at most.**
Every write to `handles` appends a key-log leaf in the same transaction: a
taken handle a binding, a freed one a tombstone. A freed handle
is its last key's alone for 30 days (`handles_freed`), so nobody takes it
the moment it is let go and is shown as its owner. An account changes its
handle 3 times at once, then once an hour (`HandleChange`): each change is
a leaf kept for ever. Names the service could be taken to speak with
(`support`, `flare`) are not handles. Source: ARCHITECTURE.md D3, D13.

**K8. A link window is reached only by its unguessable id, takes one sealed
offer, and ends after 10 minutes.** A new device has no account, so opening
a window and waiting on it are unsigned: opening is limited by network
(`LinkWindowOpen`), and an unknown id and a malformed one are the same 404.
Only a person's signed-in device leaves the offer, and only once: whether it
is the first, and whether the window has ended, are decided in the
transaction that stores it. The server cannot read the offer, keeps no
record of which device left it, and shows it to nobody once the window has
ended; the sweeper deletes the row an hour later. Source: ARCHITECTURE.md
D5, D12, §4.

**K9, K10. Retired.** There is no backup (ARCHITECTURE.md D6). The numbers
stay unused so every citation of K11–K13 stays true.

**K11. A key package reference serves one welcome.** A claim hands a
package out once, and the welcome that names it uses it up: an ordinary
package's row is deleted, and a last-resort package, which is handed out
again and again, needs one ticket per welcome, written by the claim that
handed it out (`welcome_tickets`). A reference seen once, in a claim or an
earlier group's commit, cannot put that device into another group, so
resetting a contact token cuts a stranger off. Source: ARCHITECTURE.md §4,
RFC 9420 §16.8.

**K12. An ordinary key package is handed out for 56 days after its upload.**
OpenMLS refuses a key package past its lifetime, 84 days by default, and the
server never reads one, so it counts from the upload, in its own time
(`published_at`, `PACKAGE_FRESH_DAYS` in `server/src/store/keys.rs`). A
package older than that is never handed out, is not counted as waiting, and
the sweeper deletes it. The same bytes uploaded again keep their first
upload's age while the cell still holds them; after the sweep they are a new
package, which a client must not make. The last resort is handed out
whatever its age: a stale one fails at the claimer's MLS, which is better
than nothing to try, and the client replaces it at least every 28 days. The
upload answers how many fresh packages wait, so a client refills without
guessing. Source: ARCHITECTURE.md D4, RFC 9420 §10.

**K13. An engagement's secret opens one seat and is kept only as hashes.**
The secret in an engagement link ([envelopes.md E7](envelopes.md)) is 32
random bytes; its text is their base64url without padding. The cell is
given and stores the SHA-256 of that text, as for a contact token (K3),
and compares it in constant time (K4), against zeros when the selector is
unknown. The room's encrypted `GroupState.engagement.seat` is the SHA-256
of `flare engagement seat v1`, a zero byte and the 32 bytes, a domain the
cell's hash never shares. The joiner's external commit carries the 32
bytes as its authenticated data and members check them against `seat`;
the secret appears there, in the link and on the devices that hold it,
and nowhere else: no log line, no table of the cell's, no push. Source:
`contracts/engagement.json` `seat`; ARCHITECTURE.md §7.
