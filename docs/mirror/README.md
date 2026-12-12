# Flare Mirror

A mirror keeps a copy of your Flare history on a machine you own: a
Raspberry Pi, a NAS, a Mac mini, a rented server. Flare keeps no copy of
your account, so without a second device a lost phone means lost chats. A
mirror is that second device, and it can link your next phone.

The rules the mirror follows are in
[docs/guidelines/mirror.md](../guidelines/mirror.md) (M1–M7). If your phone
is lost, go to [restore.md](restore.md).

## What a mirror is

- **A device of your account that you run.** It is linked like a phone or a
  laptop and listed under Devices with them. Flare runs no mirror for
  anyone: no hosted option, no operator copy (M1).
- **A receiver only.** It never sends a message or a reaction and never
  marks a chat read, so nobody sees "read" because your mirror took the
  message (M2). Commands that would send, react, join or change a chat, or
  mark one read are refused in its directory with `mirror`.
- **Quiet.** `flare mirror run`, `flare mirror status` and the status file
  hold state, counts and times only, never message text, names or chat
  titles (M3). What it keeps stays in its encrypted store.

## What it keeps and what it does not

- It keeps the history a device sends it when you link it, and every
  message it receives after that.
- History sent to a new device carries messages, not attachments. A running
  mirror downloads every kind of attachment, video included, of the messages
  it receives, while the cell still holds the file: up to 30 days (delivery
  rule D13). Those files stay on the mirror; a history send never carries
  them to another device. It downloads them on any connection, so run it
  on an unmetered one.
- Disappearing messages still disappear on a mirror.
- Nothing older than the history your device sends it.
- If it cannot reach its cell for more than 30 days, messages queued in that
  time expire (delivery rule D3, M5) and are gone from the mirror.
  `flare mirror status` reports this as `gap` while the outage lasts.

## Trust: whoever holds the directory holds the account

The mirror's directory holds your account's keys. Anyone who can read it
can read your messages and act as a device of your account. So:

- Run it as its own user, on an encrypted disk, on a machine only you
  administer.
- Keep it apart from any agent or program that could read its directory.
- The directory must be mode 0700 and the key file `keys` mode 0600. The
  CLI creates them that way and refuses to run when either is wider (M4).
  An existing directory others can reach is refused with `dir_exposed` and
  the hint to run `chmod 700`; flare never changes the mode itself.
- Approving a device always needs you at a terminal: the word `approve` and
  the code are read from the terminal, never from a pipe or a script (M7).
  Over SSH use `ssh -t`.

## Requirements

- Linux or macOS, always on, with a network connection.
- The `flare` binary: from a release, in the container image, or built
  from the source (below).
- A phone or computer already signed in to your Flare account.

## Install a release

Releases exist once the project is published on GitHub
(`github.com/flareaf/flare`); until then, build from the source. Each
release page carries `flare-<tag>-<target>.tar.gz` for three targets,
`SHA256SUMS`, and a build provenance attestation for each tarball:

- `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu`: Linux with
  glibc 2.39 or later (Ubuntu 24.04, Debian 13) and OpenSSL 3's
  `libcrypto.so.3` (`libssl3t64` on Debian and Ubuntu).
- `aarch64-apple-darwin`: macOS on Apple silicon.

Download the tarball for your machine and `SHA256SUMS` from the
[releases page](https://github.com/flareaf/flare/releases), then check both
and install (here for `v1.0.0` on x86_64 Linux):

```sh
sha256sum -c SHA256SUMS --ignore-missing   # macOS: shasum -a 256 -c SHA256SUMS --ignore-missing
gh attestation verify flare-v1.0.0-x86_64-unknown-linux-gnu.tar.gz --repo flareaf/flare
tar -xzf flare-v1.0.0-x86_64-unknown-linux-gnu.tar.gz flare
sudo install -m 0755 flare /usr/local/bin/flare
```

The checksum shows the download is whole; the attestation shows GitHub's
release workflow in `flareaf/flare` built it.

## Build from the source

Install Rust; on Linux also `pkg-config` and OpenSSL's headers
(`sudo apt-get install pkg-config libssl-dev` on Debian and Ubuntu), which
the encrypted store links. Then in the repository:

```sh
cd cli
cargo build --release --locked
sudo install -m 0755 target/release/flare /usr/local/bin/flare
```

## Run it in a container

Each release also publishes the image `ghcr.io/flareaf/flare-mirror:<tag>`
for linux/amd64 and linux/arm64. It runs `flare` as a non-root user with
its directory at `/var/lib/flare-mirror`; keep that on a named volume,
which is private to the container's user (mode 0700). Verify the image
first:

```sh
gh attestation verify oci://ghcr.io/flareaf/flare-mirror:v1.0.0 --repo flareaf/flare
```

Link it interactively (steps 3 and 4 of the setup below happen at this
prompt):

```sh
docker run --rm -it -v flare-mirror:/var/lib/flare-mirror ghcr.io/flareaf/flare-mirror:v1.0.0 \
  --dir /var/lib/flare-mirror link --mirror home-server
```

Then run it with Compose, using
[examples/compose.yaml](examples/compose.yaml) (set the tag in it first):

```sh
docker compose -f docs/mirror/examples/compose.yaml up -d
docker compose -f docs/mirror/examples/compose.yaml logs -f
```

The example runs `mirror run --removed-exit 0` under `restart: on-failure`.
Docker restarts it after a crash or any other failing exit, but not after
exit 0, so once the mirror is removed from the account it exits 0 and stays
stopped; `flare mirror status` in a one-off container still exits 3.
`restart: unless-stopped` would start a removed mirror again and again.
Docker does not start an `on-failure` container again when the daemon or
the host restarts, so run the `up -d` command above at boot, for example
from a systemd unit or a `@reboot` cron entry; a removed mirror it starts
exits 0 again at once.

Commands that need the directory, such as approving a new phone or removing
the lost one during a [restore](restore.md), run in a one-off container
while the service is stopped:

```sh
docker compose -f docs/mirror/examples/compose.yaml stop
docker compose -f docs/mirror/examples/compose.yaml run --rm -it mirror --dir /var/lib/flare-mirror devices approve -
docker compose -f docs/mirror/examples/compose.yaml start
```

Add `--url https://<your cell>` to each command, and to the Compose
`command`, if your account is not on the default cell.

## Set it up

The examples use the Linux layout: a `flare-mirror` user and the directory
`/var/lib/flare-mirror`. On a Mac, run as yourself with
`--dir ~/.flare-mirror` instead and skip the `sudo -u flare-mirror`.

1. Make the user and its directory (Linux):

   ```sh
   sudo useradd --system --user-group --home-dir /var/lib/flare-mirror --shell /usr/sbin/nologin flare-mirror
   sudo install -d -o flare-mirror -g flare-mirror -m 0700 /var/lib/flare-mirror
   ```

2. Start the link on the mirror. The name is how it shows under Devices:

   ```sh
   sudo -u flare-mirror flare --dir /var/lib/flare-mirror link --mirror home-server
   ```

   Add `--url https://<your cell>` if your account is not on the default
   cell (`https://eu1.flareaf.com`). The CLI needs the cell to open the
   account it stores, so on another cell pass the same `--url` to every
   command in this directory, and add it to the service's `ExecStart` line
   too (below). The command prints
   `On a device already signed in, open Devices and scan this, or paste the link:`,
   a QR code and a link, then waits up to five minutes (`--wait`). `--mirror`
   marks the directory a mirror for good: only there does
   `flare mirror run` start.

3. On your phone open **Settings → Devices → Link a new device** and scan
   the QR code, or choose **Paste a link** and paste the link. Check the
   name, approve, and the phone shows a code.

   From another Flare CLI device the same step is
   `flare devices approve '<link>'`: type `approve`, and it prints
   `Code: …`.

4. Type that code back at the mirror's prompt
   `Type the code shown on <your phone>:`. The mirror prints
   `ready: <your name> on <server>` (the server's name, such as
   `eu1.flareaf.com`) and
   ``Start the mirror with `flare mirror run`: history only arrives while it runs.``

5. Start it under systemd or launchd (below). Then, on the phone, open
   **Chats** and tap **Send history now** in the history banner, or let the
   history arrive by itself after 24 hours (ARCHITECTURE.md D12). From a CLI device:
   `flare devices send-history <mirror id>` prints `history sent`; the
   mirror's id is in `flare devices list`.

## Keep it running

`flare mirror run` stays online and writes `mirror.status.json` in its
directory every 60 seconds (`--interval`). It exits 0 on SIGTERM or SIGINT
(the status file says `stopping`) and 3 once the mirror has been removed
from the account, or 0 with `--removed-exit 0` for launchd and Docker (M6). Either
way the status file says `removed` and `flare mirror status` exits 3. It
refuses a directory not linked with `--mirror` (`not_a_mirror`).

**systemd (Linux).** [examples/flare-mirror.service](examples/flare-mirror.service):

```sh
sudo cp docs/mirror/examples/flare-mirror.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now flare-mirror
journalctl -u flare-mirror
```

`RestartPreventExitStatus=3` keeps systemd from restarting a mirror that was
removed: restarting cannot help. On a cell other than the default, add
`--url https://<your cell>` to `ExecStart` after `--dir /var/lib/flare-mirror`.

To check the directory's permissions by hand, stop the service and run the
CLI directly (`sudo -u flare-mirror flare --dir /var/lib/flare-mirror mirror run`,
then Ctrl-C). Under systemd, `StateDirectoryMode=0700` resets the
directory's mode before every start, so the service never shows
`dir_exposed`.

**launchd (macOS).** [examples/com.flareaf.flare-mirror.plist](examples/com.flareaf.flare-mirror.plist):
replace `YOU` with your user name (and add `--url` and your cell after the
directory on another cell), then

```sh
mkdir -p ~/Library/LaunchAgents
cp docs/mirror/examples/com.flareaf.flare-mirror.plist ~/Library/LaunchAgents/
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.flareaf.flare-mirror.plist
```

A `gui/` agent runs only while you are logged in to the Mac: leave the
account logged in (a locked screen is fine). launchd restarts it after any
failing exit, at most once every 60 seconds, and cannot skip one exit code
the way systemd does. So the plist runs `mirror run --removed-exit 0`: once
the mirror is removed it exits 0 and launchd leaves it stopped, also when
your next login starts it again. The status file still says `removed` and
`flare mirror status` still exits 3.

- Stop it (to restore or update): `launchctl bootout gui/$(id -u)/com.flareaf.flare-mirror`.
  This lasts until your next login, when the plist loads it again.
- Start it again: the `launchctl bootstrap` line above.
- Retire it for good: `bootout`, then
  `rm ~/Library/LaunchAgents/com.flareaf.flare-mirror.plist`.

A directory is used by one process at a time. While `mirror run` holds it,
`flare devices …` in the same directory is refused with `busy`: stop the
service first (`systemctl stop flare-mirror`, or `launchctl bootout` on a
Mac), then start it again.

## Check on it

```sh
sudo -u flare-mirror flare --dir /var/lib/flare-mirror mirror status
```

It reads only `mirror.status.json`, never the device, so it runs while the
mirror does. It prints one line, the verdict first, for example
`fresh	online	2 devices	0 chats	updated_at 1796929133	last_contact_at 1796929133`,
and exits:

| Exit | Meaning |
|---|---|
| 0 | `fresh`: running and writing the file on time. It can still be offline: the second field says `online` or `offline` |
| 1 | `stopped`, `stale` (not running) or `gap` (no contact with the cell for over 30 days, now); `no_status` if no mirror has run in the directory |
| 3 | `removed`: the mirror was removed from the account. This verdict wins over every other |

`gap` describes the current outage only. Once the mirror reaches its cell
again the verdict returns to `fresh`, though the messages lost in the gap
stay lost; watch the exit code from a monitor if you need to know it
happened.

Pass `--interval` if the mirror runs with one other than 60. With `--json`
it prints one object with `verdict` beside `status`, which holds the file's
fields: `version`, `state` (`online`, `offline`,
`stopping` or `removed`), `since`, `started_at`, `updated_at`,
`last_contact_at`, `last_event_at`, `connected`, `devices`, `chats`,
`last_message_at`. Times are unix seconds. A cron job or a monitor can alert
on a non-zero exit.

## If it stops

Your cell keeps undelivered messages for 30 days (D3). Start the mirror
within that time and it receives what is still queued. Longer than that,
the queued messages that expired are gone from the mirror. A mirror that
stays quiet long enough can also lose its place in your chats, as any
silent device can; it does not come back on its own, only when you choose
**Link back** for it under **Devices** on another device (envelopes rule
E4). Do not count on a
mirror that was down a long time to have caught up: check a few chats on it
before you rely on it, and never remove a device you still need because
of it.

## If your phone is lost

Link the new phone from the mirror, then remove the lost phone:
[restore.md](restore.md).

## What senders see

"Delivered" means one of your devices received a message. With a mirror
running, a sender can see "delivered" while your phone is off. They never
see "read" because of the mirror.

## Updating

Stop the service, install the new `flare` binary, start the service.

## Removing a mirror

On your phone open **Devices**, choose the mirror and remove it (from a CLI
device: `flare devices remove <mirror id>`, then type `remove`). The running
mirror prints `removed: this device was removed from the account; its files are kept`
and exits 3 (0 under the launchd and Compose examples, which pass `--removed-exit 0`).
It never deletes its files. Before you delete the directory,
make sure another device of yours holds your chats: the mirror may be the
last copy. Then, on Linux:

```sh
sudo systemctl disable --now flare-mirror
sudo rm -rf /var/lib/flare-mirror
```

On a Mac:

```sh
launchctl bootout gui/$(id -u)/com.flareaf.flare-mirror
rm ~/Library/LaunchAgents/com.flareaf.flare-mirror.plist
rm -rf ~/.flare-mirror
```
