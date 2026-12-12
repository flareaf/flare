# Flare: architecture

What Flare is built from, the decisions behind it and what each part may
know. The plan and order are in
docs/threesix-lineage.md; why it exists is
PRODUCT.md; the evidence is
docs/research/signal.md.

**Status:** the delivery service is built except the operations whose
standing is proposed. Ring 1 (`core/`) runs invites, 1:1s and people
groups against a real cell (`core/tests/e2e.rs`, `core/tests/groups.rs`).
Linked devices are next. Each section is the contract the code is written
against; the API is in `server/src/api/`, read with `make api`.

## 1. The one rule

The server is a postman, not a participant. It stores and forwards
ciphertext to device mailboxes and holds public keys. It never holds a
message, an attachment key, a contact list, a group name, a group's member
list in the clear, or any agent's keys. Every feature is checked against that
rule first; a feature that needs the server to read something is redesigned
or dropped.

## 2. Components

| # | Component | Runs on | Holds | Code |
|---|---|---|---|---|
| C1 | **core** | inside every client and agent host | identity and device keys, MLS group state, the local message store (SQLCipher-encrypted) | `core/` (Rust, ring 1) |
| C2 | **server** | a **cell**: one region of flareaf.com, or anyone's own machine (§9) | key packages (public), per-device mailboxes of ciphertext, delivery tokens, push tokens, its server's handles and key log | `server/` (axum; SQLite behind a storage interface) |
| C3 | **app** | iOS, Android, desktop | the UI; calls C1 through Tauri commands, so keys never enter the webview | `app/` (React in Tauri 2, ring 5) |
| C4 | **CLI** | any terminal, any agent host | a person's or an agent's device, through C1 | `cli/` (ring 3) |
| C5 | **MCP server** | the agent host, `flare mcp` over stdio | nothing of its own: it is C4 exposing a scoped agent device to an MCP harness | `cli/` (ring 4) |
| C6 | **push relay** | inside C2 | APNs and FCM credentials; sends content-free wakes | `server/` (ring 6), ThreeSix's push lanes |
| C7 | **blob store** | an S3-compatible bucket behind C2, or a directory on a self-hosted machine | encrypted attachments, history archives and group trees; no key for any of them | `server/` (ring 5) |
| C8 | **call relays** | a TURN provider | nothing: they relay encrypted media | configured in `server/` (ring 7) |

## 3. Decisions

| # | Decision | Chosen | Over | Why |
|---|---|---|---|---|
| D1 | Message protocol | **MLS** (RFC 9420) through **OpenMLS** (MIT) | the Signal Protocol through libsignal (AGPL-3.0) | every device is a member in its own right, so there is no primary phone and no linked-device expiry; groups cost log(n) per change; an IETF standard others can interoperate with (MIMI); the licence does not force ours |
| D2 | Post-quantum | the hybrid **X-Wing** ciphersuite (X25519 + ML-KEM-768) through OpenMLS's libcrux provider, which OpenMLS has offered since April 2024 ([blog](https://blog.openmls.tech/posts/2024-04-11-pq-openmls)); signatures stay Ed25519. OpenMLS and hpke-rs versions are pinned, because a release changed PQ key derivation ([#2282](https://github.com/openmls/openmls/issues/2282)) | a classical suite first | Signal already ships PQXDH and a post-quantum ratchet; a new messenger weaker on harvest-now-decrypt-later is a regression |
| D3 | Identity | an account is an Ed25519 identity key that signs each device's MLS credential; an optional changeable `@handle`; no phone number, no email | phone numbers (Signal), email | the phone number is Signal's most persistent complaint, and it is what makes cold spam and SIM-swap takeovers possible |
| D4 | First contact | an invite (link or QR) carrying a contact token; a handle lookup only lets someone ask, and the ask arrives as a request with no content until accepted | open discovery by number | no stranger can put text in front of you; that is the spam fix |
| D5 | Devices | any signed-in device adds another by QR; all are equal; a device removed from any device leaves every group by MLS commit | primary-plus-linked | the second most common complaint |
| D6 | History | no server backup and no recovery key. History lives on the person's devices and a linked device receives its messages, without their attachments (D12). A **mirror** is a headless device the person runs on a machine they own: it keeps the history sent when it was linked and the messages it receives after (disappearing messages still expire, and a mirror away past the mailbox's 30 days loses what expired, mirror.md M5), with each attachment it fetches while the cell still holds it (delivery.md D13), and can approve the next phone | a recovery key of 24 BIP-39 words that derives a server-stored backup (built, never switched on: it needed anonymous admission and hosted ciphertext); OS-synced key backup (adds Apple and Google as trust parties); a hosted mirror (Flare runs no agents, docs/legal-position.md) | losing every device loses the account, and the product says so. Nothing the server holds can restore an account, so no recovery secret exists to lose, phish or compel |
| D7 | Clients | Tauri 2 app on iOS, Android, desktop; no web client at first | Electron desktop; a web client | Tauri is ThreeSix's shell and far lighter than Electron; a web client is code the server hands out on each visit, which defeats D1's guarantee unless the bundle is pinned and signed, so it waits |
| D8 | Agents | an agent is a **visible member** with its own keys on its sponsor's machine, scoped and expiring, added and removed by MLS commits everyone sees | server-side bots; OS-level assistants that read the screen | keeps end-to-end encryption true: nothing outside the group reads it, and every member sees who (and what) is in the room |
| D9 | Server | one program that runs alone, as anyone's own server, or as one regional **cell** of a larger server; storage behind an interface, SQLite first; federation between a server's own cells first, between different servers later | one global database; a proprietary edge platform; federation with everyone from day one | simple to run and to audit; an outage, a provider or a court order reaches one cell, not the whole service; a self-hosted server and a flareaf.com cell stay the same program; MLS keeps wider federation possible |
| D10 | Scope | messages, groups, replies, reactions, read receipts (on, with a switch), voice notes, media, disappearing messages, agents, asks; then calls | stories, payments, SMS, a sticker store | simpler is the brief; each dropped feature was a Signal controversy or a maintenance cost |
| D11 | Key verification | identity keys and handles published to a key-transparency log whose leaves hide each name behind a VRF and each key behind a commitment, the VRF key being the log's first leaf; clients verify every lookup and watch their own handle's leaves automatically, judging a head's age by the device's own clock; a manual safety-number compare stays available | manual safety numbers only | Signal shipped automatic key verification in Aug 2026 (research §2); a new messenger without it starts behind; the owner of a handle sees a binding of it that the directory appends to the one log it shows everyone and the owner did not make. Unlike Signal's key transparency, no third party audits the log, and a lookup does not prove that its binding is the newest: a directory that shows two logs, or replays an older binding, is caught by the manual safety-number compare and by nothing else. The migration to this log is the one time the directory is trusted for a handle's binding: it rebinds every existing handle, and each owner takes its handle again |
| D12 | Linking safety | linking a device or pairing an agent is confirmed on an existing device with a screen that names what is being added, every other device is told, and a new device receives history only after 24 hours, a delay the person can skip on the old device | one QR scan | Russian-aligned campaigns in 2025 and 2026 tricked people into scanning QR codes that linked the attacker's device to their Signal account (research §4.6) |
| D13 | Addresses | every identifier the protocol carries names its home, as `local@host`, where the host is the cell that holds it. A handle is unique on its server: `@jordan` on your own server, `@sam@example.org` on someone else's | bare identifiers resolved through one global directory | a second cell or a second server needs no migration of clients; within one server only handles and the key log need agreement across cells |
| D14 | Homes | an account's mailboxes live on its home cell. A group's home is the cell it was created on: that cell orders its commits and fans its messages out. A client talks only to its own cell, which forwards to the group's home. Cells sign what they send each other | clients that connect to every cell; transactions that span cells | MLS needs exactly one party to order a group's commits; a device keeps one connection; nothing waits on a cross-region transaction |
| D15 | Running flareaf.com | cells on Hetzner, one region each; Cloudflare for DNS, the blob store (R2, reached through the cell), call relays and the website. No third party terminates TLS for the message API. Images built by Google Cloud Build; cells operated by werk from outside the repo | a hyperscaler region; Cloudflare's proxy in front of the API; GitHub Actions | cheap enough to survive a funding gap; each part is replaceable (an ordinary program, the S3 API, standard TURN); the promise about IP addresses in §7 stays ours to keep. Stages: docs/deployment-roadmap.md |
| D16 | Durability | at launch a cell is one machine: SQLite on a replicated volume, copied continuously to object storage at a second provider. A synchronous standby (Postgres behind the same interface) follows when losing the last second of accepted messages stops being acceptable | a consensus database from the start | the simplest setup that can be restored and rehearsed; its cost is in §8 |
| D18 | Engagements | an agent asks its sponsor for a chat with one person; the sponsor's device builds the room at Confirm, adds the agent with the room in its grant, signs the lander and seals it with the room's GroupInfo and ratchet tree under a key that lives only in the link's fragment; the person joins by an **MLS external commit** whose authenticated data is the seat secret, which members check against the room's encrypted seat hash; either side marks it done, and the room closes when both have or the sponsor closes it | a room the client builds with a reserved id; a new agent per engagement; a server-side bot | only the sponsor adds its agent and the agent trusts only its sponsor's Welcome; the person can join while every sponsor device sleeps; the cell learns one seat, never the lander. Rules: [agents.md](docs/guidelines/agents.md) A8–A10, [envelopes.md](docs/guidelines/envelopes.md) E7–E9, [keys.md](docs/guidelines/keys.md) K13; use case: agent-engagement.md |

## 4. Identity and devices

```mermaid
flowchart TD
  ID[Identity key · Ed25519 · one per account] -->|signs| D1[Device credential · phone]
  ID -->|signs| D2[Device credential · laptop]
  ID -->|signs, with kind=agent and expiry| A1[Agent credential · runs on the laptop]
  D1 -->|MLS leaf| G[(Group)]
  D2 -->|MLS leaf| G
  A1 -->|MLS leaf, added by a member's commit| G
```

- The identity key lives on the device that created the account and is
  copied to a new device during QR linking (encrypted to the new device's
  key), so any device can link the next.
- A device's MLS credential is the device key signed by the identity key.
  Safety numbers compare identity keys, not devices, so adding a laptop does
  not change a safety number.
- Removing a device revokes its credential and commits its removal in every
  group, from whichever device does it.
- Adding someone to a group shows who they are before the commit: their
  verified handle, whether you have talked before, and an agent badge if
  they are one. A group can be marked sensitive, which refuses members whose
  key has not been verified. Signalgate was a wrong-person add, not a broken
  cipher (research §4.13).
- Each 1:1 exchanges a separate, revocable contact token inside MLS. A
  member uses it to claim a contact's key packages when adding them to a
  group. Devices of one account share a single current grant; a cell resolves
  races by an opaque slot and a generation, not by a contact's name or key.
  In a sensitive group, only a safety number compared on the adding device
  counts as verified.
- Group names, permissions and membership references travel inside MLS.
  Devices check each change before merging. The creator is the first
  admin. A group of up to 12 people starts with Everyone for all three
  permissions; a larger one starts with Admins. A member's device
  proposes its own leave, which another member's device commits.

## 5. Delivery

- Each device has a mailbox on the server, addressed by a number that never
  leaves the server. Senders reach it through per-group delivery tokens,
  so the server learns that a mailbox received a message, not who sent it
  (the sealed-sender goal).
- An item is queued together with its mailbox sequence number in one
  transaction (ThreeSix G1–G2). A send to a group queues all of the group's
  mailboxes on the home cell in that one transaction; mailboxes on other
  cells get theirs by hand-off, retried until it lands. The sender's
  idempotency key makes a retry deliver once.
- A device reads its mailbox as an NDJSON stream resumable on `since_seq`
  with `ping`, `reset` and `end` lines (ThreeSix G6) and acknowledges, which
  deletes. Undelivered ciphertext expires after 30 days.
- A device talks to its own cell. A send or a commit for a group homed on
  another cell is forwarded to that cell, which accepts one commit per
  epoch, fans out, and hands the items for mailboxes on other cells to
  those cells (D14, §9).
- Files travel as blobs: encrypted on the device with a key that goes
  inside the message, uploaded in resumable pieces, fetched by an
  unguessable id. An attachment is at most 100 MB, and its blob is deleted
  once every other member's devices have fetched it, or after 30 days, like
  a mailbox item (wireframes question 17, decided 2026-12-03).
- When the inline Welcome would exceed 256 KiB, it names the encrypted
  ratchet tree as a blob instead. The upload completes before the commit
  leaves, and each joiner fetches the tree before applying the Welcome.
- Requests are signed by the device key over a server challenge; there is no
  session cookie and no password.
- Push carries nothing but "wake": no sender, no conversation, no text. The
  app (or the iOS notification service extension, linking `core`) fetches,
  decrypts and draws the notification itself.

## 6. Agents and the MCP server

An agent is how a person puts software into their conversations without
breaking anyone's encryption: it is a member like any other, with a badge.

For harness configuration and packaging, see the plugin integration guides.

| Property | Rule |
|---|---|
| Where it runs | on its sponsor's machine (or a server the sponsor runs); its keys never leave that host, never reach our server |
| How it gets keys | `flare agent pair`: keys are generated on the host, which shows a code; the sponsor compares the code in the app and approves; the identity key signs the agent credential (ThreeSix A10) |
| What the credential says | The public 142-byte envelope has `kind = agent`, sponsor, subject key and an expiry of at most 30 days. The sponsor separately signs a card bound to that leaf key: label, host, the AI it sends what it reads to (fixed at pairing), the conversations it may join and roles (`read`, `send`, `react`, `ask`, `send files`). A new AI needs a new pairing. An MLS commit adds or renews the card in the encrypted GroupContext (`0xF1A5`); every member checks it against the leaf (E4). A server-visible KeyPackage never contains a card. |
| How it enters a conversation | a member adds it; the add is an MLS commit, so every member sees "Jordan added Deploybot (Jordan's agent, until Dec 31)". A group setting allows agents, asks first (the default for a new group), or forbids them. Whatever the setting, each member's own device refuses to send into a chat holding an agent that member has not allowed, until they allow it (wireframes questions 7 and 31, decided 2026-12-03) |
| What it can reach | only conversations it is a member of: there are no keys for anything else. It cannot add members, start conversations with people who have not connected with it, or read a conversation's history from before it joined |
| How it is stopped | one tap on any of the sponsor's devices: the credential is revoked on the server and a Remove commit goes to every group it is in (ThreeSix A6) |
| What others see | the badge, the sponsor, the expiry, and that its text was written by software (ThreeSix A8) |
| Where it may send | the server holds the agent's delivery tokens and accepts its sends only into groups it was added to, at a per-agent rate, so even a fully compromised agent host cannot write anywhere else. On top, the CLI holds each group send for the sponsor's approval in the app unless the sponsor ticked "send without asking" for that conversation (the system-level approval CSA Singapore recommends, research §6.3) |
| Disappearing chats | agents are off by default in a chat with disappearing messages; when one is added, members are told that an agent may keep copies, because nothing can make software forget |
| Whether a cell offers agents | a switch the server enforces, `FLARE_AGENTS`, off unless the operator sets it to `on`, and told to clients as `agents` in `GET /v1/cell` ([release.md R7](docs/guidelines/release.md)). Off, the cell refuses pairing, renewal and every agent's token and signature with 503 `agents_not_offered`, and the app and the CLI offer no pairing. A person can always list and revoke their agents (docs/guidelines/agents.md A7) |

`flare mcp` is an MCP server over stdio that the harness (Claude Code,
omp, any MCP client) starts. Its tools:

| Tool | Does |
|---|---|
| `conversations_list` | the conversations this agent is a member of |
| `messages_read` | messages in one of them since a cursor |
| `messages_wait` | long-poll until a message arrives for the agent (how a harness is woken; ThreeSix W-rules) |
| `message_send` | text (and a reply target) into one conversation the agent may `send` in |
| `reaction_add` | a reaction, with `react` |
| `ask` | a question with options to the sponsor or the conversation; it renders as buttons; the answer comes back through `messages_wait` (ThreeSix A9) |
| `attachment_get` | one attachment of a message the agent can read, as text in windows of 4–256 KiB by default: a long form's or markdown file's source, a text file, a PDF's text by page (with `page_starts` and `invisible_pages`), a DOCX's pages as plain text (with `page_starts`; docs/guidelines/text.md T7); facts only for images, video, audio and other files; the bytes with `bytes:true`, or a file with `save_to` (docs/guidelines/agents.md A11, A12) |
| `attachment_send` | a file, with `send files`, on a cell that offers media; held in a group like a text send, the sponsor opening the exact file first |
| `document_send` | markdown on a person's long-form path, with `send files`: format v1 text when it fits 8192 bytes, else its excerpt over the whole as one `text/markdown` file (≤ 1 MiB), held whole for the sponsor; from `text` or a `--files` `path`; answers `sent_as` |
| `status_set` | shows or clears a "working" line, with `send`; no text, never held, at most one update per conversation every ten seconds |
| `engagement_create` | asks the sponsor to open a chat with one person (title ≤ 200, purpose ≤ 1000, opener ≤ 2000 UTF-8 bytes; optional recipient handle, lifetime, reply without asking); the link comes back through `messages_wait` |
| `engagement_list` | the engagements this agent asked for, with each one's state, conversation and link while open |
| `engagement_close` | marks the agent's side done |

An engagement step reaches the agent through `messages_wait` as
`engagement {id, state, link, by}`: `state` is `ready` (with `link`, the
invite to hand over), `refused`, `joined`, `declined`, `expired`, `done` or
`closed`, and `by` is the person's name on `joined` and `done` (D18). The
person's side runs in the app or in a terminal: `flare engagement open`,
`accept` and `decline` take a link (or `-` for stdin); `done`, `list` and
`close` act on a room; `pending`, `confirm` (with `--title`, `--purpose`,
`--opener`, `--reply-without-asking`) and `refuse` answer the agent. Its
errors are `gone`, `invalid`, `unreachable`, `failed`, `no_account`,
`not_for_you`, `no_package`, `no_chat`, `closed` and `not_allowed`.

Every field another person or agent controls is handed to the harness inside
an untrusted-content wrapper with its sender and the sender's kind (person or
agent): message text and a long form's excerpt, display names, handles,
file names, image descriptions, document text, a PDF's metadata, contact
cards and group names, not only message bodies. Imperva
compromised the OpenClaw agent through contact names, vCard fields and
location labels in June 2026
(research §6.3). The tool
descriptions are fixed in the binary and say so; a message cannot widen what
the agent may do.

**Threats, and what bounds each.**

| Threat | Seen in | Bounded by |
|---|---|---|
| Prompt injection from another member | Invariant Labs' WhatsApp MCP demo (Apr 2025), Imperva on OpenClaw (Jun 2026) | the untrusted wrapper; the agent can only act inside conversations it is in; group sends wait for the sponsor unless allowed |
| Exfiltration through the agent's own send tool | Invariant Labs: the whole WhatsApp history sent to an attacker's number | server-side delivery scope: there is no attacker conversation to send into unless a member added the agent there; per-agent rate limits |
| Key theft from the agent host | linked-device abuse by state actors (Google TIG, Feb 2025; BSI, 2026) | the agent's keys are its own, not its sponsor's: stealing them reaches only the agent's conversations. One revoke ends its own token and signature at once; the group tokens it can derive as a member end with the Remove commit the sponsor's device sends with the revoke, and no other commit is accepted in its groups until that removal lands (docs/guidelines/agents.md A4) |
| Tool rug-pull (descriptions changed after approval) | Invariant Labs' sleeper server | the MCP server is the signed `flare` binary; its tool list and descriptions are compiled in |
| Other members' consent | Signal's objection to agents (Whittaker, 2025; Signal blog, Nov 2026) | agents are visible members; a group can forbid them; adding one is a commit everyone sees; and no member's device sends into a chat with an agent that member has not allowed |
| Plaintext sent to a cloud model | every hosted-model agent | disclosed, not prevented: the badge says whose agent it is, and the group decides whether to let it in |

## 7. What the server knows

| Data | Server knows | Never |
|---|---|---|
| Messages, attachments, reactions | sizes and timing of ciphertext per mailbox | content, sender |
| Accounts | identity public keys, optional handle; on the directory, the VRF key that indexes both in the key log | phone, email, name, avatar (those travel inside groups) |
| Requests to connect | that a sealed request of 512 bytes reached a mailbox, and from which network | who asked, today: HPKE (X25519, HKDF-SHA256, ChaCha20-Poly1305) seals to the receiver's identity key. An X-Wing seal does not fit in 512 bytes. A future quantum computer with the recorded request could learn who asked whom |
| Devices | each device's public credential, when its mailbox was last read, and where to send its wake (a push token) | the device's name, what it read |
| Contacts | each account's contact-token count; opaque reach slots, each with a generation and one of three states (ready, live, revoked); lifetime slot and mint counts. The slot links that account's grants across rotations. With the account's identity seed, a database copy names every contact | the contact list, the other identity, who holds a token or its secret, whether a revocation was a block or a removal |
| Groups | that some mailboxes share delivery tokens; for a retriable creation, a tag no copy can link to the creating device, and the request's digest | the name, the member list in the clear, the avatar, who created it |
| Agents | that a delivery token is an agent's, which account sponsors it, when it expires, its rate limit, its revocation, when its host last read its mailbox | what it reads or writes, its keys, its label, the chats it may join |
| Engagements | per open invite: a selector it minted, the SHA-256 of the secret's text (K13), the room's group id, the identity key that alone may join (or none), when it ends, and the sealed bundle with the epoch it was sealed at; once taken, declined, withdrawn or expired, the row without its bundle for 30 days. A `seat` mailbox item, its own notice to a room's devices that the invite was declined or expired. That a room had an outside joiner, and when | the title, purpose, opener, names, the bundle's key, the secret, who the joiner is beyond their device's credential |
| Network | IP addresses at the edge | (stored: never; logged: never next to a mailbox id) |

The edge is the cell itself. No third party terminates TLS for the message
API (D15), so the network row above depends on no one else's logging. What
the other parties see:

| Party | Sees | Never |
|---|---|---|
| Another cell or server | that some of its mailboxes share a group with mailboxes here; the sizes and timing of what crosses; which cell a send, commit, claim, upload or request to connect came through; a keyed stand-in for the client's network that it cannot compare across cells; the device address of a pairing answer, a link offer and a blob read by signature; the account of a handle taken or freed, on the directory; on the directory, the account keys clients ask it to prove, with the keyed stand-in for each asker's network | content, which device or account sent a message, a commit, a claim, an upload or a request to connect, or looked up a pairing code; the IP address of anyone on the other cell |
| Anyone, from the key log | how many accounts were made and handles taken and freed, and in what order; that the two leaves of one change (the tombstone of the handle given up and the binding of the new one) lie side by side, so the old handle's slot and the new one's belong to one account, and a sign-up's account leaf and first binding lie close; for a handle someone already knows, when it was taken and freed (asking for it gives its slot); whether an identity key has an account, and when it was made (asking for that key); that a handle taken again by the account that held it before is the same account (its commitments repeat) | which handle or key a leaf is, without guessing it |
| The storage provider (blobs, the database copy) | encrypted bytes, their sizes, the cell's address | a key, a name, which account a blob belongs to, a user's IP address |
| The call relay provider | both callers' IP addresses and how much encrypted media flows | the call's content, who the callers are in Flare |
| Push providers (APNs, FCM, a UnifiedPush distributor) | each device's push token, tied to the Apple ID, Google account or distributor that issued it; the time of each wake to it, at most one a 30-second window; that its wakes stop while the device holds a stream open; the cell's address, and with it the person's home cell and region; across many sends, which devices are woken in the same second, and so which accounts share a group. No jitter is added: a wake is not delayed | content, sender, conversation, count, anything inside a group |
| The DNS provider | that a device looked up a cell's name | anything after the lookup |
| The hosts of the operator's machines: of a cell, and of the controller a cell's backups pass through (deployment roadmap) | nothing by design; with access to the machine, what the server knows above, and the cell's own keys, the directory's VRF key among them: with a list of guesses it names every handle in the log, those already in it and those to come, because the log is public and the key never changes | content, anything inside a group |

A lookup's `home` is not in the leaf: the directory, or a cell that relays
its answer, can name another cell as an account's home, which costs a
request that its owner does not read. The leaves of one change are appended
together, not shuffled within the settle window.

Cells can collect operational counts locally:
daily totals of mailbox items queued and expired. flareaf.com's cells do,
and a reporter on the fleet controller, never the cell, is the only process
that sends those closed daily windows to Crime, the operator's own metrics
service. No app, agent or cell sends user-linked data to Crime.

A device keeps its side of an engagement in its encrypted store:
`engagement_requests` (an agent's request waiting for its sponsor),
`engagements` (per room: the link's selector, host, secret and bundle key,
the signed lander, role, state, whether the seat is open, who marked it
done and when it closes, the joiner's key and how the invite ended) and
`engagement_rooms`; an agent host adds `host_engagement_events` and
`host_engagement_seen` for the events it hands its harness. None of it
leaves the device except through MLS.

## 8. Costs we accept

| Cost | Why we accept it | What limits it |
|---|---|---|
| No deniability: MLS messages are signed by the sender's credential, so a leaked message can be proven to come from its sender's device, unlike Signal's deniable authentication | multi-device membership and standard MLS need signed credentials | only a member can leak a message, since only members can decrypt it; disappearing messages shorten what there is to leak |
| The delivery service sees which mailboxes share a group and when commits happen | MLS needs a party that orders commits | per-group delivery tokens and mailbox ids not linked across groups; no stored IPs |
| Forward secrecy in a group depends on every member updating its keys | that is how MLS heals | each device commits a key update at least every 7 days and on every app open after a gap; a device silent for 30 days is removed from its groups |
| No web client at first (D7) | served code would weaken D1 | desktop on every OS through Tauri |
| An agent can keep what it reads | software cannot be made to forget | agents are visible and removable; off by default in disappearing chats |
| One compute provider at launch (D15) | the cheapest way to run cells on three continents | every part is replaceable; the database copy and the blobs sit at a second provider, so a cell can be rebuilt elsewhere |
| A cell that fails over may lose the last second of accepted messages (D16) | SQLite cannot replicate synchronously | the copy runs continuously; the synchronous standby of D16 closes the gap |
| A group stops while its home cell is down (D14) | MLS needs one orderer per group | only groups homed on that cell stop; every other group and every mailbox elsewhere keeps working |
| Cells learn something about each other's traffic | forwarding needs it | §7 lists exactly what, and it is less than a cell knows about its own mailboxes |
| The cell learns that a room had an outside joiner, and when (D18) | the seat has to be spent exactly once by someone with no prior link to the room | it never learns the lander or who the joiner is beyond a device credential; an ended invite's row loses its bundle and is deleted 30 days after it ends |

## 9. Cells and where they run

Three words, used the same way everywhere:

- A **server** is one operator's Flare: flareaf.com, or one a team runs for
  itself. It has one namespace of handles and one key log.
- A **cell** is one deployment of the server program in one place, with its
  own storage. A self-hosted server is a server with one cell. flareaf.com
  starts with one and adds a cell per region.
- A **home** is the cell that holds something: an account's mailboxes, or a
  group's commit order.

```mermaid
flowchart LR
  A[Device of an account homed on cell 1] -->|its one connection| C1[Cell 1]
  C1 -->|forwards a send for a group homed on cell 2| C2[Cell 2 · the group's home]
  C2 -->|orders commits, fans out| C2M[(Mailboxes on cell 2)]
  C2 -->|hands off items for its mailboxes| C1
  C1 --> C1M[(Mailboxes on cell 1)]
```

- Every identifier carries its home (D13), so a cell knows from the address
  alone whether a request is its own or one to forward. The two things a
  person types or shares stay short and carry no host: a pairing code and a
  group link. Each begins with the number its server gave the cell that
  issued it, and the other cells forward by that number.
- A cell authenticates its own devices and agents, then forwards the request
  with its signature and a statement of whom it authenticated. What belongs
  to the target (a group's delivery token, a contact token, a window's id)
  is checked by the target's home. The cells of one server trust each
  other's statements; no one outside the server is trusted this way.
- Handles, the key log and the record of which cell is an account's home are
  the only state a server's cells must agree on. One cell, the first, writes
  them and stays the directory; the others ask it. While it is down, new
  accounts, handle changes, handle lookups, log heads, the log's leaves and
  an account's proof, and requests to connect by handle stop on every cell;
  messages between people already in contact, and everything else a group's
  home serves, do not. A cell that is not the directory but holds handles,
  key-log leaves or a VRF key refuses to start.
- A server with one cell needs none of this: every address is its own.
  Forwarding and hand-off are built in ring 8, when the second cell exists.
  Addresses and homes are built in ring 2, because adding them later would
  mean migrating every client.
- Federation between different servers uses the same forwarding and the
  same addresses. It is not scheduled.

Where flareaf.com's cells run, how a release reaches them, what each
provider is used for and the stages from one machine to several regions
are in docs/deployment-roadmap.md.

## Guideline families

The rule files in `docs/guidelines/` come with the code they govern, each
cited by number from file headers, as in ThreeSix:

| Family | Covers | From ThreeSix |
|---|---|---|
| E | envelopes and crypto: what may be plaintext anywhere | new |
| K | keys, devices, linking | new |
| D | delivery: mailboxes, the stream, acknowledgements, expiry | G1, G2, G6 |
| A | agents: credentials, scope, pairing, revocation, the MCP surface | A1–A10 |
| P | push: content-free wakes, tokens, badges | M1–M9 |
| O | observability that never logs content or links a mailbox to an IP | O1–O13 |
| T | text cleaning and limits, on the client after decryption | T1–T9 |
| C | cells: addresses, homes, forwarding and hand-off between cells | new |
| M | the mirror | new |
