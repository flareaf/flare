//! Reference cursors are positions of one list and one scope only
//! (docs/guidelines/app.md F3).

use super::list::{issue_cursor, parse_cursor};
use crate::outcome::ReferenceKind;
use crate::store::references::{After, Row};

#[test]
fn a_cursor_reads_back_for_its_own_list_and_scope_and_nothing_else_parses() {
    let row = Row {
        chat_id: "chat.with dots".into(),
        message_id: "AAAAAAAAAAAAAAAAAAAAAA".into(),
        at: 1_700_000_000_000,
        actor: None,
    };
    let after = After {
        at: row.at,
        chat_id: row.chat_id.clone(),
        message_id: row.message_id.clone(),
    };
    for scope in [None, Some("chat.with dots")] {
        let text = issue_cursor(ReferenceKind::Pinned, scope, &row);
        assert_eq!(
            parse_cursor(&text, ReferenceKind::Pinned, scope),
            Some(after.clone())
        );
        assert_eq!(parse_cursor(&text, ReferenceKind::Saved, scope), None);
    }
    let all = issue_cursor(ReferenceKind::Saved, None, &row);
    assert_eq!(
        parse_cursor(&all, ReferenceKind::Saved, Some("other")),
        None
    );
    let one = issue_cursor(ReferenceKind::Saved, Some("one"), &row);
    assert_eq!(parse_cursor(&one, ReferenceKind::Saved, None), None);
    for forged in [
        "",
        "p",
        "p.*.1.Y2hhdA",
        "p.*.1..bQ",
        "p.*.1.Y2hhdA.",
        "p..1.Y2hhdA.bQ",
        "p.*..Y2hhdA.bQ",
        "p.*.-1.Y2hhdA.bQ",
        "p.*.+1.Y2hhdA.bQ",
        "p.*.99999999999999999999.Y2hhdA.bQ",
        "p.*.1.Y2hhdA.bQ.extra",
        "p.*.1.!!.bQ",
        "p.*.1.__8.bQ",
    ] {
        assert_eq!(
            parse_cursor(forged, ReferenceKind::Pinned, None),
            None,
            "{forged}"
        );
    }
    assert!(parse_cursor("p.*.1.Y2hhdA.bQ", ReferenceKind::Pinned, None).is_some());
}

#[test]
fn a_fast_clock_pin_and_a_later_unpin_converge_on_both_devices()
-> Result<(), crate::store::StoreError> {
    use crate::store::history::rows::tests::{live, store};
    use crate::store::messages::State;
    use crate::store::references::{Pin, apply_pin, pin};

    use super::{in_bound, next_stamp};

    const FAST: [u8; 32] = [1; 32];
    const PEER: [u8; 32] = [2; 32];
    let now = 1_767_225_600_000;
    let (sender, peer) = (store()?, store()?);
    let id = live(&sender, "local", 1, 1, State::Received)?.message.id;
    live(&peer, "local", 1, 1, State::Received)?;

    // Four minutes fast: inside the bound, so both keep the stamp as sent.
    let pinned = Pin {
        pinned: true,
        at: next_stamp(None, now + 240_000),
        actor: FAST,
        event: "fast".into(),
    };
    assert!(in_bound(pinned.at, now));
    // The peer's unpin follows the stamp it stored, not its own clock.
    let current = pin(&peer, "local", &id)?;
    assert_eq!(current, None);
    for device in [&sender, &peer] {
        apply_pin(device, "local", &id, &pinned)?;
    }
    let unpinned = Pin {
        pinned: false,
        at: next_stamp(pin(&peer, "local", &id)?.map(|pin| pin.at), now),
        actor: PEER,
        event: "later".into(),
    };
    assert!(unpinned.at > pinned.at && in_bound(unpinned.at, now));
    for device in [&sender, &peer] {
        assert!(apply_pin(device, "local", &id, &unpinned)?);
        assert_eq!(pin(device, "local", &id)?, Some(unpinned.clone()));
    }
    // Further ahead than a timer change may be, every device refuses it.
    assert!(!in_bound(now + 300_001, now));
    assert!(!in_bound(0, now));
    Ok(())
}

#[test]
fn a_slow_and_a_fast_device_bound_a_pin_by_the_same_corrected_clock()
-> Result<(), crate::store::StoreError> {
    use crate::store::history::rows::tests::{live, store};
    use crate::store::messages::State;
    use crate::store::references::{Pin, apply_pin, pin};

    use super::{corrected, in_bound, next_stamp};

    const SIX_MINUTES: i64 = 360;
    let truth: u64 = 1_767_225_600_000;
    // Six minutes either side of the cell, each correcting by the cell's
    // clock as it syncs: their own wall clocks fall on opposite sides of
    // the five-minute cutoff of a stamp made at the cell's time.
    let slow = corrected(truth - 360_000, SIX_MINUTES);
    let fast = corrected(truth + 360_000, -SIX_MINUTES);
    assert_eq!((slow, fast), (truth, truth));
    assert!(
        !in_bound(truth + 1, truth - 360_000),
        "the slow wall clock alone"
    );

    let (slow_store, fast_store) = (store()?, store()?);
    let id = live(&slow_store, "local", 1, 1, State::Received)?
        .message
        .id;
    live(&fast_store, "local", 1, 1, State::Received)?;
    let pinned = Pin {
        pinned: true,
        at: next_stamp(None, fast),
        actor: [1; 32],
        event: "fast".into(),
    };
    let unpinned = Pin {
        pinned: false,
        at: next_stamp(Some(pinned.at), slow),
        actor: [2; 32],
        event: "slow".into(),
    };
    for (action, bound) in [(&pinned, slow), (&unpinned, fast)] {
        assert!(in_bound(action.at, bound));
        for device in [&slow_store, &fast_store] {
            apply_pin(device, "local", &id, action)?;
        }
    }
    for device in [&slow_store, &fast_store] {
        assert_eq!(pin(device, "local", &id)?, Some(unpinned.clone()));
    }
    Ok(())
}
