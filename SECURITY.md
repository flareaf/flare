# Security

## Reporting a vulnerability

Report it privately through this repository's **Security** tab,
**Report a vulnerability** (GitHub private vulnerability reporting). Do
not open a public issue, pull request or discussion about it.

## Scope

- The code in this repository: the server, the client core, the `flare`
  CLI and Flare Mirror, the contracts.
- The hosted service's protocol behaviour: what a Flare cell accepts,
  stores, forwards or reveals over its API.

The phone and desktop apps and the website are not in this repository;
report problems with them the same way and say which one you mean.

## What to include

- What an attacker can do, and what they need first (an account, a
  device, a position on the network).
- Steps or a test that reproduces it, against a local server where you
  can (`cd server && cargo run --locked`).
- The commit you tested.
- Whether you want to be credited, and under what name.

## What happens next

We aim to acknowledge a report within 3 business days and to keep you told
as we fix it. Please do not disclose it publicly before a fix is released
or 90 days have passed since your report, whichever comes first. We will
credit you in the advisory unless you ask us not to.
