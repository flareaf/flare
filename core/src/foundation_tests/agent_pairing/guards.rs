//! Guard the disclosure boundary and replay-safe approval (docs/guidelines/agents.md A2, A5).

use super::{
    Cell, HostPairing, Registered, answer, approve, assert_lost_once, check_words, local_agent,
};
use crate::agents::pairing_payload::PayloadError;
use crate::outcome::{Agents, DecidePairing, Event, FindPairing, PairingDecision, PairingDetails};
use crate::pake::PakeError;
use crate::support::proxy::{BlobFault, Proxy};

#[tokio::test]
async fn agent_pairing_invalid_unknown_or_wrong_code_never_discloses_details() {
    let cell = Cell::start().await;
    let sponsor = Registered::original(&cell, "Sponsor", false).await;
    for code in ["", "1234 5678", "1234-123x"] {
        assert_eq!(sponsor.core.find_pairing(code).await, FindPairing::Invalid);
    }
    assert_eq!(
        sponsor.core.find_pairing("0000-0000").await,
        FindPairing::NoAgentWaiting
    );

    let mut host = HostPairing::open(&cell.addr).await;
    let (selector, password) = host.code.split_once('-').unwrap();
    let different = (password.parse::<u16>().unwrap() + 1) % 10_000;
    answer(
        &sponsor.core,
        &host.id,
        &format!("{selector}-{different:04}"),
    )
    .await;
    assert!(matches!(
        host.leave_details(false).await,
        Err(PayloadError::Pake(PakeError::Confirm))
    ));
    host.assert_unapproved("answered").await;
    assert_eq!(
        sponsor.core.decide_pairing(&host.id, approve(vec![])).await,
        DecidePairing::Invalid
    );
    assert!(matches!(sponsor.core.agents().await, Agents::List { agents } if agents.is_empty()));
}

#[tokio::test]
async fn agent_pairing_bad_host_tag_refuses_authenticated_details_without_display() {
    let cell = Cell::start().await;
    let sponsor = Registered::original(&cell, "Sponsor", false).await;
    let mut host = HostPairing::open(&cell.addr).await;
    answer(&sponsor.core, &host.id, &host.code).await;
    // The real cell accepted a claim-authenticated, device-signed PUT with
    // intentionally wrong Ta. The cell does not interpret the PAKE payload.
    host.leave_details(true).await.unwrap();
    host.assert_unapproved("detailed").await;
    assert!(matches!(
        sponsor.core.pairing_details(&host.id).await,
        PairingDetails::Mismatch
    ));
    host.assert_unapproved("refused").await;
    assert!(matches!(
        sponsor.core.pairing_details(&host.id).await,
        PairingDetails::Ended
    ));
    assert!(matches!(sponsor.core.agents().await, Agents::List { agents } if agents.is_empty()));
}

#[tokio::test]
async fn agent_pairing_lost_approval_and_unavailable_roster_reconcile_after_restart() {
    let mut cell = Cell::start().await;
    let host_addr = cell.addr.clone();
    let proxy = Proxy::start(cell.port).await;
    cell.addr.base.clone_from(&proxy.base);
    let sponsor = Registered::original(&cell, "Sponsor", false).await;
    let mut pairing = HostPairing::open(&host_addr).await;
    check_words(&sponsor.core, &mut pairing).await;
    let decision = format!("PUT /v1/pairings/{}/decision ", pairing.id);
    *proxy.lose.lock().unwrap() = Some(decision.clone());
    proxy.fault(
        "GET /v1/agents ",
        BlobFault::Refuse {
            status: 503,
            code: "unavailable",
            retry_after: None,
            after_forward: false,
        },
    );
    assert_eq!(
        sponsor
            .core
            .decide_pairing(&pairing.id, approve(vec![]))
            .await,
        DecidePairing::Confirming
    );
    assert_lost_once(&proxy, &decision, 200);
    assert!(proxy.seen.lock().unwrap().iter().any(|entry| {
        entry.request.starts_with("GET /v1/agents ")
            && entry.signed
            && entry.status.contains(" 503 ")
    }));
    let host = pairing.claim().await;
    assert!(local_agent(&sponsor.core, &host.id).await.is_none());
    drop(sponsor.core);

    let (reopened, events) = sponsor.install.open();
    assert!(matches!(
        reopened.pairing_details(&pairing.id).await,
        PairingDetails::Ended
    ));
    // With no in-memory PAKE exchange, the existing durable approval wins
    // even over a different tap; recovery must not make a second decision PUT.
    assert_eq!(
        reopened
            .decide_pairing(&pairing.id, PairingDecision::Refuse)
            .await,
        DecidePairing::Approved {
            agent_id: host.id.clone(),
            chat_id: None
        }
    );
    assert_lost_once(&proxy, &decision, 200);
    let saved = local_agent(&reopened, &host.id).await.unwrap();
    assert_eq!(saved.key, host.key);
    assert_eq!(saved.card.as_deref(), Some(host.card.as_slice()));
    assert_eq!(saved.envelope.unwrap(), host.mls.envelope().unwrap());
    assert!(
        events
            .lock()
            .unwrap()
            .iter()
            .any(|event| matches!(event, Event::AgentsChanged))
    );
    assert!(proxy.seen.lock().unwrap().iter().any(|entry| {
        entry.request.starts_with("GET /v1/agents ")
            && entry.signed
            && entry.status.contains(" 200 ")
    }));
}
