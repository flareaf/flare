# Contributing to Flare

## What belongs here

This repository holds the protocol: the server, the client core, the
`flare` CLI (with Flare Mirror) and the contracts. The phone and desktop
apps and the website are not in it, so changes to them cannot be taken
here; an issue describing the problem is still useful.

Pull requests are reviewed here and applied to the source tree by a
maintainer with their authorship kept. The next export then brings the
change back to this repository, so your pull request is closed rather than
merged when that happens.

## Sign your commits (DCO)

Flare uses the Developer Certificate of Origin instead of a CLA. Each
commit must end with a line certifying it:

```
Signed-off-by: Your Name <you@example.com>
```

`git commit -s` adds it from your Git name and email. Use your real name.
A pull request whose commits lack the line cannot be applied. The
certificate you sign is this:

```
Developer Certificate of Origin
Version 1.1

Copyright (C) 2004, 2006 The Linux Foundation and its contributors.

Everyone is permitted to copy and distribute verbatim copies of this
license document, but changing it is not allowed.


Developer's Certificate of Origin 1.1

By making a contribution to this project, I certify that:

(a) The contribution was created in whole or in part by me and I
    have the right to submit it under the open source license
    indicated in the file; or

(b) The contribution is based upon previous work that, to the best
    of my knowledge, is covered under an appropriate open source
    license and I have the right under that license to submit that
    work with modifications, whether created in whole or in part
    by me, under the same open source license (unless I am
    permitted to submit under a different license), as indicated
    in the file; or

(c) The contribution was provided directly to me by some other
    person who certified (a), (b) or (c) and I have not modified
    it.

(d) I understand and agree that this project and the contribution
    are public and that a record of the contribution (including all
    personal information I submit with it, including my sign-off) is
    maintained indefinitely and may be redistributed consistent with
    this project or the open source license(s) involved.
```

## Build and test

Rust 1.91.1 with rustfmt and clippy, and a C compiler. Before you open a
pull request, run the suite for what you changed, or all three:

```sh
make check-server   # fmt, clippy, tests, the API reference still generates
make check-core     # fmt, clippy, the contract vectors, two clients against a server
make check-cli      # fmt, clippy, two terminals talking through a server
```

## House rules

- No `unwrap`, `expect` or `panic` in `src/`; the crates' lints refuse them.
- `cargo fmt`, and clippy clean with `-D warnings`.
- Files stay at or under 400 lines.
- A new file opens with a `//!` header that cites the guideline file and
  rule numbers it follows (`docs/guidelines/`).
- Nothing plaintext reaches the server, a log or a push payload: message
  text, attachment keys, contacts, group names and member lists stay on
  devices.
- A change to a wire format changes its case in `contracts/` and the
  tests that read it, in the same commit.
- One commit per unit of work, with a message saying what changed and why.
