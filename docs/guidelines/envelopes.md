# Envelopes and crypto (E)

What may be plaintext, and where. The server's side of the one rule is in
[ARCHITECTURE.md §1, §7](../../ARCHITECTURE.md#7-what-the-server-knows);
these rules are the client's side, kept by `core/`. Cited from file
headers as `docs/guidelines/envelopes.md E1`.

**E1. Content is plaintext only inside a device.** What a person writes,
their name and anything else of [the message content](../../server/src/api/content/mod.rs)
is one JSON object (`core/src/content.rs`: a version, a random id, the
sender's clock, then the kind's fields) inside an MLS application message.
Commits and messages leave the device as PrivateMessages only, and
application messages are padded to a multiple of 256 bytes (roadmap
decision 22), so the cell sees a size bucket and a time. A kind a device
does not know is kept apart, never shown as text. Source: ARCHITECTURE.md
§1, D1, D10.

A `profile` with `versioned: true` carries the original name edit's
`sent_at` and id, even when a newly admitted device announces it again.
Order these edits by `(sent_at, id)` for the same account in a conversation.
An older client’s unversioned name can fill an unstamped presentation
but cannot replace a versioned edit. The authenticated MLS identity, not
the name or stamp, tells the receiver whose profile it is.

A `profile` can also carry a `photo_stamp` and independently sealed photo
pointer. A photo stamp without a pointer removes that photo. A message
with no photo stamp updates the name only. Order photo changes by their
own `(stamp, event)` under the authenticated author; a new relay for the
same photo version never rewrites the name. Seal the photo again for each
conversation rather than sharing a blob across groups.

An own-group setting retains its original writer's proof when a device
forwards the current value to a newly admitted sibling. The Ed25519
signature covers, in this order: the ASCII bytes `flare own setting v1`
and one zero byte; the eight-byte unsigned big-endian Unix millisecond
stamp; the one-byte UTF-8 key length; the key bytes; then the value bytes
to the end. Keys are 1–64 lowercase ASCII letters, digits or underscores;
values are at most 1,024 UTF-8 bytes. Verify the writer's device
credential for this account and the signature, then order updates by
`(stamp, writer public key)`. The forwarding leaf must itself be an
authenticated own device, but it cannot substitute the original writer.

A new device sends `sync.link_receipt` from its own authenticated MLS leaf
after accepting a link offer. The receipt is the base64url SHA-256 digest
of that exact ciphertext, not the seed or window id. Only a locally
journaled offer with the same digest and expected joining leaf can use
it to announce a link. Account and device labels are self-reported; the
new device checks the comparison code from the existing device separately.

A `history` pointer is sent inside the own group. Its `sealed_key` is
base64url HPKE base mode (`enc` followed by ciphertext), using
DHKEM(X25519), HKDF-SHA256 and ChaCha20-Poly1305. It seals the random
32-byte blob key to the X25519 conversion of the recipient's authenticated
Ed25519 device leaf, never to the shared account identity. The conversion
rejects weak, non-canonical and non-prime-order points. HPKE `info` is
`flare history key v1` and a zero byte, the addressed device id and a
zero byte, the addressed blob id and a zero byte, the plaintext size as
eight unsigned big-endian bytes, the 32-byte ciphertext digest, and the
exact 32-byte Ed25519 key. AAD is empty. This is distinct from a link
offer's domain. An older sibling stands down after it observes an own-group
offer from a leaf that predated the target's admission and matches the id
to the signed device roster. Only the authenticated recipient's
`history_receipt` chooses the winning `blob_id` or asks for a replacement
after expiry. Neither message grants eligibility or bypasses the delay.

A `pin` names one message of the conversation by id and the state wanted
(`pinned`), never its text, a file, a quote or a thumbnail. Only a
person's device that may post in an active conversation between people,
not waiting on consent to an agent or a changed safety number, sends one.
It is checked when queued, before sealing, and again right before every
post, where an entry no longer queued as prepared is not posted and a pin
no longer allowed, or whose target is gone, is never posted again.
`sent_at` is the sender's clock corrected by the cell's, later than the
state it replaces. Every device, the sender's included, stores that stamp
as sent and refuses an action stamped more than five minutes past its own
clock corrected the same way; a mailbox item carries no time of the
cell's. A pin is sealed only once its session has heard the cell's time,
and a queued stamp that clock would refuse is restamped first; bytes that
may already be at the cell are never rewritten. Receivers also refuse one
from an agent's leaf, from a member who could not post at its epoch, or for
a message they do not have or that is retracted or due; a refused one moves
the mailbox cursor and changes nothing. They keep the newest accepted
action per message by `(sent_at, sender identity, id)`, and an unpin stays
as a tombstone so a late older pin cannot revive it. The sender shows its
own action over the accepted state while it is sent. The cell's 202, or
the mailbox echo of the exact bytes it posted, makes it accepted; a
definite refusal drops it. After an attempt with no definite answer only
those bytes are ever posted, under the same idempotency key, and one that
may no longer be posted stops showing but still becomes accepted if its
echo arrives.
A save is a row in the local store and never leaves the device.
Forgetting, retraction and expiry remove both, and neither is listed once
its chat can no longer be opened.

Shared pins are live only. A new device's history keeps its strict format:
it carries eligible messages, but no saves and no pin shelf. A newly
linked device shows the pins it receives from then on; none is rebuilt
from text, and no old archive's decoder is loosened to carry them.

**E2. The device's copy is encrypted at rest, with a key only the keychain
holds.** The local store is one SQLCipher database per account, opened
with a raw 32-byte key. That key, the identity key and the device key are
one keychain item (`core/src/vault.rs`),
written before anything else so the keychain never holds half an account.
The store holds OpenMLS's state beside what it produced: a change that
advances a group and records its result is one transaction. Nothing decrypted is written outside it:
temporary tables stay in memory and deleted rows are overwritten. Source:
ARCHITECTURE.md C1; [app.md F2](app.md).

**E3. Keys never cross the bridge.** The webview receives presentation
data: names, texts, times, states and chat ids. It never receives a key,
the store's key, an MLS secret, a delivery or agent token, another
person's contact token, sealed offer or a wire payload. Only the person's
own invite link and this device's own live link QR/text can be displayed
and copied on request. A scanned or pasted code goes to `inspect_code` or
`inspect_link_code` once. Rust returns a random memory-only handle in a
separate small cache for each flow (`codes.rs`), never the received link
text, bare link window id or identity seed. A link that opens the app is
read natively, not handed to the webview as text. The new device shows the
offering account, verified server and reported approver, never the
comparison code it must obtain from that approver. Source: [app.md F2, F6](app.md).

**E4. Every leaf is checked where it is met.** A claimed key package, each
member of a Welcome's tree, and each leaf a commit adds or updates must
carry a BasicCredential whose identity is a [credential envelope](../../contracts/credential.json)
the identity key in it signed, for the key that signs that leaf
(`mls::check_leaf`). Every HPKE public key it carries (a package's init key, a leaf's or a parent node's encryption key) must be exactly one X-Wing key, 1216 bytes, before it is kept or sealed to (`mls/hpke_keys.rs`). A claimed package must also belong to the account the
cell named. OpenMLS checks none of this. Source: [keys.md K2](keys.md);
`spikes/mls-roundtrip/FINDINGS.md`, 6.

An agent card lives in GroupContext extension `0xF1A5`, encrypted in private
commits and Welcomes, never in a public KeyPackage or LeafNode. The wire is
version 1 followed by sorted records: subject key (32 bytes), card length
(big-endian u16), and exact signed card bytes. A room with agent leaves
requires this capability; older leaves must update before admission.
The next epoch must have exactly one valid card per agent and none for
devices. Check every card against its sponsor, subject and credential expiry.
An unchanged leaf cannot swap cards; an authenticated renewal can extend
the card without changing its AI disclosure. SQLCipher's copy is for display,
not permission. Source: ARCHITECTURE.md §6, §7; agents.md A3.

An Ask First disclosure is a separate encrypted `agent_offer`, matched
to the exact authenticated Add proposer, public package digest and epoch.
The disclosure alone cannot open a vote or admit a leaf.

An own-group Welcome carries the currently held leaf keys as extension
`0xF1A4` of its signed, encrypted GroupInfo. It consists of sorted,
distinct 32-byte signing keys absent from the new tree. An empty extension
is valid. A device joining from a Welcome without it can read the group,
but does not infer that other absent devices are eligible for admission.
A quiet leaf can return only through a deliberate Link back. A newer
Welcome for an already installed group must name the same MLS group and
be authenticated by an admitted signer. Replacing an active own group
requires a fresh single-use key package; only a same-account signer can
replace an active ordinary chat using a last-resort package. The receiving
device starts its observation interval at that Welcome, not at a
timestamp it recorded before losing membership.

**E5. An invite carries its token where no server reads it.**
`https://<server>/i#t=<contact token>&n=<name>`: the fragment never
reaches a web server. The name in it is what the person who made it
typed, shown as what the code says, until their own name arrives inside
the chat. `https://<server>/l#…` is kept for linking a device, and the
scanner that reads invites names it and does nothing with it. A token for
a cell outside the person's own server is refused: federation is not open
(ARCHITECTURE.md §9). Source: ARCHITECTURE.md D4, D12; wireframes 3.1–3.3.

**E6. A text's grammar travels beside its source, and the source decides.**
A `text`, `edit` or `media` envelope may carry `text_format`, an integer
beside `v`: `1` is format v1 ([text.md T5](text.md)). It is absent on an
ordinary send and no other kind carries it. The `body` or `caption` stays
the only source, its syntax included: no second plain body, no markup and
no render tree goes on the wire, and the kind, the sender and what they
may do are what they are without it. A release from before the marker
ignores the field and shows the source, a labeled link's address
included. The reader is tolerant (`core/src/content/format.rs`): it reads
the marker's raw JSON without decoding a number, so plain digits up to 255
are kept as sent, null is no marker, and any other value (a larger or
negative number, a fraction or exponent however large, a string, a list,
an object, or a marker given twice) is kept as unknown; none costs the
message its body, and an unknown marker is drawn literally for every
author. Everything else stays as strict as before: a missing or repeated
`v`, `id` or `sent_at` refuses the envelope, and the body is read by its
typed reader from the JSON as sent, so a key repeated at any depth in it
is refused too.

The marker is stored with its source in one transaction, in a nullable
`text_format` column of the message row, bound to the revision that
brought it (`format_event`, the edit's id, or none for the original): a
source another release rewrites without a marker is read with none. An
edit carries its own marker and the winning edit replaces source and
marker together: an edit without one makes the text plain, a change of
marker alone is an edit, and an older edit arriving late brings back
neither. Retraction, deletion and expiry remove the marker with the words.
A forward is a new send of the current source with only a marker this
release knows, never the original's author or origin. An agent's marker
rides in the exact packet its sponsor approves, and the sponsor reviews
the literal source. Captions are not edited. A message's `textFormat` on
the bridge is the known marker its sender chose, kept when the text is
drawn literally over T5's bounds, so an edit or a forward can keep it.

A linked device's history keeps its strict format: it carries no marker
and exports the source cleaned as older releases validate it (T2), without
changing the message on the device. A history row is plain legacy text
until its live copy arrives, which takes its words and marker unless it
was edited or retracted. An imported edit is matched to its live copy by the edit's id,
not its time, since an MLS receipt clamps the sender's clock and the
exporter's copy keeps its own: the live copy brings its source and marker
in either order, the edit keeps the time first stored for it, so its time
never moves, and different edits keep their time order. The marker
travels live through MLS only, never as a backfill.
Source: text.md T2, T5;
app-capabilities.md.

**E7. An engagement link carries its token and its key where no server
reads them.** `https://<server>/e#t=<selector>@<host>/<secret>&k=<key>`,
or `flare://e#…` with the same fragment for the desktop hand-off from the
web lander. `t` is a bearer token for the cell named in it: the selector
the cell minted, its host, and a secret of 32 random bytes in base64url
without padding. `k` is the 32-byte AES-256-GCM key of the sealed bundle
(E9), in base64url without padding. Values are percent-decoded as in E5
and the pairs may come in either order; a link whose path, `t` or `k` is
anything else, or whose secret or key is not 32 bytes, is unknown. The
fragment never reaches a web server: the page and the app send the token
to its cell as `Authorization: Bearer`, and send `k` nowhere. The bearer
fetches or declines the bundle and, with a device signature, joins; the
key never leaves the device or browser that opened the link. Source:
`contracts/engagement.json` `link`; [keys.md K13](keys.md).

**E8. A lander is signed by the sponsor, bounded, and shown as text.** The
wire is version `1` (1 byte), the JSON's length (big-endian u16), the JSON,
and an Ed25519 signature by the sponsor's identity key over
`flare engagement lander v1` and a zero byte followed by every byte before
the signature; the whole is at most 4096 bytes. The JSON has, in this
order and no others: `v`, `sponsor`, `sponsor_name`, `agent_key`,
`agent_label`, `ai {name, vendor}`, `title`, `purpose`, `opener`,
`opener_format` (null, or `1` for format v1, [text.md T5](text.md)),
`recipient` (the identity key that alone may join, or null), `expires_at`
and `lifetime_days` (1 to 30). A reader refuses a wrong length, version,
field set, key or signature before it shows anything. Names are cleaned
per T1 and every field is drawn as text per T3, never as markup. The
sponsor's name is shown as verified only after the sponsor key checks
against its key-log proof ([keys.md K5, K6](keys.md)); before that, and on
the web lander, it is what the link says. The room's encrypted
`GroupState.engagement.lander_digest` is the SHA-256 of the lander's wire,
so the room and the bundle cannot disagree about what was offered.
Source: `contracts/engagement.json` `lander`; [agents.md A8](agents.md).

**E9. The bundle is sealed under the link's key and kept current.** The
cell stores `nonce ‖ ciphertext ‖ tag`: AES-256-GCM under `k` with a fresh
random 12-byte nonce for every seal, and additional data
`flare engagement bundle v1`, a zero byte and the selector, so a bundle
cannot be served under another invite. It is at most 262,144 bytes. The
plaintext is JSON with `lander` (E8's wire), `group_info` (the room's MLS
GroupInfo) and `tree` (the ratchet tree), and nothing else. The tree is
always inline: an engagement room is the sponsor's devices, one agent
and one client, a tree of a few KiB, and a room whose sealed bundle would
not fit is refused when the engagement is created; there is no tree blob.
AES-GCM and Ed25519 keep it openable by the web lander with WebCrypto.
While the seat is open, the device that
commits in the room seals the bundle again at the new epoch and replaces
it; the cell keeps the highest epoch. The cell never holds `k` and never
reads the bundle. Source: `contracts/engagement.json` `bundle`;
ARCHITECTURE.md §7.

**E10. A long form is one media message: its opening as the caption, the
whole as one file.** A text longer than one message (T2) is sent, on a
cell that offers media, as an ordinary `media` envelope with exactly one
`text/markdown` attachment holding the cleaned source and a `caption`
that is its excerpt with `text_format: 1` (T6). The attachment carries
`document: {"long_form": true}`; `core::content::DocumentMeta` omits a
false flag, and the pointer's media type is the one statement of what
kind of document it is (`core::document::Kind::of`: markdown, PDF,
DOCX), so there is no kind field. `document` is read from its raw JSON
tolerantly, as `text_format` is (E6): any value that is not an object
whose `long_form` is `true`, unknown fields included, is no meta and
never costs the message. A claim counts only with one attachment, the
`text/markdown` type, a non-empty caption and `text_format: 1`; anything
else is ordinary media. The media envelope may carry `mentions`, member
keys with the meaning they have on a text, omitted when empty, so a long
form can wake a mentions-only agent, and `reply_to` is the message it
answers. A forward keeps the meta of a verified long form and drops its
mentions. A release before this one shows the excerpt as a caption over
a file card. There is no new server API, transport or kind: the cell
stores and forwards one more ciphertext, and nothing of the text reaches
it, a log or a push.

A receiver stores the claim on the attachment's row (`long_form` 1) and
checks it once the file is in its digest-verified cache, in the
transaction that settles the download: the caption must be a prefix of
the cleaned source that ends a line, or exactly the excerpt T6 cuts from
it. The row then says verified (2) or differs (0), and a differing one
is drawn as an ordinary caption over a document card and never claims
continuity. The sender's own copy is its source and is verified when
queued. No renderer sees the bytes before the cache is verified.
Markdown is never rendered or parsed in the webview: the app hands its
bytes over only to export them, as an opaque Blob for the system share
sheet after the disappearing warning, the same path as every other
file. The media scheme cannot tell that fetch from an equivalent
same-origin request, so octet-stream with `nosniff` is the guard, not a
gate (T6). The reader decrypts them again for each call, never keeping
them. A linked device's history keeps its strict format: the sidecar
(`deny_unknown_fields`) carries no flag, so an imported long form is its
excerpt, portable-cleaned (T2), over a document card, and a later live
copy does not change it. Search, quotes, notifications and Copy message use
the excerpt; document text is indexed nowhere. Source: text.md T6;
delivery.md D11–D13; `core/src/document/`.

A PDF's pointer may carry `document: {"pages": n, "cover": "…"}` (task
26), each omitted when absent and kept only on an `application/pdf`
attachment. `pages` is 1 to 2,000, the leaves of the file's page tree as
the sending core counted them on its own sealed copy (`media_finish`
answers it), never a value the webview supplies; `cover` is page 1 as a
JPEG in unpadded base64url, at most 12,288 characters, drawn by the
person's own app from the file they chose and stored by `media_cover`
only on a sealed, unencrypted PDF not yet sent. Ten covers stay near 120
KiB, under D21's 256 KiB with the 8 KiB caption and the pointers. A field
of the wrong type drops the whole meta; a value out of range drops only
itself; the attachment is always kept. Older readers ignore both and
show a file card. A forward reseals and carries both; a history sidecar
carries both, optionally, and an import refuses a value receiving would
drop. Core reads every PDF with its own bounded reader
(`core/src/document/pdf/`) before any renderer opens it, and never
decrypts one: an `/Encrypt` dictionary makes it `protected`.

**E11. A link preview is the sender's snapshot of one link, inside MLS,
private build only.** A `text` envelope from the private build
(release.md R9) may carry `link_preview` among the text's fields:
`{"v": 1, "url", "occurrence", "title"?, "description"?, "image"?}`.
`url` is the exact spelling of one link of the body, the link scanner's
link number `occurrence` in the sender's grammar (T4, T5); the body is
unchanged and stays the source. Its sender fetched that one public HTTPS
page once, after a native question naming its origin and address, with
no credentials, query, redirect, cookie or cache (`core/src/previews/`).
`title` and `description` are cleaned like a name (T1) and cut on a
grapheme boundary to 160 and 320 clusters (640 and 1,280 bytes);
`image` is a base64 baseline or progressive 8-bit JPEG of at most
128×128 and 8 KiB with every APP and comment segment removed and nothing
after its end, taken only from the page's own inline `data:` URL and only
while media is on. The host shown is always the link's own. Every reader
checks it against the authenticated text it arrived with, without any
lookup: the occurrence must have exactly that spelling and still be
eligible, the words already clean and in bounds, at least one present,
and the sender a person's device. Anything else, another version or an
unknown field is absent; it never costs the text. Older and baseline
readers ignore the field. The accepted snapshot is stored with its
message row inside SQLCipher and nowhere else: not search, a
notification, a log or a plaintext file. A winning edit, a retraction
and new words for a failed text clear it, even when the link stays; an
older edit never brings it back; a forward is a fresh copy of the words
without it; deleting, expiring or erasing the message takes it with the
row. A queued snapshot is checked again just before first sealing and
taken out of the queued bytes, before any encryption, when the cell no
longer offers previews (its image when media is off); sealed bytes are
never rewritten and nothing is fetched again. History, backups and
restores carry the readable source only (E6), so a restored message
shows its link without a card; no card is ever made again for it.

**E12. A video may commit to its sealed groups, and only a verified prefix
plays before the whole.** A build with the non-default `progressive-video`
feature adds `progressive_v1` to a `video/mp4` pointer it seals, a
resealed forward included: base64url without padding of the SHA-256 of
each consecutive group of 16 sealed records, over the exact ciphertext it
wrote (contracts/blob_stream.json, `progressive_v1`). Group 0 starts at
byte 0 and so holds the stream nonce; group j > 0 starts at
16 + j × 16 × 65552 and ends at the next boundary or T, the pointer's
sealed length; no group is empty. The field travels inside MLS beside the
key, the digest and the size, which stay exactly as before: a reader
without the feature ignores it and checks the whole stream; avatars and
agent-made pointers never carry it; a build without the feature never
sends it. A reader with the feature keeps it, natively and never in a
view, only for an MP4 within the 100 MiB cap whose field has exactly
32 × ceil(chunks(T) / 16) bytes for that T, checked before decoding.
Missing, malformed, repeated or non-string metadata is no commitment, and
the file plays once whole (task 18). Against an accepted commitment, a
group whose hash differs, a tag that does not open at its global index
with its final flag, a first record whose length is not the pointer's,
or padding that is not zero is a tampered stream: the part is removed and
the row fails, never a quiet drop back. Plaintext is read only from
groups checked this way, and the whole digest is still checked before
the copy is cached (`core/src/blob/segments.rs`).
