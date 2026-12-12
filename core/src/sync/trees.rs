//! A large Welcome references an encrypted tree that is whole before the
//! commit is sent (docs/guidelines/delivery.md D2, D15, D17, D21;
//! docs/guidelines/envelopes.md E2, E4; roadmap task 12).

use zeroize::Zeroizing;

use super::commit::{self, BuiltCommit, CommitIntent, TreeMode, TreePlan};
use super::settle::{MAX_REMAKES, Next, Settled};
use crate::blob::{Auth, BlobError, BlobRef, Sink, Source, crypto, download, padme, upload};
use crate::codec::random;
use crate::engine::Core;
use crate::mls::TreeBlob;
use crate::net::{NetError, mailbox::Item};
use crate::receive;
use crate::session::{Failure, Net, Session};
use crate::store::{account::MailboxCursor, chats, outbox, outbox_trees};

impl Core {
    /// Persist the encrypted upload and pending MLS commit together. An
    /// interruption before completion can neither send the commit too soon
    /// nor replace its bytes after an uncertain network result.
    pub(super) async fn stage_tree(
        &self,
        seq: i64,
        net: &Net,
        group_id: String,
        plan: TreePlan,
    ) -> Result<(), Failure> {
        let auth = Auth::Token {
            token: plan.token,
            group_id,
        };
        let len = padme::sealed_len(plan.len);
        let reserved = upload::reserve_signed(net, &auth, len).await?;
        let descriptor = TreeBlob {
            blob_id: reserved.blob_id.clone(),
            key: random(),
            len: plan.len,
        };
        self.with_session(|session| {
            let Some(entry) = outbox::get(session.store.conn(), seq)? else {
                return Ok(());
            };
            let chat =
                chats::target_by_id(session.store.conn(), &entry.chat_id)?.ok_or(Failure::State)?;
            let intent = entry
                .intent
                .as_ref()
                .and_then(|intent| intent.build_for(&chat))
                .ok_or(Failure::State)?;
            let mut group = session
                .mls
                .load_group(&chat.mls_group_id)?
                .ok_or(Failure::Mls)?;
            if group.epoch().as_u64() != plan.epoch || entry.body.is_some() {
                return Err(Failure::State);
            }
            super::stage(session, |session| {
                match commit::build_sized(session, &mut group, intent, TreeMode::Blob(&descriptor))?
                {
                    BuiltCommit::Empty => session.save(|tx| {
                        outbox::finish_intent(tx, seq, entry.intent.as_ref()).map(|_| ())
                    }),
                    BuiltCommit::Ready(built) => {
                        let tree = Zeroizing::new(session.mls.pending_tree(&group)?);
                        if tree.len() as u64 != plan.len {
                            return Err(Failure::State);
                        }
                        let (_, cipher) = crypto::seal_with(&descriptor.key, &tree)
                            .map_err(|_| Failure::State)?;
                        session.save(|tx| {
                            outbox::sealed(tx, seq, &built.token, &built.body, built.epoch)?;
                            outbox_trees::insert(tx, seq, &reserved, &cipher)
                        })
                    }
                    BuiltCommit::NeedsTree(_) => Err(Failure::State),
                }
            })
        })
        .await
    }

    pub(super) async fn finish_tree(
        &self,
        seq: i64,
        net: &Net,
        held: &outbox_trees::Pending,
    ) -> Result<Option<Settled>, Failure> {
        let result = upload::fill(
            net,
            &held.reserved,
            Source::Bytes(&held.cipher),
            held.cipher.len() as u64,
            &|_, _| {},
        )
        .await;
        match result {
            Ok(()) => {
                self.with_session(|session| {
                    let Some(entry) = outbox::get(session.store.conn(), seq)? else {
                        return Ok(None);
                    };
                    if let Some(intent) = entry
                        .intent
                        .as_ref()
                        .filter(|intent| intent.checks_admission())
                    {
                        let chat = chats::target_by_id(session.store.conn(), &entry.chat_id)?
                            .ok_or(Failure::State)?;
                        let group = session
                            .mls
                            .load_group(&chat.mls_group_id)?
                            .ok_or(Failure::Mls)?;
                        // A competing commit may have replaced our staged
                        // state while the tree upload was in flight.
                        if group.pending_commit().is_none() {
                            return remake_tree(session, &entry, held);
                        }
                        intent.check_pending_admission(session, &chat, &group)?;
                    }
                    session.save(|tx| outbox_trees::remove(tx, seq))?;
                    Ok(None)
                })
                .await
            }
            Err(BlobError::Gone) => {
                self.with_session(|session| {
                    let Some(entry) = outbox::get(session.store.conn(), seq)? else {
                        return Ok(None);
                    };
                    remake_tree(session, &entry, held)
                })
                .await
            }
            Err(BlobError::Unreachable) => Ok(Some(Settled::next(Next::Stop))),
            Err(
                BlobError::Interrupted
                | BlobError::Refused {
                    status: 429 | 503, ..
                },
            ) => {
                let now = self.inner.retry_clock.seconds();
                self.with_session(|session| session.save(|tx| outbox::wait(tx, seq, now, 6)))
                    .await?;
                Ok(Some(Settled::next(Next::PassChat)))
            }
            Err(_) => Ok(Some(Settled::next(Next::Fail("tree_upload")))),
        }
    }

    pub(super) async fn tree_for_welcome(
        &self,
        net: &Net,
        cursor: MailboxCursor,
        item: &Item,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, Failure> {
        let descriptor = self
            .with_session(|session| {
                if !session.owns_active_net(net)
                    || !receive::pending_welcome(session, cursor, item)?
                {
                    return Ok(None);
                }
                let opened = session.mls.welcome_tree_blob(&item.bytes);
                session.mls.rollback()?;
                Ok(opened.ok().flatten())
            })
            .await?;
        let Some(descriptor) = descriptor else {
            return Ok(None);
        };
        let blob = BlobRef {
            blob_id: descriptor.blob_id.clone(),
            key: descriptor.key,
            digest: None,
            plain_len: descriptor.len,
        };
        let mut tree = Zeroizing::new(Vec::new());
        match download::fetch(
            net,
            &Auth::Device,
            &blob,
            Sink::Bytes(&mut tree),
            &|_, _| {},
        )
        .await
        {
            Ok(()) => Ok(Some(tree)),
            // Keep the mailbox item unacknowledged on a temporary failure.
            Err(
                BlobError::Unreachable
                | BlobError::Interrupted
                | BlobError::Refused {
                    status: 408 | 429 | 503,
                    ..
                },
            ) => Err(NetError::Unreachable.into()),
            // No usable tree: MLS refuses the Welcome rather than joining it.
            Err(_) => Ok(None),
        }
    }
}

fn remake_tree(
    session: &mut Session,
    entry: &outbox::Entry,
    held: &outbox_trees::Pending,
) -> Result<Option<Settled>, Failure> {
    // Only this durable reservation proves the commit bytes have never left
    // the outbox. An uncertain submission must keep its bytes and key.
    if !outbox_trees::is_reservation(session.store.conn(), entry.seq, &held.reserved.upload_id)? {
        return Ok(None);
    }
    if entry.remade >= MAX_REMAKES || !entry.intent.as_ref().is_some_and(CommitIntent::rebuildable)
    {
        return Ok(Some(Settled::next(Next::Fail("tree_upload"))));
    }
    commit::rebuild(session, entry.seq)?;
    Ok(None)
}
