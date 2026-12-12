# Push (P)

How a cell wakes a device. These numbers are this file's own: a header cites them as `docs/guidelines/push.md P1`.
Sources: ARCHITECTURE.md §5 and §7, and docs/threesix-lineage.md M1 to M9.
`server/src/push/` keeps them: it is the only code that talks to a push
provider, and `service::mailbox::arrived` is the only code that calls it.

**P1. The payload is a constant.** Every wake to APNs, FCM or a
UnifiedPush endpoint is the same bytes, written in the source of the
provider's file (`push::apns::PAYLOAD`, `push::fcm::payload`, whose one
variable part is the device's own token, and `push::unifiedpush::PAYLOAD`).
FCM wakes collapse under `wake`, which replaces only wakes not yet
delivered, so an offline phone keeps the newest. APNs wakes carry no
`apns-collapse-id`: iOS takes it as the notification's identifier, so a
wake would replace an unread notification the app drew for the one before;
the 30-second window bounds what waits for an offline iPhone. A UnifiedPush
wake carries `TTL: 86400` and `Urgency: high`. `wake` takes a mailbox id
and nothing else: nothing about a message can reach a payload. Source:
ARCHITECTURE.md §5.

**P2. A wake names no sender, conversation, text or count.** The phone
drains its mailbox, decrypts and draws the notification itself. The APNs
alert's `loc-key` `WAKE` names a string in the app's own bundle, so a wake
the app could not decrypt in time still reads right without the server
sending any text. Source: ARCHITECTURE.md §5, §7.

**P3. A target the provider refuses for itself is dead, and deleted.**
Dead: APNs 410, and 400 with the reason `BadDeviceToken`,
`DeviceTokenNotForTopic` or `MissingDeviceToken`; FCM 404, and 400 or 403
whose error names `message.token` in a field violation or has the
`errorCode` `SENDER_ID_MISMATCH` or `UNREGISTERED`; UnifiedPush 400, 404
or 410. The target is deleted only if it is still the one the wake used
(`push_delete_if`), so a target registered while the wake was in flight
stays; the device registers a new one when its provider gives it one.
Registration refuses, as `push_target_invalid`, what no provider takes:
an APNs token of hex digits, even in length, at most 200; an FCM token of
`[A-Za-z0-9_:-]`, at most 4,096; a UnifiedPush URL of at most 2,048 bytes
that passes P6. Any other failure keeps the target. Source:
docs/threesix-lineage.md M1 to M9.

**P4. A push target is kept as the device gave it, because a wake is sent
to it.** It is the one kind of token kept in the clear
(`docs/guidelines/keys.md` K3): never logged, never in an answer, never
sent to another cell, and deleted when its device is removed, when it
unregisters, or when its provider reports it dead (P3). Encrypting it on
the cell would put the key beside the database it protects. Source:
ARCHITECTURE.md §7.

**P5. Only the cell's own faults mark a provider failing.** APNs and FCM
each have a flag, set by no answer, a 5xx, a 429, an APNs 403 (its
provider token) or an FCM 401 (its access token), and cleared by a wake
taken or a target found dead. The monitor's `push` is either flag
(`docs/guidelines/observability.md` O5); wakes are still sent meanwhile.
An answer about one target is not a fault, so no device can set `push`.
A UnifiedPush distributor is the person's choice and has no flag. The FCM
access token is fetched by one wake at a time, its RS256 assertion signed
on a blocking thread, and a refused grant is answered from memory for 30
seconds. The service account's key is wiped when it is dropped. The `rsa`
crate signs that assertion and carries RUSTSEC-2023-0071, a timing side
channel with no fix: the cell signs only its own assertions, about once an
hour, in a task no client can time, so it is not reachable. Source:
ARCHITECTURE.md §7.

**P6. A UnifiedPush target reaches the internet only.** The URL is
`https`, port 443 or 1024 and up, and every address its host resolves to
is public unicast: IPv4 less loopback, private, shared, link-local,
`0/8`, `192.0.0/24`, documentation, the 6to4 relay, benchmarking,
multicast and reserved; IPv6 `2000::/3` only, less `2001::/32`,
`2002::/16` and `2001:db8::/32` (an IPv4-mapped address by the IPv4 rule).
It is checked at registration and again before every send, which goes to
the address checked and follows no redirect. A lookup takes one of 16
permits, held by its thread until it ends, and is given up after 5
seconds; with none free, registration answers 503
`push_target_unavailable` and the wake is dropped, so a resolver that
never answers cannot take the threads the store runs on. A device
registers 10 times at once and 10 an hour. `FLARE_PUSH_INSECURE_TARGETS=1`
lifts the rule for local use: refused unless `FLARE_CELL_HOST` is loopback
or ends in `.test`, and logged when the cell opens. Source:
ARCHITECTURE.md §7.

Open: a member of a group can make every device of the group be woken
once each 30 seconds, by sending. Nothing bounds that beyond the group's
send limit (ARCHITECTURE.md §6).
