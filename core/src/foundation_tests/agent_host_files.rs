//! Task 28, fix cycle 1: a real host's files on a real cell. A held file is
//! announced only once its review copy is accepted; a send that ends without
//! a sponsor's verdict reaches its agent as the host's own receipt, Read or
//! not, across a restart, and nothing is filed in the sponsor room
//! (ARCHITECTURE.md §6; agents.md A1, A4; envelopes.md E2; delivery.md D11–D17).

#[path = "agent_host_files/documents.rs"]
mod documents;
#[path = "agent_host_files/held.rs"]
mod held;
#[path = "agent_host_files/pdf.rs"]
mod pdf;
#[path = "agent_host_files/replies.rs"]
mod replies;

use tokio::task::JoinHandle;

use super::agent_conversation::named;
use super::agent_pairing::active_group;
use super::fixture::verified_peer;
use super::{Cell, Registered, Run};
use crate::Core;
use crate::agents::host::{
    HostCursor, HostError, HostFileInput, HostSend, HostSource, STDIO_CONSUMER,
};
use crate::outcome::{
    AddAgent, AiLine, AnswerPairing, DecidePairing, FindPairing, NeedsYou, NeedsYouItem,
    PairAnswered, PairApproved, PairOpen, PairingDecision, PairingDetails, Roles, Scope, Send,
};
use crate::store::chats;
use crate::support::proxy::{BlobFault, Proxy};
use crate::support::{Device, eventually};

struct Rig {
    _cell: Cell,
    proxy: Proxy,
    sponsor: Registered,
    _peer: Option<Registered>,
    disk: Device,
    host: Core,
    run: JoinHandle<()>,
    /// The sponsor room's delivery id, and its chat id at the host and at
    /// the sponsor.
    private: (String, String, String),
    /// The shared group's chat id at the host, when the agent is in one.
    group: Option<String>,
}

impl Rig {
    /// A host paired with `roles`, then reopened through a proxy that
    /// can refuse its requests; in a group with its sponsor and a second
    /// person when `grouped`.
    async fn start(roles: Roles, grouped: bool) -> Self {
        let cell = Cell::start_with(&[("FLARE_MEDIA", "on")]).await;
        let sponsor = Registered::original(&cell, "Ana", false).await;
        let (peer, scoped) = if grouped {
            let peer = Registered::original(&cell, "Ben", false).await;
            let peer_id = verified_peer(&sponsor, &peer).await;
            let scoped = named(&sponsor.core, &peer_id, "Launch crew").await;
            peer.core.drain().await.unwrap();
            (Some(peer), Some(scoped))
        } else {
            (None, None)
        };
        let mut disk = Device::new(&cell.addr);
        let (host, _) = disk.open();
        let ai = AiLine {
            name: "Claude".into(),
            vendor: "Anthropic".into(),
        };
        let PairOpen::Opened { code, .. } = host.agent_pair_open("Filebot", Some(ai.clone())).await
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
        let PairAnswered::Words { .. } = host.agent_pair_answered().await else {
            panic!("confirm host details");
        };
        let PairingDetails::Ready { .. } = sponsor.core.pairing_details(&pairing_id).await else {
            panic!("open signed details");
        };
        let approval = PairingDecision::Approve(Scope {
            label: "Filebot".into(),
            ai,
            roles,
            chats: scoped.iter().cloned().collect(),
            days: 3,
        });
        let DecidePairing::Approved { agent_id, .. } =
            sponsor.core.decide_pairing(&pairing_id, approval).await
        else {
            panic!("approve the host");
        };
        assert!(matches!(
            host.agent_pair_approved().await,
            PairApproved::Approved { .. }
        ));
        let worker = Run::start(&sponsor.core);
        host.drain().await.unwrap();
        let private = eventually("sponsor room", || active_group(&sponsor.core, &agent_id)).await;
        drop(worker);
        host.drain().await.unwrap();
        let group = match &scoped {
            Some(scoped) => {
                assert_eq!(
                    sponsor.core.add_agent(scoped, &agent_id).await,
                    AddAgent::Queued
                );
                sponsor.core.flush().await.unwrap();
                host.drain().await.unwrap();
                if let Some(peer) = &peer {
                    peer.core.drain().await.unwrap();
                }
                let delivery = sponsor
                    .core
                    .with_session(|s| Ok(chats::by_id(s.store.conn(), scoped)?.unwrap().group_id))
                    .await
                    .unwrap()
                    .unwrap();
                Some(chat_at(&host, &delivery).await)
            }
            None => None,
        };
        drop(host);
        let proxy = Proxy::start_streaming_mailbox(cell.port).await;
        disk.addr.base.clone_from(&proxy.base);
        let (host, run) = live(&disk).await;
        let private = (
            private.clone(),
            chat_at(&host, &private).await,
            sponsor.chat(&private).await,
        );
        Self {
            _cell: cell,
            proxy,
            sponsor,
            _peer: peer,
            disk,
            host,
            run,
            private,
            group,
        }
    }

    /// The host stops and starts again on the same disk: the old process
    /// lets go of it first.
    async fn restart(mut self) -> Self {
        self.run.abort();
        let _ = (&mut self.run).await;
        let Self {
            _cell,
            proxy,
            sponsor,
            _peer,
            disk,
            host,
            run: _,
            private,
            group,
        } = self;
        drop(host);
        let (host, run) = live(&disk).await;
        Self {
            _cell,
            proxy,
            sponsor,
            _peer,
            disk,
            host,
            run,
            private,
            group,
        }
    }

    /// The send's outcome as a fresh process is handed it: everything kept.
    async fn receipt(&self, send_id: &str) -> Option<bool> {
        let cursor = self.host.host_cursor().await.ok()?;
        let (page, _) = self
            .host
            .host_new_since(cursor, STDIO_CONSUMER)
            .await
            .ok()?;
        page.into_iter().find_map(|message| {
            message
                .verdict
                .filter(|(id, _)| id == send_id)
                .map(|(_, sent)| sent)
        })
    }

    async fn held_sends(&self) -> Vec<NeedsYouItem> {
        self.sponsor.core.drain().await.unwrap();
        let NeedsYou::List { items } = self.sponsor.core.needs_you().await else {
            panic!("needs-you projection");
        };
        items
            .into_iter()
            .filter(|item| matches!(item, NeedsYouItem::HeldSend { .. }))
            .collect()
    }

    fn staged(&self) -> usize {
        std::fs::read_dir(self.disk.dir.path().join("blobs").join("agent-outgoing"))
            .map(|entries| entries.flatten().count())
            .unwrap_or(0)
    }
}

/// Opens the host, follows its mailbox, and waits until it is live.
async fn live(disk: &Device) -> (Core, JoinHandle<()>) {
    let (host, _) = disk.open();
    let run = tokio::spawn({
        let host = host.clone();
        async move { host.run().await }
    });
    eventually("host is live", || async {
        host.host_preflight().await.ok()
    })
    .await;
    (host, run)
}

async fn chat_at(core: &Core, delivery: &str) -> String {
    core.with_session(|s| Ok(chats::by_group(s.store.conn(), delivery)?.unwrap().id))
        .await
        .unwrap()
}

fn file(bytes: &[u8]) -> HostFileInput {
    HostFileInput {
        source: HostSource::Bytes(bytes.to_vec()),
        name: "notes.txt".into(),
        media_type: "text/plain".into(),
        caption: None,
        text_format: None,
        document: None,
        consumer: STDIO_CONSUMER.into(),
        reply_to: None,
    }
}

#[tokio::test]
async fn a_files_only_agent_hears_how_its_direct_file_ended_from_its_host_alone() {
    let mut rig = Rig::start(
        Roles {
            send_files: true,
            ..Roles::default()
        },
        false,
    )
    .await;
    let (_, chat, sponsor_chat) = rig.private.clone();
    // The sponsor writes in the room; an agent without Read never sees it.
    assert!(matches!(
        rig.sponsor
            .core
            .send(&sponsor_chat, "Not for a files-only agent".into())
            .await,
        Send::Queued { .. }
    ));
    rig.sponsor.core.flush().await.unwrap();
    let before = rig.host.host_cursor().await.unwrap();
    // What a harness may ask before it opens any file.
    assert_eq!(rig.host.host_file_preflight(&chat, None).await, Ok(()));
    assert!(matches!(
        rig.host.host_file_preflight(&chat, Some(200 << 20)).await,
        Err(HostSend::Failed(HostError::TooLarge { max: Some(_) }))
    ));
    assert_eq!(
        rig.host.host_file_preflight("no such chat", None).await,
        Err(HostSend::Failed(HostError::NoSuchChat))
    );
    let send_id = match rig.host.host_file_send(&chat, file(b"release notes")).await {
        HostSend::Sent { message_id } => message_id,
        HostSend::Sending { send_id } => send_id,
        other => panic!("a direct file is sent: {other:?}"),
    };
    let (page, next) = eventually("the host's receipt", || async {
        let (page, next) = rig.host.host_new_since(before, STDIO_CONSUMER).await.ok()?;
        (!page.is_empty()).then_some((page, next))
    })
    .await;
    assert_eq!(page.len(), 1);
    let receipt = &page[0];
    assert_eq!(receipt.verdict, Some((send_id.clone(), true)));
    assert!(receipt.sender.agent && receipt.text.is_none() && receipt.attachments.is_empty());
    // The sponsor's room holds no verdict the host made up.
    let filed: i64 = rig
        .host
        .with_session(|s| {
            Ok(s.store
                .conn()
                .query_row("SELECT count(*) FROM host_verdicts", [], |row| row.get(0))
                .unwrap())
        })
        .await
        .unwrap();
    assert_eq!(filed, 0);

    // Not handed out yet: a restarted process still gets it, once.
    rig = rig.restart().await;
    assert_eq!(rig.receipt(&send_id).await, Some(true));
    rig.host
        .host_receipts_seen(STDIO_CONSUMER, next.receipt)
        .await;
    assert_eq!(rig.receipt(&send_id).await, None);
    rig = rig.restart().await;
    assert_eq!(rig.receipt(&send_id).await, None);

    // A receipt is its consumer's alone: another family neither sees nor
    // acknowledges it away.
    let from_a = HostFileInput {
        consumer: "family-a".into(),
        ..file(b"for family a")
    };
    let id_a = sent_id(rig.host.host_file_send(&chat, from_a).await);
    let start = HostCursor::default();
    let of = |consumer: &'static str| {
        let host = rig.host.clone();
        async move {
            let (page, _) = host.host_new_since(start, consumer).await.unwrap();
            page.into_iter()
                .filter_map(|m| m.verdict)
                .map(|(id, _)| id)
                .collect::<Vec<_>>()
        }
    };
    eventually("family a's receipt", || async {
        of("family-a").await.contains(&id_a).then_some(())
    })
    .await;
    assert!(!of("family-b").await.contains(&id_a));
    assert!(!of(STDIO_CONSUMER).await.contains(&id_a));
    rig.host.host_receipts_seen("family-b", i64::MAX).await;
    assert!(of("family-a").await.contains(&id_a));

    // A cell that refuses the size ends the send for good, and says so.
    rig.proxy.fault(
        "POST /v1/blobs ",
        BlobFault::Refuse {
            status: 413,
            code: "over_attachment_limit",
            retry_after: None,
            after_forward: false,
        },
    );
    assert_eq!(
        rig.host
            .host_file_send(&chat, file(b"too large here"))
            .await,
        HostSend::Failed(HostError::TooLarge { max: None })
    );
    let (page, _) = rig
        .host
        .host_new_since(start, STDIO_CONSUMER)
        .await
        .unwrap();
    assert!(page.iter().any(|m| matches!(&m.verdict, Some((_, false)))
        && m.reason == Some(HostError::TooLarge { max: None })));
    eventually("no staged file is left", || async {
        (rig.staged() == 0).then_some(())
    })
    .await;
}

#[tokio::test]
async fn an_agent_without_send_files_is_refused_before_any_file_is_opened() {
    let cell = Cell::start_with(&[("FLARE_MEDIA", "on")]).await;
    let rig = super::engagement_sponsor::rig(&cell, false).await;
    let private = active_group(&rig.sponsor.core, &rig.agent_id)
        .await
        .unwrap();
    let chat = chat_at(&rig.host, &private).await;
    assert_eq!(
        rig.host.host_file_preflight(&chat, None).await,
        Err(HostSend::Failed(HostError::NotAllowed))
    );
}

/// The id a direct file send answers with, whatever became of it.
fn sent_id(send: HostSend) -> String {
    match send {
        HostSend::Sent { message_id } => message_id,
        HostSend::Sending { send_id } => send_id,
        other => panic!("a direct file is sent or answered: {other:?}"),
    }
}
