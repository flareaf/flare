//! A due but unswept reply target ends a held document before approval can
//! start its target upload (agents.md A1, A12; envelopes.md E10;
//! delivery.md D13, D17).

use super::Rig;
use super::documents::{approval, held, source};
use crate::agents::host::hold::{self, Control};
use crate::clock::unix_millis;
use crate::codec::new_id;
use crate::content::Body;
use crate::credential::Kind;
use crate::outcome::Roles;
use crate::receive::Effects;
use crate::store::{account, chats, host_holds, messages};

#[tokio::test]
async fn a_due_unswept_reply_refuses_before_releasing_the_upload() {
    due_reply(true).await;
}

#[tokio::test]
async fn a_due_unswept_reply_refuses_before_releasing_held_text() {
    due_reply(false).await;
}

async fn due_reply(long: bool) {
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
    let target = new_id();
    // A real stored incoming message, still live when the document is held.
    rig.host
        .with_session(|session| {
            session.save(|conn| {
                messages::insert_text(
                    conn,
                    chat,
                    messages::Message {
                        id: target.clone(),
                        mine: false,
                        text: "Reply to this".into(),
                        at: unix_millis(),
                        state: messages::State::Received,
                        system: None,
                        sender: Some(rig.sponsor.identity),
                        reply_to: None,
                        forwarded: false,
                        mentions_me: false,
                        edited_at: None,
                        edit_event: None,
                        retracted: false,
                        expires_at: None,
                    },
                    None,
                )?;
                Ok(())
            })
        })
        .await
        .unwrap();
    let id = held(
        rig.host
            .host_document_send(
                chat,
                &source(long, "Reply document"),
                Some(&target),
                "reply-family",
            )
            .await,
    );
    approval(&rig).await;
    // Apply the sponsor's authenticated decision under the same session
    // lock as making the target due: no sweeper can erase it in between.
    rig.host
        .with_session(|session| {
            session
                .store
                .conn()
                .execute(
                    "UPDATE messages SET expires_at = 1 WHERE chat_id = ?1 AND id = ?2",
                    (chat, &target),
                )
                .unwrap();
            assert!(crate::store::host_activity::message_visible(
                session.store.conn(),
                chat,
                &target
            )?);
            assert!(!crate::messages::reply_target(
                session.store.conn(),
                chat,
                &target,
                unix_millis()
            )?);
            let private = chats::by_id(session.store.conn(), &rig.private.1)?.unwrap();
            let group = session.mls.load_group(&private.mls_group_id)?.unwrap();
            let seq = account::mailbox_cursor(session.store.conn())?
                .since
                .unwrap_or(0);
            let mut effects = Effects::default();
            hold::receive(
                session,
                &private,
                &group,
                Control {
                    seq,
                    sender: &rig.sponsor.identity,
                    subject: &rig.sponsor.subject,
                    kind: Kind::Device,
                    event_id: &new_id(),
                    at: unix_millis(),
                },
                Body::SendVerdict {
                    send_id: id.clone(),
                    send: true,
                },
                &mut effects,
            )?;
            assert!(
                !effects.host_files,
                "approval must not wake a target upload"
            );
            assert!(!effects.queued, "approval must not queue a target text");
            assert!(matches!(
                host_holds::state(session.store.conn(), &id)?,
                Some(host_holds::State::Declined)
            ));
            let pending: bool = session
                .store
                .conn()
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM host_files WHERE send_id = ?1)",
                    [&id],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(!pending, "no uploadable draft remains");
            Ok(())
        })
        .await
        .unwrap();
    // Both lengths also refuse a new send to the now-due target at staging.
    let result = rig
        .host
        .host_document_send(
            chat,
            &source(long, "New reply"),
            Some(&target),
            "reply-family",
        )
        .await;
    use crate::agents::host::{HostDocumentSend, HostError, HostSend};
    assert!(
        matches!(
            result,
            HostDocumentSend::Text(HostSend::Failed(HostError::NoSuchMessage))
                | HostDocumentSend::LongForm(HostSend::Failed(HostError::NoSuchMessage))
        ),
        "{result:?}"
    );
}
