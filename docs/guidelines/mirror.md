# Mirror (M)

What a mirror may do. A mirror is the person's own copy of their history,
kept by a headless device on a machine they own (ARCHITECTURE.md D6). A
header cites these rules as `docs/guidelines/mirror.md M1`. How to set one
up, run it and restore a phone from it is in [docs/mirror/](../mirror/README.md)
and [docs/mirror/restore.md](../mirror/restore.md).

**M1. A mirror is a device of the person's account, run by the person.** It
is linked like any other device (D5, D12) and listed among them. Flare runs
none: no cell, no hosted service and no operator keeps a mirror for anyone.
Source: ARCHITECTURE.md D6; docs/legal-position.md.

**M2. A mirror never sends and never marks read.** It receives and stores;
it writes no message, reaction or read receipt, so nobody sees a message
as read because a mirror took it (D10). A directory becomes a mirror's
only when it is linked as one: `flare link --mirror <name>` leaves
`mirror.role` in it before the link window opens, and nothing removes it.
`flare mirror run` starts only there and refuses any other directory
(`not_a_mirror`), so an ordinary device never turns into a mirror; its
hints point an ordinary device to `flare listen`. The role is fixed when
the directory is first linked (`role`): `flare link` finishing an
unpublished link keeps it, and a marked directory, even one whose link
failed, takes no `flare create` and no ordinary link. Every command in a
mirror's directory that would send, react, join or change a chat, or mark
one read is refused (`mirror`), checked again once the device's lock is
held. Device
administration still runs there, and the protocol traffic core needs to
stay a member and receive history still goes out: commits, key updates
and the encrypted history receipt it queues into the account's own group.
Source: ARCHITECTURE.md D10; `core/src/history/receive.rs`.

**M3. A mirror prints and writes no message text, name or chat title.**
`flare mirror run`, `flare mirror status` and the status file hold state,
counts and times only, never an id. Interactive commands run by the person
at the terminal, such as `flare devices list`, may print device names and
ids to them. What a mirror keeps stays in its encrypted store (E2). Source:
envelopes.md E2; observability.md.

**M4. A mirror's directory is owner-only and its key file 0600.** The
directory is mode 0700 and the key file 0600, the mode the CLI writes it
with and checks before anything else runs; the mirror refuses to run when
either is wider. `flare link` and `flare mirror run` refuse an existing
directory others can reach before opening it, and say to run `chmod 700`;
flare never changes the mode itself. Source: `cli/src/keys.rs`.

**M5. A mirror reaches its cell within the mailbox's 30 days.** Past that a
mailbox's items expire (delivery.md D3), so a mirror that stays away longer
has lost history. The status file records `last_contact_at`, the last time
the mirror reached its cell, and `since`, when its first run in the
directory started, kept across restarts. A gap is measured from
`last_contact_at`, or from `since` before any contact, never from the time
the file was last written: a mirror that runs but stays offline keeps
writing the file. Contact counts only while the mirror is online, never
while it connects again, and a gap is judged before contact moves on, so a
gap over 30 days is reported, never hidden. Source: delivery.md D3.

**M6. A mirror ends when its device is removed.** Its status file says
`removed`, and `flare mirror status` exits 3 for it whatever the run
exited with: supervisors and scripts read that. The run exits 3, or 0 when
started with `--removed-exit 0` for a supervisor that restarts every
failure and cannot skip one code (launchd), so a removed mirror stays
stopped. It keeps its files for the person to delete; it never deletes
them itself. Source: ARCHITECTURE.md D5.

**M7. A mirror approves another device only with a person at the
terminal.** The code is shown on the approving device and typed on the new
one (D12, keys.md K8); there is no unattended flag. The word that confirms
and the code are read from the controlling terminal, never from stdin, so
a pipe or a script cannot answer them; with no terminal the command is
refused (`no_terminal`). A link may still come from stdin. Source:
ARCHITECTURE.md D12; keys.md K8.
