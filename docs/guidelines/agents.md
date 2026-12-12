# Agents (A)

How an agent gets its token, where it may send, and how it is stopped.
These numbers are this file's own, not ThreeSix's A1 to A10
(ARCHITECTURE.md "Guideline families"): a header cites them as
`docs/guidelines/agents.md A1`.

**A1. An agent sends only into groups a commit added it to.** The server
accepts an agent's token for a group only while a welcome has put one of
the agent's key packages among its members (`group_members.agent_id`, or,
for a group homed on another cell, the references the agent's cell holds
in `handed_members`, which the home checks against its own rows). A
send with its token is counted against the agent's own rate
(`Class::AgentSend`) and against the group's byte budget
(`docs/guidelines/delivery.md` D20). A proven token for any other group is
403; a token that proves nothing is 401 first, so the answer tells a
stranger nothing about which groups exist. An agent is a full MLS member,
so it can also derive the group's delivery token, which the server takes
from any member without knowing which (D9): what bounds that is the
group's own rate and A4. An agent's token also starts an upload into such a
group and reads its files (`docs/guidelines/delivery.md` D12), naming the
group in `Flare-Group`, and each is counted against the same rate. Source:
ARCHITECTURE.md §6.

**A2. A token is shown once and kept as its hash.** `agents.token_hash` is
the SHA-256 of the whole token, hashed before the lookup and compared in
constant time, against zeros when the selector is unknown
(`docs/guidelines/keys.md` K3, K4). The text is on the server in one place,
`pairings.token_once`, from the approval until the host's first read with
its claim or the pairing's end, whichever comes first: the read that
returns it clears it in the same transaction, and the sweeper clears what
nobody read. Source: `docs/threesix-lineage.md` A2, A10.

**A3. A credential ends within 30 days.** The envelope's not-after is the
authority: the stated `expires_at` must equal it, and it lies in the
future and at most 30 days ahead, at approval and at renewal, by the
cell's clock; the host holds the card to the same bound. The sponsor
dates the end a minute short of the days chosen, because its clock may
lead the cell's by the 30 seconds a device leaves uncorrected
(`core/src/clock.rs`), and a 30-day end on such a clock is refused. A renewal
moves `agents.expires_at` and the device row's credential and `not_after`
together, for the same key, and only later: in the same transaction, a
renewal that ends no later than the current credential is refused
(`renewal_outdated`), unless it is that credential again, which only adds
its key packages. A group accepts a renewed card with that agent's leaf
update, never as an unrelated card replacement. KeyPackages carry the
public envelope only; cards are private to group members
([envelopes.md E4](envelopes.md)). Source: ARCHITECTURE.md §6.

**A4. Revocation ends the agent's own proofs at once, and its group
tokens with the Remove commit.** One transaction marks the agent revoked
and its device removed: from that answer on its token is refused 403 and
its signature 401, its key packages and waiting items are gone, and a
stream it holds open is woken and ends. A group's delivery token it can
still derive until a commit removes it, which the sponsor's device sends
with the revocation; and no commit is accepted for a group that still
holds a revoked agent unless it removes it (409 `remove the revoked
agent`), so a stolen host cannot keep the epoch from moving past it. In a
group homed on another cell, the agent's cell tells the home of its
revocation (`agent_revoked`), and the home refuses a commit while those
rows are members, as for a local agent.
Source: ARCHITECTURE.md §6.

**A5. Nothing secret crosses in a pairing, and a key is registered only by
its holder.** `hello`, `answer`, `details` and `reply` are opaque to the
server, and the second half of the code never reaches it. The host proves
that it opened the pairing with a secret whose hash it gave, and that it
holds the agent's key by signing its details with it
(`docs/guidelines/keys.md` K1). The device that answered is the only one
that decides, and an approval counts only for the key the host proved.
Whoever answers first holds the pairing, and a code lookup is limited by
account and by network, found or not (`PairingFind`); what keeps a
stranger who answered from learning the host's details is the exchange,
which ring 4 builds as a balanced PAKE (CPace or SPAKE2) keyed by the
code's second half, with the host leaving no details when its key
confirmation fails. Source: ARCHITECTURE.md §6, D12;
`docs/threesix-lineage.md` A10.

**A6. An agent lives on its sponsor's cell.** Its device, mailbox and token
hash are on the home of the account that sponsors it, whatever cell its
pairing was opened on; the token itself is only ever on the pairing's cell,
until the host reads it or the pairing ends. Source: ARCHITECTURE.md §6, §9.

**A7. Agents are a cell switch, and revoking always works.** A cell offers
agents only when its operator sets `FLARE_AGENTS=on`; it is off unless set,
and `GET /v1/cell` says which as `agents`. Off, the cell answers 503
`agents_not_offered` to every pairing operation (open, find, answer,
details, decision, wait, and the decision another cell forwards), to a
renewal, and to an agent's token and signature, before it reads or spends
anything else: the switch is closed before a request is forwarded
(`api::delivery::agent_switch`), and the token and signature checks read it
first. Listing a person's own agents and revoking one stay open whatever the
switch says, so a person can always remove an agent paired while it was
on. The app hides pairing, renewing and adding an agent when the switch is
false or absent, and keeps an existing agent listed so it can be removed;
`flare agent pair` and `flare mcp` stop with `agents_off`. Source:
`docs/guidelines/release.md` R7.

**A8. An engagement grant admits one agent to one room.** The grant is
version `1`, the JSON's length (big-endian u16), JSON with `v`,
`agent_key`, `sponsor`, `group` (the MLS group id in base64url), `roles`
and `closes_at` in that order, then an Ed25519 signature by the sponsor's
identity key over `flare engagement grant v1`, a zero byte and every byte
before the signature; at most 1024 bytes. It lives only in the room's
encrypted GroupContext (`GroupState.engagement`), never in a KeyPackage or
a leaf ([envelopes.md E4](envelopes.md)). It admits its agent where the
agent's card names the same agent and sponsor, the group is this room,
its roles are within the card's, `closes_at` is in the future and the room
is not closed; the card's `chats` are not changed. Only a device of the
sponsor's commits the agent's Add, and the grant ends at `closes_at` or
when the room closes (A10). Source: `contracts/engagement.json` `grant`.

**A9. The agent asks; the sponsor decides on a device of theirs.** An
agent's engagement request is a message in its sponsor room and nothing
more: it signs no lander, no grant and no Add, and registers no invite.
The sponsor reviews the exact lander, the agent and its AI line on one of
their devices, and that device signs the lander and the grant with the
identity key, builds the room and returns the link to the agent. Nothing
the agent sends is signed for the sponsor, and a request from a revoked
agent is dropped. Source: ARCHITECTURE.md §6.

**A10. Closing removes the agent, and the room stays to read.** The
sponsor's device closes an engagement with one commit that removes the
agent and marks `GroupState.engagement` closed; once closed it never
reopens, the grant admits nothing, and a still-open invite is withdrawn.
Every member keeps the room and its history, read-only: no one sends,
commits a new member or reopens it. Reaching `closes_at` closes it the
same way. Source: ARCHITECTURE.md §6; A4.

**A11. A host reads and writes host files only inside its operator's
root, and only over stdio.** `flare mcp --files <dir>` (unix hosts only)
names the one directory an agent's tools may read a file to send from
(`attachment_send` `path`) or save a received file to (`attachment_get`
`save_to`). Stdio is local by construction: the harness spawned the
process. Over HTTP `--files` is refused and every path answers
`files_off`, whatever the origin, peer or grant, since nothing an HTTP
request carries proves its client sits on the sponsor's machine. The root
is opened at startup by walking its canonical path from `/` without
following a symlink, and refused when it is missing, not a directory,
writable by group or others, or the same as, inside or around the account
directory (compared by the directories actually opened). A path resolves
inside it or not at all: it is walked from the open root one name at a
time, never through a symlink at any step; no `..`, no FIFO or other
special file, and never an existing file overwritten. Each save writes
its own new file, mode 0600, in `<root>/.flare-scratch` (a directory of
the host's user, mode 0700, which tool paths cannot name), links it to
the name only if the name is still free, on the same filesystem, and the
destination directory is still the one checked, and otherwise takes back
what it linked. Every refusal is the one code `file_refused`; `files_off`
comes first, then the send's own checks (the conversation, the role,
media) or the attachment's (it exists and the agent may read it), so a
refusal never depends on what the filesystem holds. A sender's file name
is untrusted text and never chooses a path, and no log line carries a
path, name or size. Source: ARCHITECTURE.md §6; `cli/src/mcp/files.rs`.

**A12. What a member wrote reaches the harness wrapped, documents
included.** `attachment_get` returns text by default: a long form's or a
markdown file's source as written (markdown is never parsed for an
agent), a `text/*` or JSON file's strict UTF-8 without its byte order
mark, and a PDF's text page by page, read natively within 5 s, at most
2,000,000 operators and 256 KiB of text a page, form XObjects at most 8
deep and each once a page; an encrypted PDF is never decrypted and a
scanned one answers `no_text_layer`, since there is no OCR. Pages drawn in
invisible text (render mode 3, a scan's OCR layer) are listed in
`invisible_pages`. Images, video and audio give facts only, and no decoder
runs. A DOCX gives its pages as the reader parsed them (text.md T7), as
plain text: `#` headings, list markers, `| a | b |` table rows,
`[image: alt]` and `[object not shown]`, with `page_starts`; one the reader
cannot open is `unreadable` or `too_large`. All text is cleaned as T2 prose without the
8192-byte cut and capped at 4 MiB on a grapheme; windows of 4–256 KiB
resume only at a boundary the text reports. Text, file names, image
descriptions and a PDF's metadata are each inside `untrusted_text`,
beside the author and kind. A host keeps one attachment's text in memory
for at most five minutes to page it, and core checks the Read role, the
room, mentions-only and the same file again before any later window
leaves. `document_send` sends markdown on a person's long-form path
(envelopes.md E10): text when it fits, else the excerpt over the whole
file, held whole for the sponsor. Source: ARCHITECTURE.md §6;
`core/src/agents/host/text.rs`, `core/src/document/pdf/text.rs`,
`cli/src/mcp/attachment_text.rs`, `cli/src/mcp/document.rs`.
