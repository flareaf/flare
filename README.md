# Flare

A private messenger with no phone number, where every device is equal and
agents join conversations as visible, scoped, revocable members. The rule
everything follows:

> The server is a postman, not a participant. It stores and forwards
> ciphertext to device mailboxes and holds public keys.

This repository is Flare's protocol workspace: the delivery server, the
client core, the `flare` command-line client, the wire-format contracts
they all test against, and the rules in `docs/guidelines/` that the code
cites. The phone and desktop apps and the website are not in it.

## Flare Mirror

Flare keeps no copy of anyone's messages: if a person's only device is
lost, so is their history. A mirror is the fix they run themselves. It is
a headless device of their own account, linked with `flare link --mirror`
on a machine they own, that receives and stores every chat and never sends
or marks anything read. Flare runs no mirror for anyone.

Setting one up, running it as a service and checking it are in
[docs/mirror/README.md](docs/mirror/README.md); the rules it follows are
[docs/guidelines/mirror.md](docs/guidelines/mirror.md) (M1–M7).

## Build and test

You need Rust 1.91.1 (each workspace's `rust-toolchain.toml` pins it) with
rustfmt and clippy, and a C compiler for SQLCipher. On Linux, SQLCipher
links OpenSSL's libcrypto: install its headers and pkg-config
(`sudo apt-get install libssl-dev pkg-config` on Debian and Ubuntu,
`sudo dnf install openssl-devel pkgconf` on Fedora). macOS needs nothing
more than Xcode's command-line tools.

```sh
make help                              # the targets
make check-server check-core check-cli # every suite (or: make check)
(cd cli && cargo build --locked)       # cli/target/debug/flare
./cli/target/debug/flare --help        # what the CLI does
```

The core and CLI suites start a real server built from this tree and run
two clients against it.

## Layout

| Path               | What                                                                                   |
| ------------------ | -------------------------------------------------------------------------------------- |
| `server/`          | the delivery service: axum, SQLite behind a storage interface                          |
| `server/vrf/`      | the VRF the server and clients both run for the key log                                |
| `core/`            | the client core: keys, the encrypted store, MLS groups, invites, sending, the mailbox |
| `cli/`             | the `flare` command-line client, including Flare Mirror                                |
| `contracts/`       | wire-format cases the server and the core test against                                 |
| `docs/guidelines/` | the numbered rules file headers cite                                                   |
| `third_party/`     | vendored dependencies, each with its upstream licence and a PROVENANCE file            |

## Contributing

Pull requests are welcome; read [CONTRIBUTING.md](CONTRIBUTING.md) first.
Every commit carries a `Signed-off-by` line (the Developer Certificate of
Origin); there is no CLA. Report vulnerabilities privately as described in
[SECURITY.md](SECURITY.md), not in an issue. Everyone here follows the
[Code of Conduct](CODE_OF_CONDUCT.md).

## Licence

Apache License 2.0: see [LICENSE](LICENSE) and [NOTICE](NOTICE).
Dependencies keep their own licences.

The name Flare and the Flare logo are not covered by the licence.
