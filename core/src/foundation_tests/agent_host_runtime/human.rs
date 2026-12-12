//! A paired host keeps its Read capability on the legacy host path but can
//! use none of a person's history, marker or search operations, even with a
//! valid id it has seen (ARCHITECTURE.md §6; agents.md A3; app.md F3).

use super::{Cell, Registered, Run, active_group};
use crate::outcome::{
    AiLine, Anchor, AnswerPairing, DecidePairing, FindPairing, MarkRead, Messages, PairAnswered,
    PairApproved, PairOpen, PairingDecision, PairingDetails, Roles, Scope, SearchOptions,
    SearchPage, Send, Window,
};
use crate::store::chats;
use crate::support::{Device, eventually};

#[tokio::test]
async fn human_window_refuses_agent() {
    let cell = Cell::start().await;
    let sponsor = Registered::original(&cell, "Ana", false).await;
    let disk = Device::new(&cell.addr);
    let (host, _) = disk.open();
    let ai = AiLine {
        name: "Paired model".into(),
        vendor: "Model vendor".into(),
    };
    let PairOpen::Opened { code, .. } = host.agent_pair_open("Reader", Some(ai.clone())).await
    else {
        panic!("open host pairing");
    };
    let FindPairing::Found { pairing_id } = sponsor.core.find_pairing(&code).await else {
        panic!("find host pairing");
    };
    assert_eq!(
        sponsor.core.answer_pairing(&pairing_id).await,
        AnswerPairing::Answered
    );
    assert!(matches!(
        host.agent_pair_answered().await,
        PairAnswered::Words { .. }
    ));
    assert!(matches!(
        sponsor.core.pairing_details(&pairing_id).await,
        PairingDetails::Ready { .. }
    ));
    let approval = PairingDecision::Approve(Scope {
        label: "Reader".into(),
        ai,
        roles: Roles {
            read: true,
            ..Roles::default()
        },
        chats: Vec::new(),
        days: 1,
    });
    let DecidePairing::Approved { agent_id, .. } =
        sponsor.core.decide_pairing(&pairing_id, approval).await
    else {
        panic!("approve known subject");
    };
    assert!(matches!(
        host.agent_pair_approved().await,
        PairApproved::Approved { .. }
    ));
    let worker = Run::start(&sponsor.core);
    host.drain().await.unwrap();
    let private = eventually("exact sponsor room", || {
        active_group(&sponsor.core, &agent_id)
    })
    .await;
    drop(worker);
    host.drain().await.unwrap();
    let sponsor_chat = sponsor.chat(&private).await;
    let host_chat = host
        .with_session(|s| Ok(chats::by_group(s.store.conn(), &private)?.unwrap().id))
        .await
        .unwrap();
    let text = "Words only a person pages through";
    assert!(matches!(
        sponsor.core.send(&sponsor_chat, text.into()).await,
        Send::Queued { .. }
    ));
    sponsor.core.flush().await.unwrap();
    host.drain().await.unwrap();
    // The host's Read capability still reads the room on its own path.
    let Messages::Ok { messages, .. } = host.messages(&host_chat, None, None).await else {
        panic!("the host reads its sponsor room");
    };
    let seen = messages.iter().find(|m| m.text == text).unwrap();
    let (seen, cursor) = (seen.id.clone(), seen.cursor.clone());

    for anchor in [
        Anchor::Latest,
        Anchor::FirstUnread,
        Anchor::Around {
            message_id: seen.clone(),
        },
    ] {
        assert_eq!(
            host.window(&host_chat, anchor, None).await,
            Window::NotFound
        );
    }
    assert_eq!(
        host.mark_seen(&host_chat, &seen, &cursor).await,
        MarkRead::NotFound
    );
    assert_eq!(
        host.search_page("pages", SearchOptions::default()).await,
        SearchPage::Failed
    );
    let scoped = SearchOptions {
        chat_id: Some(host_chat.clone()),
        ..SearchOptions::default()
    };
    assert_eq!(host.search_page("pages", scoped).await, SearchPage::Failed);
    // The sponsor, a person, opens the same room and finds the same row.
    let Window::Ok { messages, .. } = sponsor
        .core
        .window(&sponsor_chat, Anchor::Latest, None)
        .await
    else {
        panic!("the sponsor opens the agent room");
    };
    assert!(messages.iter().any(|m| m.text == text));
}
