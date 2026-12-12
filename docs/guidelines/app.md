# App foundation (F)

Applies to the React webview and Tauri shell. DESIGN.md
owns the visual language; the wireframes own
screen structure and copy. [ARCHITECTURE.md §2–5](../../ARCHITECTURE.md#2-components)
owns the native boundary and delivery protocol.

**F1. Use one design system.** Compose screens from `app/src/design`. Use
`Notice` for actionable failures, field errors for user-editable values,
and for asynchronous work `Loading` (a screen's first read), a loading
`Button` (it keeps its label and says its wait through `busyLabel`),
`ListRow` or `Switch`, `Status` (a wait with no control of its own, and
what came of it) or `Progress` (a measured transfer); say any other wait
that can outlast a moment aloud, in words, once. Never write a "Loading…"
line, spinner or bar by hand (DESIGN.md, Loading and
Progress). `pnpm check` runs `app/scripts/check-loading.ts`, which fails on
a private spinner, a looping animation, a second progress bar, a loading
Button that renames itself, or a progressive sentence drawn by hand. Keep
the last usable view visible during reconnect. Check both themes, small
screens, large text, keyboard focus, safe areas, and reduced motion in the
actual webview.

**F2. Keep the bridge narrow.** React renders presentation data and sends
user intent through named Tauri commands. Rust owns account and device
keys, the OS keychain, the local encrypted store, and
all delivery requests. Keep these secrets, bearer grants, wire payloads
and network clients out of the webview. Only the person's own invite or
this device's live link may be displayed as a QR and copied or shared on
request ([envelopes E3](envelopes.md)). A received contact or device code
passes to `inspect_code` or `inspect_link_code` once; the screens keep only
the opaque handle and display data. Approval takes only that handle: the
joining name comes from the reviewed code and the approver name from the
approving device. A link that opens the app is read natively and reaches
the webview as `flare://code-opened`, never as raw text. Grant individual
commands to the bundled main window only. Keep production CSP local (IPC
is not an API connection); use the separate Vite policy only in native
development.

The one exception to "renderers never parse untrusted bytes in the
webview" is a PDF, drawn by PDF.js (legacy build only) in one dedicated
worker under `worker-src 'self'`, and only after core has read the file
and found it unencrypted (task 26). Every document opens with one frozen
option set (`app/src/documents/pdf/engine.ts`): bytes through a range
transport over the media scheme, never a URL; no XFA, scripting, wasm,
system fonts or hardware acceleration; fonts, CMaps and the two non-wasm
decoders from the app's own origin; a password prompt ends the load. No
form layer or viewer component is mounted, and the build refuses the
sandbox, QuickJS, viewer, other builds, wasm and ICC profiles
(`build-profile.ts`). A runtime probe draws a bundled page once per run;
where it fails (WKWebView before iOS 18, Android WebView before Chrome
125), a PDF stays a file card with its page count, cover and Save a copy.
The worker ends 30 seconds after the last PDF surface closes.

**F3. Make the recovery action part of each state.** Map transport and OS
failures to typed app outcomes in Rust. Render reviewed, actionable copy
in React. Map by operation and stable protocol fields, not by matching
HTTP `Problem.detail`. Keep raw responses, exception text and stack traces
out of the UI and diagnostics. An unknown result is not success; present
an actionable safe failure, not an empty account or chat list.

| First-run state | Person sees / can do | Authority and invariant |
|---|---|---|
| No local identity | Create an account or link this device from an existing one | A successful keychain lookup found no identity. Merely showing Welcome does not open a link window. |
| Keychain locked | Unlock, then retry | Inaccessible is not absent. Do not create or replace an identity. |
| Creating locally | Setting up: Securing this device | Generate and persist once in Rust; name and photo stay local until sent inside a chat. |
| Publishing | Setting up: Connecting to Flare, then Still connecting after 2.5 seconds | Use the saved device and identity; an in-flight request is not success. |
| Publishing interrupted | Keep the keys; retry publishing, also on the next launch; after three failures in a row, whatever the outcome, Start over asks, then erases this device and returns to Welcome. Its question says an account a lost reply made at the cell stays there empty and unused, and that nothing written was sent; never that nothing was published | After restart, reconcile a possibly accepted request using the same device key and credential bytes. A timeout or `409` is not confirmation and must not create another identity. Read the account again before erasing: only an unpublished one may go. After a failed erase, stay only if it is still unpublished; otherwise route from what is left |
| Waiting to link | Show your code, then review the offering account and enter the comparison from the other device | An offer is not consent. Expiry and cancellation end the attempt. A restart before confirmation requires a new code; after consent it can resume publication. |
| Registered, loading chats | Load local chats; show reconnect if needed | Distinguish a failed or unfinished load from a successful empty result. |
| Registered, empty | No chats yet | The local chat query succeeded and returned zero results. |
| Device access lost | Keep this device's history; retry access or separately confirm local erase | The bound cell refused fresh, correctly signed checks. This does not prove MLS removal or erase the local store. |

These are wireframes 1.1–1.3 and
2.2. `core/` builds
them: `create_keys` writes the keychain item first and nothing else unless
it holds, then the store and the key packages; `publish_account` signs the
registration with the device key, and a retry after a lost answer gets the
same device back (`core/tests/e2e.rs` loses that answer through a proxy,
restarts and checks). Storybook exercises every state with fixtures; the
installed app never creates a fixture account or routes to fake chats.
A received item is acknowledged only after it is stored with the MLS state
it advanced ([delivery D2](delivery.md)).

During signup, `check_handle` previews availability without an account.
Only `take_handle`, after successful publication, claims it and checks
the key log. If the take fails, the account still opens and Chats points
to Settings → Profile. The display name updates through encrypted chats;
neither the availability probe nor the claim contains it.

**F4. Log only what support needs.** Start with local structured diagnostics
for explicit actions: a closed operation, a closed outcome and elapsed
milliseconds. Expand the allow-list with the operation that needs it.
Never include content, names or handles, IDs for people/devices/chats,
addresses, URLs, tokens, key material or raw errors—even in debug builds.
Do not add automatic upload, crash reporting or analytics to the app. See
measurement rules for separate synthetic probes.

**F5. Prove native behavior separately from presentation.** `make check-app`
checks React, assets and the Storybook build; `make check-native` checks the
Rust bridge, including success and failure against loopback fixtures. Git
hooks and Cloud Build run both lanes. For native UI changes, also launch
the shell; an iOS simulator check exercises its webview, not an ordinary
browser. Use synthetic data in Storybook and in captures.

**F6. One contract for the bridge.** Every command and event is declared
in `app/src/bridge/types.ts`, implemented in
`app/src-tauri/src/bridge/` by area as a call
into `core`, listed in `build.rs` and `lib.rs`'s `generate_handler!`, and
granted by name in `capabilities/main.json`; they change together. The
commands: `get_account`, `signup_server`, `use_server`, `create_keys`,
`publish_account`, `get_profile`, `set_profile`, `check_handle`,
`take_handle`, `drop_handle`, `list_chats`, `list_messages`,
`message_window`, `mark_seen`, `send_message`, `draft_text_view`,
`retry_message`, `search`,
`react_message`, `reaction_actors`, `forward_targets`, `forward_message`,
`delete_for_me`, `edit_message`, `retract_messages`, `set_timer`,
`set_notify`, `set_chat_mute`, `set_saved`, `set_pinned`, `list_references`,
`load_draft`, `store_draft`, `commit_chat_draft`, `revise_failed_text`,
`get_invite`,
`reset_invite`, `inspect_code`, `accept_invite`, `take_opened_code`,
`connection_status`, `get_platform`, `age_gate`, `ask_age_range`,
`declare_adult`, `server_info`, `list_contacts`,
`lookup_handle`, `ask_handle`, `list_requests`, `accept_request`,
`ignore_request`, `block_request`, `get_contact`, `dismiss_key_change`,
`safety_number`, `mark_verified`, `unmark_verified`, `create_group`,
`group_candidates`, `group_info`, `add_members`, `remove_members`,
`leave_group`, `set_group_settings`, `list_devices`, `remove_device`,
`relink_device`, `open_link_window`, `get_link_state`, `confirm_link`,
`cancel_link`, `inspect_link_code`, `offer_link`, `history_state`,
`send_history`, `list_notices`, `dismiss_notice`, `get_copies`,
`dismiss_copies_nudge`, `erase_device`,
`delete_account`, `block_contact`, `unblock_contact`, `list_blocked`,
`report_contact`,
`get_privacy`, `set_privacy`,
`get_notifications`, `set_notifications`, `allow_notifications`,
`skip_notifications`, `take_opened_chat`, `get_push_route`, `set_push_route`,
`start_call`, `answer_call`, `send_call_signal`, `call_state`, `end_call`,
`mark_call`, `active_call`,
`list_agents`, `find_pairing`, `answer_pairing`, `pairing_details`,
`approve_pairing`, `refuse_pairing`, `renew_agent`, `revoke_agent`,
`needs_you`, `approve_send`, `decline_send`, `answer_ask`, `send_ask`,
`set_agent_setting`, `chat_agents`, `add_agent`, `remove_agents`,
`media_begin`, `put_chunk`, `media_finish`, `cancel_intake`, `send_media`, `cancel_media`,
`download_attachment`, `set_network`, `save_attachment`, `forward_media`,
`chat_media`, `media_view`, `storage_usage`, `clear_chat_media`, `media_prefs`,
`set_media_prefs`, `set_profile_photo`, `set_group_photo`, `open_chat_link`,
`send_my_card`, `accept_card`,
`agent_consent`, `find_mcp_apps`, `connect_app`, and `sign_out_app`.
The twenty events: `flare://chats-changed`, `flare://engagements-changed`, `flare://messages-changed`,
`flare://messages-removed`,
`flare://members-changed`, `flare://references-changed`, `flare://connection`,
`flare://code-opened`,
`flare://progress`, `flare://account-notice`, `flare://devices-changed`,
`flare://agents-changed`, `flare://needs-you-changed`, `flare://link-window`,
`flare://key-changed`, `flare://privacy-changed`, `flare://server-info-changed`,
`flare://requests-changed`, `flare://call-changed`,
and `flare://chat-opened`. A notification open is a pulse naming only the
local chat; `take_opened_chat` consumes the one retained activation, which
adds `messageId` only for an ordinary local message notification's body
tap. The native notification API has no webview
permission. A membership event
names the chat to refresh; a key-change event names only the local contact.
A references event names only the chat whose pins changed; it never sends
a message again.
Message removal carries only the chat id and the removed message ids.
The privacy event makes screens re-read the account's current preferences.
Account notice and link window events name only the local notice or attempt.
Device, agent, needs-you and request invalidations carry no payload.
The call invalidation carries its local id only. One webview owner drains
`call_state`. An incoming offer is released by `answer_call` after the
person accepts, not by a ringing preview. SDP, ICE candidates, relay
credentials and call identifiers never enter diagnostics.
The phone-only audio plugin can request or release the call's temporary
speaker route. It does not take audio focus or change the system mode.
Earlier Android versions keep the system route rather than changing it
for other apps. The bridge reports the request outcome, not hardware state.
After `flare://server-info-changed`, read feature gates with
`server_info {cached: true}`; this never connects to the cell.
Progress gives a local transfer id and counts, not a key, URL or path.
Transfers count sealed bytes. Rust serializes each result as a closed
union tagged `status` (or `kind`, `state`, `os`); the client (`shapes.ts`)
turns a rejected call or an unknown tag into the command's failure outcome.
An opt-in feature's commands (link previews, progressive video) exist only
in the build that offers it, so no cell switch adds one to a baseline build.

The private build's preview commands (release.md R9; envelopes.md E11)
live in `bridge/private_previews.rs`, are handled in front of the app's own
handler only under the native `private-link-previews` feature, are granted
only by `capabilities/private-previews.json` through
`tauri.private-previews.conf.json`, and have their own contract
(`contract.private-previews.gen.ts`, `check-bridge.ts --profile private`);
the baseline lists never name them. No command takes an address, a method,
a header or bytes for the webview to send: `prepare_link_preview` names one
link of the shown draft and contacts nothing, `generate_link_preview` asks
the person natively (the exact origin and address, that the site learns
their IP address and the time, that no preview is needed to send) before
the one request, and only the draft's own commit, `commit_draft_preview`,
spends a ready handle. Pasting, showing, reading, copying or hiding a link
or a card makes no request, and a card draws local words and at most one
local `data:` JPEG, never a remote resource. The webview reaches all of it
through `src/previewSlot.ts`, which only the private Vite profile fills.

`report_contact` accepts local contact and message ids, blocks the contact,
and hands core's validated draft directly to the native mail opener. The
webview receives only a status and, if the opener fails, the validated
recipient. The draft and its URI never cross IPC or enter diagnostics.
The generic policy-page opener stays HTTPS-only. Signing out and erasing
after loss of access clear only this installation. Deleting the account
is separate. All exclude desktop host discovery and connection while
cleaning this profile.

The desktop host keeps pairing secrets in native code. Only the
person-requested command for another MCP client exposes its local CLI
invocation; it contains no token or pairing code. Two checks hold this: the shell's
`tests/contract.rs` renders an example of every variant of every result and
event payload into `app/src/bridge/contract.gen.ts` and fails when the
committed file differs (`FLARE_WRITE_CONTRACT=1` rewrites it), so `tsc -b`
fails until `types.ts` matches; the same test reads each command's parameter
names from its `#[tauri::command]` signature into `params`, camelCased as
Tauri keys them, and `tsc -b` fails until each command's `args` names exactly
those (`app/src/bridge/params.ts`), because Tauri ignores a key Rust does not
declare; `app/scripts/check-bridge.ts` (in
`pnpm check`) fails unless each command's known tags equal its examples'
and the command lists agree across the four places.

A chat shows its messages in the order this device learned of them: mine
when queued, a received one when its mailbox item is stored (the cell's
order). That is causal on one device and immune to clock skew; `at` is
only the time label, and the chat list follows each chat's newest arrival.
A chat opens on `message_window {chatId, anchor, limit?}` at `latest`
(50 rows by default, at most 200), even with unread history, and pages
with `before`/`after` the opaque cursor at a loaded edge. It answers a
bounded window at a tagged anchor (`latest`, `first_unread`, `around` an
exact id, `before`/`after` an opaque cursor) with `older`/`newer` edges
(null at an end), `firstUnreadId` and `tailCursor`; a missing, deleted or
expired target is `unavailable` and an unknown cursor fails, never the
latest rows; `order` places a message among the ones shown. The app holds
one contiguous window: past three pages it gives rows back at the far
edge, never the rows on screen, and keeps the cursor it reclaimed. A new
selection replaces the window instead of joining it, and an answer to an
older selection is dropped. `list_messages` stays for explicit read-only
callers (report evidence).
Only `mark_seen {chatId, messageId, cursor}` reads: it moves the marker
through the exact rendered row seen, by that row's own `cursor`, never
further; a moved row is `not_found` and not retried. Only the CLI reads a
whole chat. Unread counts and last messages come from the store's
query. `flare://chats-changed` names the list and the
screen asks; `flare://messages-changed` carries each new or changed message
whole (local IPC, text already shown), merged by id.
A chat's unused height sits above its messages, so a short chat ends at
the composer, consent card or closed notice, in one scrolling body that
screen readers meet oldest to newest, notices first. Within 80 CSS px of
the true tail the chat follows its newest message; a deliberate scroll
away reads, and only a deliberate return or a jump follows again. While
reading, the row at the top stays within a pixel as pages load, rows
resize or expire, messages arrive and the composer or keyboard moves, and
Back from a drilldown keeps that place. Jump to latest, with the chat's
unread count from native, and First unread, when native's first unread
row is outside the loaded window, sit in their own strip between the
scrolling body and the composer, never over a row. First unread opens a
window at that row; the "New messages" divider stays before the row that
was first unread when the chat opened. Only this person's own new send
(text, media, voice, a contact card or an ask) returns to the latest; an
edit, a retry, a held ask or another device's message does not. A jump or
a restored place reads nothing by itself: after a jump nothing is marked
until the reader scrolls, reaches a row with the keyboard, or returns to
the chat. The webview marks only the newest row of an unbroken run, from
native's first unread, whose bottom edge it had on screen (a row taller
than the screen once the reader scrolled from its top to its end) in the
visible, focused foreground chat with no dialog open, so a jump past
unseen rows never moves the marker. A search hit, a quote and a local
notification about one message open on that message through one shell
`openTarget(MessageTarget)` (saves and pins use it too; UC4 in
chat-ux-acceptance.md). It pushes a target view
over its source under a fresh entry (a warm notification tap too, over
whatever is in front, or over Chats when nothing is); the route stack,
not the target, keeps where it came from (tab, first row on screen and
offset, the control that opened it, the search). A covered source keeps
what was typed in it, but its sheet or dialog closes until it is in front
again; a drilldown that sends while covered (an ask queued after the tap)
leaves the stack, so Back reaches its chat at the latest, never a form
that would send again. Every quote opens by id,
its original here or not. The view asks `around` the id even when the
row is loaded, hides the rows from before it until its own window lands,
lands once on that exact row (in view, focused, one flash, a steady ring
with reduced motion, one announcement), and reads nothing until the
reader scrolls or reaches a row with the keyboard; a pointer pressing a
quote reaches nothing, and neither do the next or previous result or
Back, which puts the quoting row back at its offset. A missing, deleted,
expired or since-removed target shows "Message unavailable on this
device", never the latest rows or an old body, and "History is still
arriving" with Retry while linked history is incomplete, looking again
once it has arrived; Back, the results and the latest messages stay one
action away. A chat that leaves the list is asked about again, and a
denial clears its rows and closes its sheets.

Human text sent before formatting existed stays literal; agent text keeps
its headings, lists and code blocks; new formatting renders only on a
message its sender marked. Only an explicit Open, or a sender's confirmed
preview request, reaches a link's site; copying, reading or hiding a card
never does. The first storefront makes no previews on any cell (decision
36 in app-capabilities.md).

A message may show a short quote from another message in the same chat,
a forwarded label without its source, and reaction counts. Deleting from
my devices removes my copies, not the recipient's.
The action sheet shows which agents can read a forward before you send
it. A chat that forbids agents can forward only to chats without one.
Copy uses the device clipboard and does not send a message.
For a day after sending a text, its sender can edit it or delete it for
everyone. A deletion for everyone leaves a line in its original place
with no message text. Replies to it show “Deleted message.”
Read receipts are on by default in person chats and groups of at most
32 people. A group message shows Read after its other people have read
it. Turning receipts off stops sending and showing them, while the
unread position still syncs across my devices.

Disappearing messages expire on each device's clock. Changing the timer
only changes the lifetime of new messages. Before setting it in a chat
with an agent, the app names the agent and offers to remove it; software
may keep what it already read.

In a group, `@` offers current people and agents. `send_message` accepts
their opaque member ids, not keys. Display the words as typed; a device
uses the encrypted mention to decide whether the message names its owner.
The chat's notification choice (all messages, mentions only, or none)
syncs with the owner's other devices and never changes its unread count.

Imported linked-device history is the older, already-read segment. It
does not change a live message's order, an issued page cursor or the
unread boundary. The device-change event also wakes a timeline after
history import, so it can fetch the newly available older pages.

Search reads only this device. `search {query, chatId?, sender?, fromMs?,
untilMs?, before?, limit?}` returns a page newest first: `MessageTarget` hits
(opaque chat and message ids) with plain-text snippet segments and a match
flag, rooms only on an unscoped first page, `nextCursor` only when more
follow; malformed bounds are `invalid`. Render segments
as text, and explain incomplete results while linked history is pending.
Search opens from the chat list or, scoped to one chat, from its header;
a sender filter offers you and the chat's members, and local calendar
days become a half-open `[fromMs, untilMs)` range. Any change starts over
from the newest page and drops a late answer. A result's view steps to the
newer (previous) or older (next) result in place, reading the next page
or a let-go page again by its cursor (reading the run after it again when
its end moved), and stops at either end. The search's route owns it, so a
remount finds the same words, filters, pages and hit. It stays under the
views it opened without reading anything while covered; a removal drops
any answer on its way. Back reads its pages again, then focuses the hit
the view showed, the nearest one still there, or the field.

On cells with media enabled, an attachment crosses IPC in bounded
chunks. Only encrypted bytes enter Flare's staging directory. Progress
counts sealed bytes; the timeline has display metadata and an opaque
transfer id, never an attachment's key, digest, path or blob address.

The viewer reads authenticated ranges through the main window's
`flare-media` protocol, using opaque local ids. The cache stays encrypted.
Save is an explicit export to Downloads or the phone's share menu; warn
first if the message disappears. Forwarding re-encrypts each file for the
destination and still checks the software roster before sending.

Download and playback rules belong to the device: core keeps them in
SQLCipher, on the device alone, and `media_prefs` and `set_media_prefs`
carry them whole. Each network has its own kinds (photos, GIFs among them;
voice; videos; files), and two playback choices, `autoplayGif` and
`autoplayVideo`, stay off until chosen. Core fetches by itself only on a
network the device names. On a phone that is the `flare-network` plugin's
own classification: NWPathMonitor on iOS, one default-network callback
under the normal `ACCESS_NETWORK_STATE` permission on Android, delivered
in order over one channel the app opens once and shares among its
listeners. The mobile capability grants only its `watch` (F2). Returning
to the foreground sends a fresh sample even when the network is the same,
because core forgets the last report when it loads (iOS reports unknown
until a fresh monitor gives its first path); a platform callback is only
a signal to read the default network again. A desktop reports its
webview's connection type on every change, hidden or not, and again on
returning. Samples are numbered, so a repeat sent while the first is still
with core is not lost. Anything else is unknown:
a lost or ambiguous network, a type the platform does not report, a
callback not yet registered, or a session that has not reported yet. A
report core did not take leaves the network unknown until the newest one
is retried. On an unknown network nothing
downloads until a tap. No speed estimate, Wi-Fi name or location is ever
read. A tap and a cleared copy keep their state through every network
change. A received file with no transfer scheduled is `manualDownload`:
it offers Download, never progress.

The account's routes hold one playback policy. It reads the rules once,
and a saved change replaces them at once. One clip plays at a time: a
voice note, a recording under review or a video the person starts pauses
the one before it. A GIF or video moves by itself only when its file is
already verified in the cache, it is the most visible such clip in front,
no Play of the person's is pending, nothing else plays and motion is not
reduced. It starts muted. It never fetches, unmutes, resumes what the
person paused, or plays a voice note. Save stays a separate, explicit
export. A voice note is reviewed before it is sent: releasing the hold,
Stop and the time limit all end in review, and only Send stages it, once.
A failure before the message is queued keeps it for Retry; one after
never repeats. Its bytes stay in memory, never in a draft.

A removal leaves the chat and its history in place but closes its
composer and hides retry. A rejoin opens the same chat again. Removal,
rejoin and mailbox resets add system lines, which do not change the chat's
preview or unread count.
When only admins may post, a member who cannot post sees the reason instead
of a composer. A pending leave also closes the composer; the chat and its
history stay visible while a member confirms the leave.

**F7. A build knows its default cell.** A release build signs up on
`eu1.flareaf.com` over HTTPS by default. A development build defaults to
the project's staging cell (`app/src-tauri/src/settings.rs` names it), or the
cell named at build time by `FLARE_CELL_HOST` and `FLARE_CELL_URL`.

Before creating keys, a person can choose **Use another server** on
Welcome. In any build, core reads `https://<name>/v1/cell` for the typed
host without following redirects. The account is created on the cell
named in the response. Core saves the choice in `server.json` beside the
local store, so it survives a restart. Choosing the default again clears
the saved choice. An existing account cannot move, and device linking
still takes its cell from the confirmed offer.

In a development build, `FLARE_PROFILE=<name>` at run time keeps a second
account in its own directory and keychain items, so two copies can talk on
one computer. A profile name is letters and digits; any other value stops
the start rather than open the first account. The cell overrides and
profile setting are unavailable in release builds
(`app/src-tauri/src/settings.rs`).

The Rust lane checks a development build; for packaged-asset and CSP
verification on a host, run `pnpm exec tauri build --debug --no-bundle`
from `app/`. The native hook checkout has its own Cargo build cache.

**F8. A verified prefix plays only through a short-lived local lease.**
In a build with the non-default `progressive-video` feature, an explicit
Play on a remote MP4 whose pointer carries commitments (E12) calls
`begin_video_playback`. Core joins an ordinary download already running,
or makes the cache worker's one transfer for that row its progressive
writer, and answers `streaming` with an opaque playback id and the codecs
it read from the authenticated first group, once that group checked;
every other answer (and every answer of a build without the feature) is
`fallback`, `cached`, `gone`, `not_found`, `media_off` or `failed`, and the
player plays the whole verified copy as before. The webview plays
`/play/<id>` on the main window's `flare-media` origin only if
`canPlayType` accepts the codecs; a refusal or decoder error goes back
once to the whole copy. There is one lease per Core: a new one, a stop, a
hidden or interrupted player (`end_video_playback`), two idle minutes, a
lost session or a changed row ends it, and its URL then answers 404 with
no bytes. HEAD answers the verified length without a read; a GET serves
one range of at most 1 MiB, waits at most 3 s for the sequential verified
prefix (503 after that or with two reads already running), rechecks the
groups it read, and rechecks lease, row, cutoff and owner after the I/O.
Save, share, forward, the library and backups use only the cached
complete copy; automatic downloads never mint a lease. Release candidates
refuse the feature (`app/scripts/release/manifest.mjs`).

## Local development

```sh
make install
make hooks
make app            # against staging
```

Against a cell on this machine, start `make server`, then in a second
terminal `FLARE_CELL_HOST=localhost:4181 FLARE_CELL_URL=http://127.0.0.1:4181
make app`, and a third copy with `FLARE_PROFILE=b` added to talk to the
first. Changing the cell rebuilds the shell.

`make smoke PLATFORM=desktop|ios|android CELL=staging|local` runs the real
app on one platform through its dev server with a `flare` peer from `cli/`:
an account, an invite each way, an echo, the QR read back from a
screenshot, and a relaunch. `node app/smoke/run.ts --help` lists what each
platform needs. Its driver loads only in `vite serve` with `FLARE_DRIVE=1`
and never ships.

`node app/smoke/linked-devices.ts` uses one disposable local cell, one Vite
listener, three isolated macOS profiles, and a CLI peer. It tests separate
device confirmation, a third-device notice, delayed history, and removal
without erasing the removed device. The command's `--help` lists its port
and screen permissions. The Vite driver addresses only an explicitly
named dev profile for this run.

`make smoke PLATFORM=desktop CELL=local FLOW=all` runs first account,
group, and agent journeys with fresh data for each. Use `FLOW=linking`
with `PLATFORM=ios` or `PLATFORM=android` to make that phone platform the
first linked device, with a desktop approver and the other phone platform
third. The runner uses disposable simulators/emulators, not the template's
data. `node app/smoke/run.ts --help` lists the required SDKs and ports.
The development driver names each allowed window.

The native development webview uses `127.0.0.1:4182`, independent of
`make web` and the delivery cell.

To exercise the optional **Local cell** diagnostic, start `make server`
separately, then run `FLARE_DEV_CELL_ADDR=127.0.0.1:4181 make app`. Changing
this compile-time setting requires restarting the native development
command. The diagnostic checks the public monitor; it does not sign in,
create an identity, or verify that messaging works. The address must be a
numeric loopback IP and port. Development without it makes no cell call;
packaged builds do not offer this diagnostic.

On macOS with Xcode and an installed simulator, from `app/` use `pnpm tauri
ios init` once, then `pnpm tauri ios dev "iPhone 16 Pro"` (or the name of an
installed simulator). Rust needs the `aarch64-apple-ios-sim` target for the
pinned native toolchain on Apple Silicon. For Linux host builds, install the
[Tauri system prerequisites](https://v2.tauri.app/start/prerequisites/#linux).

With multiple Xcodes installed, set `DEVELOPER_DIR` and prepend
`$DEVELOPER_DIR/usr/bin` to `PATH` so Tauri's build and `xcrun` use the same
toolchain. Boot the chosen simulator fully before launching Flare.

Native development uses loopback by design. A physical phone cannot use
the workstation's loopback address. An Android emulator can forward the
monitor port with `adb reverse tcp:4181 tcp:4181`; that is separate from
forwarding the UI development server.

## Mobile store builds

Initialize the native project with `pnpm tauri ios init` or
`pnpm tauri android init` before building. Both platforms generate their
launcher assets from `brand/flareaf-app-icon-1024.png`
as part of `tauri ios build` or `tauri android build`.

Keep `src-tauri/gen/` disposable. Android dev and build copy the tracked
`MainActivity.kt` into the
generated project so system bars and the keyboard stay clear of the
WebView. Tauri merges the scanner's camera purpose from
`Info.ios.plist`.

The mobile link config generates the Android verified intent filter and
the iOS associated domain. Store builds claim `flareaf.com`. For a staging
debug build, pass `--config src-tauri/tauri.staging.conf.json` to the mobile
Tauri command from `app/`; this replaces the host, it does not add a second
one. The app handles exact `/i` HTTPS invites only (E5). Android's filter
declares both web schemes for OS verification; that does not make HTTP an
accepted invite. Device links (`/l`) are scanned or pasted in Devices, not
opened as account invites.

The iOS configuration matches the
Rhino Apps App Store record (team `58ZG37YURH`). From a committed checkout, run
`make ios-archive BUILD=6` (or use the next unused App Store Connect build
number). This archives without uploading and reports the source commit.
Open the archive in Xcode Organizer and export it for App Store Connect
distribution using the Rhino Apps team. Verify the exported artifact
with `make check-ios-release BUILD=6 IPA=/path/to/Flare.ipa SOURCE=<commit>`
before uploading. The check requires an iPhoneOS archive export, matching
app and extension versions, production push, shared storage access,
associated domains, a declared reason for every required-reason API each
executable uses, the export answer in `Info.ios.plist` (`EXPORT=ask` records
that App Store Connect is answered by hand instead), and an encryption
inventory equal to the reviewed one ([release](release.md) R1–R4). It
writes `<ipa>.manifest.json` and `<ipa>.inventory.md` beside the export.
`make ios-approval` and `make ios-upload` accept only an export whose
manifest a receipt in `FLARE_RELEASE_RECORD` approves for that action; the
upload uses an App Store Connect API key (`ASC_KEY_ID`, `ASC_ISSUER_ID`).
Use a normal App Store Connect export so the same tested build can be
submitted for review. Store signing secrets, API keys and receipts outside
this repository.

For terminal App Store export, run `xcodebuild -exportArchive` with
`destination=export` and `PATH=/usr/bin:/bin:/usr/sbin:/sbin`. Xcode's
`/usr/bin/rsync` copies symbols with Apple's extended-attributes flag; a
Homebrew `rsync` found in `PATH` can reject that flag with `Copy failed`.
Do not change the machine's installed `rsync` or upload around a failed check.

Android keeps the base package ID; use `pnpm tauri android build --aab` for
Play, then sign with the designated upload key.
