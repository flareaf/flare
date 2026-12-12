# Release compliance (R)

These rules make each fact counsel, Apple or Google relies on checkable
from the build, the code or a dated proof. legal-open-items.md
holds the open decisions; this file is how a decision, once made, stays
true. Nothing here is legal advice, an export classification or an
approval. Written approvals stay in the restricted release record, outside
this repository.

**R1. The export inventory comes from the build.** `make ios-inventory
SOURCE=<commit> IPA=<export>` reads the app's dependency graph for
`aarch64-apple-ios` at that commit (Rust crates as `cargo tree` resolves
them for the target, with their features, and the webview's production
packages) and lists every cryptographic package with what it implements
and what Flare uses it for, whether its source paths appear in the shipped
executable, and what each executable imports from iOS's own cryptography
and keychain. The table in `app/scripts/release/crypto.mjs` classifies
each package; one that looks cryptographic and is not in it stops the
inventory. `compliance/export/inventory.json`
is the inventory counsel was given, with its status, and `inventory.md`
beside it is its summary. A candidate whose inventory differs reopens
export review: `WRITE=1` records the new one for review. Never edit the
reviewed file by hand. Once the inventory is classified, `node
app/scripts/ios-candidate.mjs classify --reference <ref> --date YYYY-MM-DD`
marks it `classified` with the decision's reference and date;
`make ios-approval` and `make ios-upload` refuse an inventory that is not.

**R2. The build carries its export answer.** `ITSAppUsesNonExemptEncryption`
in `Info.ios.plist`, and
`ITSEncryptionExportComplianceCode` when Apple issues one, hold the answer
counsel approved. `make check-ios-release` refuses an export that lacks the
key, or whose key differs from `Info.ios.plist` at its source commit,
unless `EXPORT=ask` records that App Store Connect will be answered by hand
for that build. Never add or change the key without the approval.

**R3. A candidate is named by its manifest.** `make check-ios-release`
writes `<ipa>.manifest.json`: version, build, source commit, IPA SHA-256,
bundle IDs and versions, signed entitlements, privacy manifests and the
required-reason APIs each executable uses, the export answer, and the
inventory's digest with whether it is the reviewed one. A receipt in the
release record (`FLARE_RELEASE_RECORD`, outside this repository) is a JSON
file naming one manifest digest (`manifest`), one `action`
(`internal-testflight`, `external-testflight` or `app-store`), the
`decision`, the approved `export` answer, a `reference` to the written
approval, its `date` and who approved it (`approvedBy`). `make ios-approval`
says whether an export is approved for an action; `make ios-upload` uploads
only then, and only the IPA the manifest names. Receipts hold references
and dates, never privileged advice or credentials.

**R4. Every required-reason API is declared.** Each executable in a
candidate (the app, its extensions and any embedded framework) is scanned
for Apple's required-reason APIs (file timestamp, system boot time, disk
space, active keyboards, user defaults): the symbols it imports and the
Objective-C selectors it names (`app/scripts/release/reasons.mjs`). A
category it uses must be declared with a reason in that bundle's
`PrivacyInfo.xcprivacy`. Fix the import or declare the approved reason;
never declare a reason the code does not have. A declared category the
executable no longer uses is reported, so the stale reason is removed.

**R5. One data map.** `compliance/data-map.json`
lists each piece of data the service or a provider handles: where it is
kept, for how long and set by what, why, and its proposed store-label
category. Every column of the cell's schema and every field a log line may
hold has an entry (`server/tests/data_map.rs`). The privacy page's
provider and retention sections, the App Store privacy answers and the
app's `NSPrivacyCollectedDataTypes` are generated from it
(`make compliance`); unapproved answers stay marked as proposed and do not
reach the app's manifest.

**R6. Every product claim cites its proof.** A sentence in Privacy, Terms,
Support or the App Review notes (`compliance/review-notes.md`)
that says what Flare does carries a claim id: `data-claim` in HTML,
`<!-- claim: id -->` after the sentence in Markdown, and the data map's
`claim` for a sentence rendered from it.
`compliance/claims.json` points each id at
a test, a configuration value, a data-map entry or a dated device proof,
or records an open proof that says what would prove it. `make
check-compliance` fails when a marked id is not registered, a registered
claim is marked nowhere, a proof is gone or a claim has none.
`node compliance/tools/claims.mjs` lists the open proofs; with `--strict`
it fails on any, and that run must pass before the pages are published or
the notes submitted.

**R7. A feature under review is a cell switch.** Media, calls and
agents are offered only when the cell says so in `GET /v1/cell`, and a
client offers none of them when the switch is false or absent. The server
refuses what it can: call relay credentials (`calls_not_set_up`) and
agents (`agents_not_offered`, docs/guidelines/agents.md A7). Media is withheld by clients only, because blobs also carry group
trees and history archives. Scope for a release is then the cell's
configuration, not a new build; a build that predates a switch still shows
the feature, and the server's refusal is its only effect there.

**R8. Open-source notices ship with the app.** `make notices` writes the
licence notices of every package compiled into the app, from the same
package graph as R1, plus the C libraries build scripts compile in
(SQLCipher and SQLite, OpenSSL on Android) and the Rust standard library,
and the app shows them in Settings › Terms & privacy policy. A lockfile
change without regenerated notices fails the app and native lanes.
Files an npm package ships under licences of their own, which its
manifest's licence does not cover, are listed beside it: the PDF.js
standard fonts (Foxit, BSD-3-Clause), Adobe's CMaps (BSD-3-Clause) and the
OpenJPEG (BSD-2-Clause) and JBIG2 (BSD-3-Clause) decoders the app copies
from `pdfjs-dist` (`bundledNpm` in `app/scripts/release/bundled.mjs`).
Liberation Sans (GPL-2.0 with a font exception) is not copied.

**R9. Link previews need a private build and its cell's offer.** The
first storefront build has no link previews: no fetcher, parser, card,
command or grant, not a hidden affordance. `FLARE_LINK_PREVIEWS` puts
`link_previews` in `GET /v1/cell`; it is policy only (no URL, user data or
consent travels with it) and never confers media. A client shows previews
only when both halves of the private profile were compiled in (core's
Cargo feature `private-link-previews`, forwarded by the shell, and Vite's
`FLARE_PRIVATE_LINK_PREVIEWS=1`) and its exact home's last confirmed
answer offers them. That last answer may support display offline; it
never authorizes origin work, which needs `Core::link_previews_fresh`, a
live read of the active account's exact home, at Generate and at final
enqueue. Missing, false, old, unreached or foreign answers fail closed, and
a change to the preview answer alone refreshes views without waking other
work. `pnpm -C app dev:private-previews` is the one private invocation:
its own app identifier and `FLARE_PROFILE=privatepreviews`, so it never
opens the ordinary development account or its keychain items. Point it
only at a disposable cell with its own data, such as `make server` started
with `FLARE_LINK_PREVIEWS=on` and separate `FLARE_DB`/`FLARE_CELL_KEY`/
blob paths, built in with `FLARE_CELL_HOST`/`FLARE_CELL_URL` as for
`make app`. Storefront exclusion is enforced when an iOS candidate is
archived: `ios-candidate.mjs archive` refuses private environment,
arguments and Tauri configs, and any package carrying
`private-link-previews` in what Cargo resolves for that archive (the app
with the Tauri config's `build.features`, and the notification
extension's `flare-ffi`); `make check-native` tests that on the real
graphs. Proving it on the signed IPA is the release task's. A cell
advertising `true` authorizes nothing in a storefront build; shipping
previews is a release-owner decision under "Changes that reopen review",
never a cell switch.

## Export classification

Flare for iOS was self-classified 5D992.c (mass market) on 2026-12-08; no
report is due. The server image is 5D002 under License Exception ENC
§ 740.17(b)(1); its self-classification report is due 2027-02-01. Both
rest on the inventory R1 records and on the formats published at
flareaf.com/protocol.html. The written record
stays in the release record (R3).

## Changes that reopen review

### Export

- A new cryptographic function or use. A version bump of a reviewed
  library, a removal, or flipping a capability already in the binary is not
  one.
- Any way for a user or a cell to choose or change the cryptography.
- A cryptographic construction that is not published on the protocol page.
- Shipping core, the VRF or the agent host as a library, SDK or toolkit, or
  as builds customised for someone.
- Distribution outside the App Store and TestFlight.
- A storefront or tester location outside the U.S. and Canada (France needs
  the ANSSI declaration first).
- Publishing the source.

### App Review and privacy

- Switching agents, media or calls on for a release cell: ship a
  reviewed app update first, and update the data map, the store labels and
  the pages (R5, R6).
- Any link preview in a storefront build: a fetcher, parser, card, command
  or grant, or the private profile (R9) in a candidate. Turning
  `FLARE_LINK_PREVIEWS` on for a release cell does not ship them, and is
  not done without that decision.
- A new provider or processing location that receives user data.
- EU or UK storefronts: GDPR Art. 27 representative, the DSA, the UK Online
  Safety Act, and EDPB Guidelines 02/2025 for the key log.
- Admitting users under 18.
- Any change to deletion or retention.
