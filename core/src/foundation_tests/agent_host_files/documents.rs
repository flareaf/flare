//! A held document's outcome belongs to its initiating consumer, even
//! without Read; approved, declined and unwitnessed endings never become
//! another family's sponsor-room activity (agents.md A1, A4, A12;
//! envelopes.md E10; delivery.md D17).

use super::{Rig, chat_at};
use crate::Core;
use crate::agents::host::{HostCursor, HostDocumentSend, HostSend, STDIO_CONSUMER};
use crate::outcome::{NeedsYouItem, RemoveAgents, Roles, Verdict, WithoutAsking};
use crate::store::{chats, host_holds};
use crate::support::eventually;

const CONSUMER: &str = "document-family";

pub(super) fn source(long: bool, label: &str) -> String {
    if long {
        format!(
            "# {label}\n\n{}",
            "A paragraph of the document.\n\n".repeat(400)
        )
    } else {
        format!("# {label}\n\nA short document.")
    }
}

pub(super) fn held(sent: HostDocumentSend) -> String {
    match sent {
        HostDocumentSend::Text(HostSend::Held { send_id })
        | HostDocumentSend::LongForm(HostSend::Held { send_id }) => send_id,
        other => panic!("expected a document hold, got {other:?}"),
    }
}

async fn receipt(host: &Core, consumer: &str, id: &str) -> Option<bool> {
    let (page, _) = host
        .host_new_since(HostCursor::default(), consumer)
        .await
        .unwrap();
    page.into_iter()
        .filter_map(|message| message.verdict)
        .find(|(send_id, _)| send_id == id)
        .map(|(_, sent)| sent)
}

async fn exclusive(rig: &Rig, id: &str, sent: bool) {
    let found = eventually("the initiating family's document receipt", || {
        receipt(&rig.host, CONSUMER, id)
    })
    .await;
    assert_eq!(found, sent);
    assert_eq!(receipt(&rig.host, "another-family", id).await, None);
    assert_eq!(receipt(&rig.host, STDIO_CONSUMER, id).await, None);
    rig.host
        .host_receipts_seen("another-family", i64::MAX)
        .await;
    assert_eq!(receipt(&rig.host, CONSUMER, id).await, Some(sent));
    // A future Read-enabled family cannot recover it through the legacy
    // sponsor-room path either.
    let leaked = rig
        .host
        .with_session(|session| {
            Ok(session
                .store
                .conn()
                .query_row(
                    "SELECT count(*) FROM host_verdicts WHERE send_id = ?1",
                    [id],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap())
        })
        .await
        .unwrap();
    assert_eq!(leaked, 0);
}

pub(super) async fn approval(rig: &Rig) -> String {
    eventually("the sponsor's document approval", || async {
        rig.held_sends()
            .await
            .into_iter()
            .find_map(|item| match item {
                NeedsYouItem::HeldSend { send_id, .. } => Some(send_id),
                _ => None,
            })
    })
    .await
}

#[tokio::test]
async fn settled_documents_reach_only_their_consumer_without_read() {
    let rig = Rig::start(
        Roles {
            send: true,
            send_files: true,
            ..Roles::default()
        },
        true,
    )
    .await;
    let chat = rig.group.as_ref().unwrap();
    // No Read, for both document routes and both sponsor decisions.
    for long in [false, true] {
        for approve in [true, false] {
            let text = source(long, if approve { "Approve" } else { "Decline" });
            let id = held(
                rig.host
                    .host_document_send(chat, &text, None, CONSUMER)
                    .await,
            );
            let decision = approval(&rig).await;
            let result = if approve {
                rig.sponsor
                    .core
                    .approve_send(&decision, WithoutAsking::NotYet)
                    .await
            } else {
                rig.sponsor.core.decline_send(&decision).await
            };
            assert_eq!(result, Verdict::Sent);
            rig.sponsor.core.flush().await.unwrap();
            exclusive(&rig, &id, approve).await;
        }
    }

    // Two holds no sponsor has decided: removal settles both before a
    // witness exists, and their failure receipts still belong only here.
    let mut pending = Vec::new();
    for long in [false, true] {
        pending.push(held(
            rig.host
                .host_document_send(chat, &source(long, "Unwitnessed"), None, CONSUMER)
                .await,
        ));
    }
    let (delivery, me) = rig
        .host
        .with_session(|session| {
            for id in &pending {
                assert!(matches!(
                    host_holds::state(session.store.conn(), id)?,
                    Some(host_holds::State::Open)
                ));
            }
            let room = chats::by_id(session.store.conn(), chat)?.unwrap();
            Ok((room.group_id.unwrap(), session.me()))
        })
        .await
        .unwrap();
    let sponsor_chat = chat_at(&rig.sponsor.core, &delivery).await;
    let removed = rig
        .sponsor
        .core
        .remove_agents(&sponsor_chat, &[crate::member_id(&me)])
        .await;
    assert!(matches!(
        removed,
        RemoveAgents::Queued | RemoveAgents::Removed
    ));
    rig.sponsor.core.flush().await.unwrap();
    for id in pending {
        exclusive(&rig, &id, false).await;
    }
}

#[tokio::test]
async fn refused_short_document_announcement_reports_failure_while_online() {
    use crate::support::proxy::BlobFault;
    let rig = Rig::start(
        Roles {
            send: true,
            send_files: true,
            ..Roles::default()
        },
        true,
    )
    .await;
    let chat = rig.group.as_ref().unwrap();
    // Refuse the HeldSend control itself, before the sponsor receives it.
    rig.proxy.fault(
        &format!("POST /v1/groups/{}/messages ", rig.private.0),
        BlobFault::Refuse {
            status: 413,
            code: "message_too_large",
            retry_after: None,
            after_forward: false,
        },
    );
    let id = held(
        rig.host
            .host_document_send(chat, &source(false, "Unannounced"), None, CONSUMER)
            .await,
    );
    exclusive(&rig, &id, false).await;
    assert_eq!(
        rig.host.host_preflight().await,
        Ok(()),
        "the agent is still online"
    );
    assert!(
        rig.held_sends().await.is_empty(),
        "the sponsor never saw the hold"
    );
    rig.host
        .with_session(|session| {
            assert!(matches!(
                host_holds::state(session.store.conn(), &id)?,
                Some(host_holds::State::Declined)
            ));
            let cleared: bool = session
                .store
                .conn()
                .query_row(
                    "SELECT packet IS NULL AND witness IS NULL AND announcement_seq IS NULL
             FROM host_holds WHERE id = ?1",
                    [&id],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(cleared);
            Ok(())
        })
        .await
        .unwrap();
}
