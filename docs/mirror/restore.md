# Restore a lost phone from your mirror

Your phone is gone and your mirror is running. The mirror links the new
phone, sends it your history, then removes the old phone. You need the new
phone and a terminal on the mirror's machine. Over SSH, log in with
`ssh -t <host>` and run every command in that session: the mirror reads
the word `approve` and the code from the terminal, never from a pipe (M7),
so a command with stdin piped through `ssh` is refused with `no_terminal`.

The commands use the Linux layout from the [README](README.md): the
`flare-mirror` user and `/var/lib/flare-mirror`. If your account is not on
the default cell, add the same `--url https://<your cell>` to every
command. Each step shows the line the command prints.

The new phone must be a build for the same server as your account. A
phone opens its link window on the server it was built for, and a mirror
on another server refuses it with `foreign_server`; **Use another server**
on Welcome changes where a new account signs up, not where a phone links.
The store app is flareaf.com's, so it restores an account on flareaf.com
only. For an account on another server, install a build made for that
server.

1. **On the new phone**, install Flare and choose **I already use Flare**.
   Pass the age check if it is shown, then give the phone a name and tap
   **Show link code**. The link screen shows a QR code and **Share link**.
   The mirror cannot scan, so tap **Share link** and send the link to the
   computer you will SSH from (a note to yourself, AirDrop, a password
   manager). Leave the phone on this screen.

2. **Log in to the mirror and stop its service.** A directory is used by
   one process at a time, and `devices` is refused with `busy` while
   `mirror run` holds it:

   ```sh
   ssh -t <host>
   sudo systemctl stop flare-mirror
   ```

3. **Approve the new phone from the mirror**, in the same session:

   ```sh
   sudo -u flare-mirror flare --dir /var/lib/flare-mirror devices approve -
   ```

   `-` reads the link from the terminal and keeps it out of your shell
   history. Paste the link, press Enter, then Ctrl-D.

   It prints `<phone name> (<platform>) asked to join this account …` and
   `Give <phone name> this account. Type approve to go on:`. Type
   `approve`. It prints `Code: …` and `Type this code on <phone name>.`
   Type that code on the phone and tap **Link this device**. Keep Flare
   open on the phone; when it finishes, the command prints
   `linked <phone name> as <id>` and ends (it waits up to two minutes,
   `--wait`).

4. **Send the phone your history now**. Find the new phone's id, then send:

   ```sh
   sudo -u flare-mirror flare --dir /var/lib/flare-mirror devices list
   sudo -u flare-mirror flare --dir /var/lib/flare-mirror devices send-history '<new phone id>'
   ```

   `devices list` prints one line per device: id, name, and
   `(this device)` or `last seen <time>`. `send-history` keeps trying for up
   to two minutes while the phone is being added, then prints one of:

   - `history sent`: done.
   - `history already_sent`: this mirror sent it before; nothing to do.
   - `history_pending` (exit 1): the export is still running. It finishes
     only while the mirror is online: start the service (step 5), wait a few
     minutes, stop it again and run `send-history` once more, or leave the
     service running and let the history arrive by itself.

   Without this step the history arrives by itself after 24 hours
   (ARCHITECTURE.md D12), but only while the mirror runs.

5. **Start the service again**:

   ```sh
   sudo systemctl start flare-mirror
   ```

   The phone shows your chats as the history arrives.

6. **Check the phone before you remove anything.** Open a few chats on the
   new phone and see that their messages are there. Until they are, the
   mirror may be the only copy you have: never remove it, and never remove
   a device you still need.

7. **Remove the lost phone.** On the new phone open **Settings → Devices**,
   choose the old phone and remove it. From the mirror instead, with the
   service stopped:

   ```sh
   sudo -u flare-mirror flare --dir /var/lib/flare-mirror devices remove '<old phone id>'
   ```

   Type `remove`. It prints `<old phone id> removed` when the old phone is
   already out of every chat, or `<old phone id> removing` when the mirror
   still has to take it out. Either way, start the service again
   (`sudo systemctl start flare-mirror`); after `removing`, leave it running
   a few minutes so it can finish.

## What does not come back

- Anything the mirror did not receive: messages from before it was linked
  beyond the history it was sent, and messages lost in a gap of more than
  30 days (M5).
- Attachments. A history send carries messages only, never attachments,
  even the ones the mirror downloaded; those stay on the mirror.
- Disappearing messages that have expired.
- Nothing else: Flare keeps no copy of your account, so your devices and
  this mirror are the only way back in.
