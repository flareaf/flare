# Observability (O)

What a log line may hold and what the monitor answers. These numbers are
this file's own, not ThreeSix's O1 to O13 (ARCHITECTURE.md "Guideline
families"). `server/src/obs.rs` enforces them: the formatter writes only the
fields its lists allow, whatever this crate's call site passes, and of
another crate's event only its level and target.

**O1. A log line holds no content.** No ciphertext, no body bytes and no
handle: the route is logged as its template (`/v1/handles/{handle}`), never
as the URI. A dependency's message is text this crate does not choose, so
its line keeps the dependency's module (`target`) and drops the rest, and
a panic is logged as `code` `panic` without its message. Source:
ARCHITECTURE.md §1; `docs/guidelines/delivery.md` D4.

**O2. No IP address or network on a line that has a mailbox, device,
account, group or agent id.** The formatter drops every field of
`obs::NETS` from a line that has a field of `obs::IDS`, and a request that
logs an id logs no network on any of its lines, since a request's lines join
through `request_id`. An id in `local@host` form (`docs/guidelines/cells.md`)
is an id, not an address. Source: ARCHITECTURE.md §7;
`docs/deployment-roadmap.md` rule 3.

**O3. No token, nonce, signature or key.** None of them is a field the
list allows, so none is written. Source: `docs/guidelines/keys.md` K3.

**O4. Every line written during a request carries its request id.** The
`request` span holds `request_id`, `method` and `route`, every line inside
it carries them, and the answer carries the id as `X-Request-Id`. Work a
request spawns runs in its span: `uninterrupted` hands it over, and a task
spawned with `tokio::spawn` during a request is spawned
`.in_current_span()`. Two things run outside it and so log nothing that
needs the id: a followed stream's task, which outlives its request, and a
store closure on a blocking thread, which logs nothing; its error is
logged by the caller. Source: `docs/threesix-lineage.md` "Kept as is".

**O5. The monitor answers whether the cell can take requests, and names
the parts that fail on their own.** A cell that cannot take any request
answers 503 whose `detail` is the code of the part that fails; that list
is `storage`. `storage` means the database file is not the one the cell
opened, is empty, or a page of it cannot be read; a full disk is the
host's alert, not a code. Otherwise the answer is 200, `{"status":"ok"}`,
and `degraded` lists the parts a request needs that fail while the rest
serves; it is left out when none does. That list is `blobs`, `outbox`,
`push` and `turn`.
`blobs`: the blob backend did not answer a read of an id it never holds
with "not found" within 2 seconds, or the upload/blob filesystem has less
than `FLARE_BLOB_MIN_FREE_BYTES` free (2 GiB unless set). The 2-second
bound fits inside the container's 3-second health-check timeout. One such
read is made at a time and its answer, including the space check, kept 10
seconds, so the monitor is at most one request in ten seconds to a
bucket. `outbox`: a cell of the server has not taken what this cell holds
for it for more than 10 minutes. `push`: the last answer of APNs, or of
FCM, was the cell's own fault (no answer, a 5xx, a 429, or its
credentials refused; push.md P5), not an answer about one target; wakes
are still sent, and the flag clears at the next one taken. `turn`: the
relay provider's last answer to a mint was an error, no answer within 10
seconds, or no usable entry; calls are not relayed until a mint
succeeds. Why a part failed is logged where its check is made; the checks
run in the order the lists give, storage first, so a cell whose storage
fails says `storage` alone. The monitor is limited by network like a
lookup (`PublicRead`). Source: `docs/threesix-lineage.md` "Kept as is";
`tmp/flare-backend/roadmap/index.md` row 30.

**O6. The fields and the codes grow only in the commit that needs them.**

- *A field.* A line loses every field that is not in `obs::ALLOWED`. A task
  that logs a name that is not there adds it to `ALLOWED` in the commit
  that logs it, with `server/src/obs.rs` in its `P=` list and one line in
  its Changes. A value is one of: a closed code the source spells out, a
  count, a status, a route template, a job's name, a cell's public host.
  Nothing else is added: no content (O1), no secret (O3), no free text from
  a request. A message is a string literal with no argument: what varies is
  a named field, because the list does not look inside a message. `error`
  takes only an error whose text holds no value from a request (today
  `StoreError`, whose SQLite text names tables and columns, never bound
  values); any other error is logged as a closed code.
- *An id or a network.* A field whose value is the id of a mailbox, device,
  account, group or agent also joins `obs::IDS`. A field whose value is an
  IP address or a network, in any form, a hash included, also joins
  `obs::NETS`. The formatter drops every `NETS` field from a line that has
  an `IDS` field (O2). It judges one line's own fields, so the rule covers
  what it cannot see: a field of either list is an event's, never a span's,
  and a request that logs an `IDS` field logs no `NETS` field on any of its
  lines.
- *A code.* A part without which no request can be answered (the
  database) is a code of the 503. A part a request needs that can fail on
  its own while the rest serves (a blob backend) is named in `degraded` of
  the 200 and is never a 503: whatever reads the monitor takes a 503 for a
  cell that is down. What no request waits for is no code, unless a
  person waits for it: a push provider is named in `degraded`. The
  delivery-metrics directory may be unusable on a cell that answers `ok`.
  A part this cell waits on from another cell is in `degraded` too, never
  a code of the 503: a cell that is away must not make every other cell
  answer 503, and whatever watches the monitor may take a cell that
  answers 503 out of service.
  `obs::health` answers the 503's code, or `ok` with the degraded list. A
  task that adds a code adds its check to `obs::health` after the checks
  already there, so `storage` stays first and the order is the build
  order; the code in O5's list here; the code in the description of
  `monitor`'s 503 or of its `degraded`; and a test of the answer. A check
  that leaves the cell (a request to a bucket, to a peer) is bounded in
  time, well inside the 30 seconds of `deadline`, made by one caller at a
  time, and its result is kept for a while, so a caller who needs no
  credentials cannot turn the monitor into requests to someone else.
- A line a task writes during a request needs nothing for O4: the span
  carries the request id, through `uninterrupted` too. A task that spawns
  work of its own with `tokio::spawn` during a request spawns it with
  `.in_current_span()`.

Source: ARCHITECTURE.md §1, §7; `docs/threesix-lineage.md` "Kept as is".
