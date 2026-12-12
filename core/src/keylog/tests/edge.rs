//! Fail-closed key-log edges and transactional monitor candidates
//! (docs/guidelines/keys.md K5, K6).

use super::*;

fn vector_wires() -> Vec<[u8; leaf::WIRE_LEN]> {
    texts(&case(KEY_LOG, "root_of_8"), "leaves")
        .iter()
        .map(|data| unb64url(data).unwrap()[18..].try_into().unwrap())
        .collect()
}

fn page(
    start: u64,
    wires: &[[u8; leaf::WIRE_LEN]],
    frontier: &[Hash],
    head: LogHead,
) -> LeavesPage {
    LeavesPage {
        start,
        leaves: wires.iter().map(|wire| b64url(wire)).collect(),
        frontier: frontier.iter().map(|hash| b64url(hash)).collect(),
        head,
    }
}

#[test]
fn signed_heads_expire_in_both_clock_directions() {
    let trust = trust();
    let head = contract_head();
    assert!(trust.verify_head(&head, &head, AS_OF + 3600).is_some());
    assert!(trust.verify_head(&head, &head, AS_OF - 3600).is_some());
    assert!(trust.verify_head(&head, &head, AS_OF + 3601).is_none());
    assert!(trust.verify_head(&head, &head, AS_OF - 3601).is_none());
}

#[test]
fn only_new_heads_need_freshness_but_they_cannot_roll_back_or_fork() {
    let trust = trust();
    let head = contract_head();
    let same = signed(
        head.size,
        bytes(&head.root).unwrap(),
        "2027-01-15T10:00:00Z",
    );
    assert!(trust.verify_head(&same, &head, AS_OF + 7200).is_some());
    let fork = signed(head.size, [1; 32], DATE);
    assert!(trust.verify_head(&fork, &head, AS_OF).is_none());
    let rollback = signed(head.size - 1, [1; 32], DATE);
    assert!(trust.verify_head(&rollback, &head, AS_OF).is_none());
    let zero = signed(0, tree::root(&[]), DATE);
    assert!(trust.verify_head(&zero, &head, AS_OF).is_none());
    let mut wrong_key = head.clone();
    wrong_key.vrf_key = b64url(&SecretKey::from_seed(&[1; 32]).public().to_bytes());
    assert!(trust.verify_head(&wrong_key, &head, AS_OF).is_none());
}

#[test]
fn growth_requires_consistency_from_the_exact_requested_head() {
    let trust = trust();
    let fixture = case(KEY_LOG, "consistency");
    let start = signed(3, b(&fixture, "first_root"), DATE);
    let mut head = contract_head();
    head.consistency = texts(&fixture, "proof");
    assert!(trust.verify_head(&head, &start, AS_OF).is_some());
    let other = signed(2, b(&case(KEY_LOG, "root_of_2"), "root"), DATE);
    assert!(trust.verify_head(&head, &other, AS_OF).is_none());
    head.consistency.clear();
    assert!(trust.verify_head(&head, &start, AS_OF).is_none());
    head.consistency = vec![b64url(&[0; 32]); 66];
    assert!(trust.verify_head(&head, &start, AS_OF).is_none());
}

#[test]
fn lookup_refuses_a_different_name_even_when_the_echo_is_changed() {
    let trust = trust();
    let head = contract_head();
    let mut record = lookup(&case(KEY_LOG, "lookup"));
    assert!(trust.verify_lookup(&record, "vera", &head, AS_OF).is_none());
    record.handle = "vera".into();
    assert!(trust.verify_lookup(&record, "vera", &head, AS_OF).is_none());
}

#[test]
fn inclusion_rejects_the_key_leaf_out_of_range_indices_and_extra_siblings() {
    let head = contract_head();
    let trust = trust();
    let mut record = lookup(&case(KEY_LOG, "lookup"));
    let correct = record.log_proof.index;
    for index in [0, head.size, u64::MAX] {
        record.log_proof.index = index;
        assert!(trust.verify_lookup(&record, "sam", &head, AS_OF).is_none());
    }
    record.log_proof.index = correct;
    record.log_proof.inclusion.push(b64url(&[0; 32]));
    assert!(trust.verify_lookup(&record, "sam", &head, AS_OF).is_none());
}

#[test]
fn a_take_and_an_account_proof_bind_the_supplied_input() {
    let head = contract_head();
    let trust = trust();
    let handle = case(VRF, "flare_handle");
    let mut taken = Taken {
        slot: s(&handle, "slot").into(),
        vrf_proof: s(&handle, "proof").into(),
    };
    assert_eq!(trust.taken_slot(&taken, "sam"), Some(b(&handle, "slot")));
    assert!(trust.taken_slot(&taken, "other").is_none());
    taken.slot = b64url(&[0; 32]);
    assert!(trust.taken_slot(&taken, "sam").is_none());

    let wires = vector_wires();
    let subtree = |wires: &[[u8; leaf::WIRE_LEN]]| {
        tree::root(&frontier_for(wires.iter().map(Leaf::hash_wire)))
    };
    let proof = LogProof {
        head: head.clone(),
        index: 1,
        inclusion: [&wires[..1], &wires[2..4], &wires[4..]]
            .into_iter()
            .map(|wires| b64url(&subtree(wires)))
            .collect(),
        vrf_proof: s(&case(VRF, "flare_account"), "proof").into(),
        opening: s(&case(KEY_LOG, "leaf_account"), "opening").into(),
    };
    assert!(
        trust
            .verify_account(&proof, [1; 32], &head, AS_OF)
            .is_some()
    );
    assert!(
        trust
            .verify_account(&proof, [2; 32], &head, AS_OF)
            .is_none()
    );
}

#[test]
fn first_leaf_pin_checks_signed_prefix_and_requires_the_zero_slot() {
    let cell = signing_key().verifying_key();
    let wires = vector_wires();
    let mut head = signed(2, b(&case(KEY_LOG, "root_of_2"), "root"), DATE);
    let preview = page(0, &wires[..1], &[], head.clone());
    assert!(pin(&cell, &preview, &head, AS_OF).is_none());
    head.consistency = vec![b64url(&Leaf::hash_wire(&wires[1]))];
    assert_eq!(pin(&cell, &preview, &head, AS_OF), Some(vrf()));

    let mut wrong = wires[0];
    wrong[1] = 1;
    let head = signed(1, Leaf::hash_wire(&wrong), DATE);
    assert!(pin(&cell, &page(0, &[wrong], &[], head.clone()), &head, AS_OF).is_none());
}

#[test]
fn advancing_a_lookup_checkpoint_cannot_store_another_signed_branch() {
    let trusted = trust();
    let wires = vector_wires();
    let base = frontier_for(wires[..3].iter().map(Leaf::hash_wire));
    let kept = Kept {
        size: 3,
        head: signed(3, tree::root(&base), DATE),
        frontier: base.clone(),
    };
    let mut proof_head = contract_head();
    proof_head.consistency = texts(&case(KEY_LOG, "consistency"), "proof");
    let mut monitor = Monitor::extend(&trusted, &kept, &proof_head, &[], AS_OF).unwrap();

    let mut fork = wires.clone();
    fork[7][0] ^= 1;
    fork.push(wires[7]);
    let root = tree::root(&frontier_for(fork.iter().map(Leaf::hash_wire)));
    assert!(
        monitor
            .fold(page(3, &fork[3..], &base, signed(9, root, DATE)), AS_OF)
            .is_none()
    );
    assert_eq!(monitor.at(), 3);
    proof_head.consistency.clear();
    assert!(matches!(
        monitor.fold(page(3, &wires[3..], &base, proof_head), AS_OF),
        Some(Step::Complete { kept, .. }) if kept.size == 8
    ));
}

#[test]
fn monitor_publishes_only_the_verified_candidate_and_preserves_raw_unknown_kinds() {
    let trust = trust();
    let mut wires = vector_wires();
    let slot = b(&case(KEY_LOG, "leaf_binding"), "slot");
    let slots = [(slot, 4)];
    wires[5][0] = 99;
    wires[6][0] = leaf::KEY;
    wires[7][0] = 100;
    let front = |wires: &[[u8; leaf::WIRE_LEN]]| frontier_for(wires.iter().map(Leaf::hash_wire));
    let first = signed(3, tree::root(&front(&wires[..3])), DATE);
    let signed_head = signed(8, tree::root(&front(&wires)), DATE);
    let mut monitor = Monitor::bootstrap(&trust, &first, &slots, AS_OF).unwrap();
    assert!(matches!(
        monitor.fold(page(0, &wires[..4], &[], signed_head.clone()), AS_OF),
        Some(Step::More)
    ));
    let mut bad = wires[4..].to_vec();
    bad[1][0] = 98;
    assert!(
        monitor
            .fold(page(4, &bad, &[], signed_head.clone()), AS_OF)
            .is_none()
    );
    assert_eq!(monitor.at(), 4);
    assert!(
        monitor
            .fold(page(3, &wires[3..], &[], signed_head.clone()), AS_OF)
            .is_none()
    );
    assert!(
        monitor
            .fold(page(4, &[], &[], signed_head.clone()), AS_OF)
            .is_none()
    );
    let Some(Step::Complete { kept, seen }) =
        monitor.fold(page(4, &wires[4..], &[], signed_head), AS_OF)
    else {
        panic!("verified candidate did not complete")
    };
    assert_eq!(kept.size, 8);
    assert_eq!(kept.frontier, front(&wires));
    assert_eq!(
        seen.iter()
            .map(|seen| (seen.index, seen.kind))
            .collect::<Vec<_>>(),
        [(5, 99), (6, leaf::KEY)]
    );
    let result = report(&seen, (slot, 4), (&[0x33; 32], &[3; 32]), &[Act::Take], 0).unwrap();
    assert_eq!(
        result,
        Report {
            consumed: 0,
            foreign: vec![5],
            foreign_keys: vec![6],
            ..Report::default()
        }
    );
}

#[test]
fn a_served_frontier_only_counts_when_it_matches_the_historical_anchor() {
    let trust = trust();
    let start = signed(
        3,
        b(&case(KEY_LOG, "root_of_3"), "root"),
        "2027-01-15T06:00:00Z",
    );
    let mut monitor = Monitor::resume(&trust, &start, &[]).unwrap();
    let wires = vector_wires();
    let frontier = frontier_for(wires[..3].iter().map(Leaf::hash_wire));
    let mut wrong = frontier.clone();
    wrong[0][0] ^= 1;
    assert!(
        monitor
            .fold(page(3, &wires[3..], &wrong, contract_head()), AS_OF)
            .is_none()
    );
    let step = monitor.fold(page(3, &wires[3..], &frontier, contract_head()), AS_OF);
    let Some(Step::Complete { kept, seen }) = step else {
        panic!("valid frontier refused")
    };
    assert!(seen.is_empty());
    assert_eq!(Monitor::new(&trust, &kept, &[]).unwrap().at(), 8);
}

#[test]
fn resumed_act_order_distinguishes_a_server_free_from_the_next_own_free() {
    let slot = [4; 32];
    let opening = [5; 32];
    let key = [6; 32];
    let binding = leaf::commitment(&opening, &key);
    let tombstone = leaf::tombstone_commitment(&opening, &key);
    let seen = |index, kind, commitment| Seen {
        index,
        slot,
        kind,
        commitment,
    };
    let acts = [Act::Take, Act::Free];
    let first = report(
        &[
            seen(1, leaf::BINDING, binding),
            seen(2, leaf::TOMBSTONE, tombstone),
            seen(3, leaf::BINDING, binding),
        ],
        (slot, 2),
        (&opening, &key),
        &acts,
        0,
    )
    .unwrap();
    assert_eq!(
        first,
        Report {
            consumed: 1,
            server_tombstones: vec![2],
            ..Report::default()
        }
    );
    let next = report(
        &[
            seen(4, leaf::TOMBSTONE, [0; 32]),
            seen(5, leaf::TOMBSTONE, tombstone),
            seen(6, leaf::BINDING, binding),
        ],
        (slot, 2),
        (&opening, &key),
        &acts,
        first.consumed,
    )
    .unwrap();
    assert_eq!(
        next,
        Report {
            consumed: 2,
            server_tombstones: vec![4],
            foreign: vec![6],
            ..Report::default()
        }
    );
}
