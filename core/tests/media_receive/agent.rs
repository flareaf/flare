//! A real Core host pairs and joins only the destination room
//! (ARCHITECTURE.md §6; docs/guidelines/agents.md A5; envelopes.md E4).

use flare_core::outcome::{
    AddAgent, AiLine, AnswerPairing, ChatAgents, ChatKind, ChatState, Chats, DecidePairing,
    FindPairing, PairAnswered, PairApproved, PairOpen, PairingDecision, PairingDetails, Roles,
    Scope,
};
use flare_core::{CellAddr, Core};

use crate::support::{Device, Running, eventually};

pub(super) const LABEL: &str = "Archive reader";

/// Pairs a host with `roles` for just `chat` and waits until it has joined.
/// Returns the running host, then its install (dropped after it), then the
/// sponsor's id for the agent.
pub(super) async fn admit(
    addr: &CellAddr,
    sponsor: &Core,
    chat: &str,
    roles: Roles,
) -> (Running, Device, String) {
    let device = Device::new(addr);
    let (host, _) = device.open();
    let label = LABEL;
    let ai = AiLine {
        name: "Paired model".into(),
        vendor: "Test vendor".into(),
    };
    let opened = host.agent_pair_open(label, Some(ai.clone())).await;
    let PairOpen::Opened { code, .. } = opened else {
        panic!("could not open the host pairing: {opened:?}");
    };
    let FindPairing::Found { pairing_id } = sponsor.find_pairing(&code).await else {
        panic!("the sponsor should find the host pairing");
    };
    assert_eq!(
        sponsor.answer_pairing(&pairing_id).await,
        AnswerPairing::Answered
    );
    let PairAnswered::Words { words } = host.agent_pair_answered().await else {
        panic!("the host should confirm its details");
    };
    let PairingDetails::Ready { view } = sponsor.pairing_details(&pairing_id).await else {
        panic!("the sponsor should see the host's confirmed details");
    };
    assert_eq!(view.check_words, words.each_ref().map(String::as_str));
    let scope = Scope {
        label: label.into(),
        ai,
        roles,
        chats: vec![chat.to_owned()],
        days: 5,
    };
    let DecidePairing::Approved { agent_id, .. } = sponsor
        .decide_pairing(&pairing_id, PairingDecision::Approve(scope))
        .await
    else {
        panic!("the sponsor should approve just the destination");
    };
    assert!(matches!(
        host.agent_pair_approved().await,
        PairApproved::Approved { .. }
    ));
    drop(host);
    let host = device.start();
    eventually("the approved host has received its sponsor chat", || async {
        matches!(host.core.chats().await, Chats::Ok { chats }
            if chats.iter().any(|chat| chat.kind == ChatKind::Agent && chat.state == ChatState::Active))
        .then_some(())
    })
    .await;
    assert_eq!(sponsor.add_agent(chat, &agent_id).await, AddAgent::Queued);
    eventually(
        "the paired agent has actually joined the destination",
        || async {
            matches!(sponsor.chat_agents(chat).await, ChatAgents::List { agents }
            if agents.iter().any(|agent| agent.present && agent.badge.label == label))
            .then_some(())
        },
    )
    .await;
    (host, device, agent_id)
}
