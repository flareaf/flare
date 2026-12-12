//! Advance one bounded relay at a time without doing network I/O under the
//! account lock (docs/guidelines/delivery.md D11–D13; envelopes.md E1–E2).

mod transfer;

use std::sync::Arc;
use std::time::Duration;

use crate::Core;
use crate::blob::{Auth, BlobError, Source, crypto, upload};
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::{b64url, new_id};
use crate::content::{Attachment, Body, Envelope, Profile};
use crate::outcome::Event;
use crate::session::{Failure, Net, Session};
use crate::store::chats::{self, Chat, ChatState};
use crate::store::photos::{self, Job, Pending};
use crate::store::{StoreError, account, outbox};
use rusqlite::Connection;
use transfer::{fetch_photo, now, retry_at, temporary};

const IO_LIMIT: Duration = Duration::from_secs(30);
const STORE_RETRY: Duration = Duration::from_secs(5);

struct Outgoing {
    job: Job,
    group_id: String,
    mls_group_id: Vec<u8>,
    epoch: u64,
    auth: Option<Auth>,
    own: bool,
}

enum Work {
    Upload(Outgoing),
    Download(Pending),
}

struct Turn {
    next: Option<(Arc<Net>, Work)>,
    wait: Option<Duration>,
}

impl Turn {
    fn run(net: &Arc<Net>, work: Work) -> Self {
        Self {
            next: Some((Arc::clone(net), work)),
            wait: None,
        }
    }

    fn wait(wait: Option<Duration>) -> Self {
        Self { next: None, wait }
    }
}

impl Core {
    pub(crate) async fn run_profile_photos(&self) {
        let mut downloads_first = true;
        loop {
            let wake = self.inner.photo_wake.notified();
            let turn = self
                .with_session(|session| self.photo_turn(session, downloads_first))
                .await;
            let wait = match turn {
                Ok(Turn {
                    next: Some((net, work)),
                    ..
                }) => {
                    downloads_first = matches!(&work, Work::Upload(_));
                    if self.run_photo_work(&net, work).await.is_ok() {
                        continue;
                    }
                    Some(STORE_RETRY)
                }
                Ok(Turn { wait, .. }) => wait,
                Err(Failure::State) => None,
                Err(_) => Some(STORE_RETRY),
            };
            if wait == Some(Duration::ZERO) {
                continue;
            } else if let Some(wait) = wait {
                tokio::select! { () = wake => {}, () = tokio::time::sleep(wait) => {} }
            } else {
                wake.await;
            }
        }
    }

    fn photo_turn(&self, session: &mut Session, downloads_first: bool) -> Result<Turn, Failure> {
        if !self.media_known() || !session.net.registered() || session.agent.is_some() {
            return Ok(Turn::wait(None));
        }
        let now = now();
        let conn = session.store.conn();
        if downloads_first && let Some(pending) = photos::download(conn, now)? {
            return Ok(Turn::run(&session.net, Work::Download(pending)));
        }
        if let Some(job) = photos::job(conn, now)? {
            let Some(target) = outgoing(session, &job)? else {
                photos::retry_job(conn, &job, retry_at(job.attempts, None))?;
                return Ok(Turn::wait(Some(Duration::ZERO)));
            };
            return Ok(Turn::run(
                &session.net,
                Work::Upload(Outgoing {
                    job,
                    group_id: target.group_id,
                    mls_group_id: target.mls_group_id,
                    epoch: target.epoch,
                    auth: target.auth,
                    own: target.own,
                }),
            ));
        }
        if !downloads_first && let Some(pending) = photos::download(conn, now)? {
            return Ok(Turn::run(&session.net, Work::Download(pending)));
        }
        Ok(Turn::wait(photos::next_due(conn)?.map(|at| {
            Duration::from_secs(at.saturating_sub(now).max(1) as u64)
        })))
    }

    async fn run_photo_work(&self, net: &Net, work: Work) -> Result<(), Failure> {
        // A timeout covers requests and relay bodies, including waiting inside
        // the resumable helpers. The durable row remains for another turn.
        match work {
            Work::Upload(outgoing) => {
                let result = tokio::time::timeout(IO_LIMIT, self.upload_photo(net, &outgoing))
                    .await
                    .unwrap_or(Err(BlobError::Interrupted));
                let queued = self
                    .with_session(|session| {
                        if !self.outgoing_current(session, net, &outgoing)? {
                            return Ok(false);
                        }
                        Ok(session
                            .store
                            .tx(|tx| settle_outgoing(tx, &outgoing, result))?)
                    })
                    .await?;
                if queued {
                    self.inner.wake.notify_one();
                }
            }
            Work::Download(pending) => {
                let result = tokio::time::timeout(IO_LIMIT, fetch_photo(net, &pending))
                    .await
                    .unwrap_or(Err(BlobError::Interrupted));
                let changed = self
                    .with_session(|session| {
                        if !self.media_known()
                            || !session.owns_active_net(net)
                            || !matches_target(
                                session,
                                &pending.chat_id,
                                &pending.group_id,
                                &pending.mls_group_id,
                                false,
                            )?
                            || !session
                                .mls
                                .load_group(&pending.mls_group_id)?
                                .is_some_and(|group| group.is_active())
                        {
                            return Ok(false);
                        }
                        Ok(session.store.tx(|tx| match result {
                            Ok(jpeg) => photos::finish(tx, &pending, Some(jpeg.as_slice())),
                            Err(error) if temporary(&error, false) => {
                                photos::retry_download(
                                    tx,
                                    &pending,
                                    retry_at(pending.attempts, Some(&error)),
                                )?;
                                Ok(false)
                            }
                            Err(_) => photos::finish(tx, &pending, None),
                        })?)
                    })
                    .await?;
                if changed {
                    self.emit(Event::ChatsChanged);
                }
            }
        }
        Ok(())
    }

    fn outgoing_current(
        &self,
        session: &Session,
        net: &Net,
        outgoing: &Outgoing,
    ) -> Result<bool, Failure> {
        if !self.media_known()
            || !session.owns_active_net(net)
            || !photos::job_is_current(session.store.conn(), &outgoing.job)?
            || !matches_target(
                session,
                &outgoing.job.chat_id,
                &outgoing.group_id,
                &outgoing.mls_group_id,
                outgoing.own,
            )?
        {
            return Ok(false);
        }
        Ok(session
            .mls
            .load_group(&outgoing.mls_group_id)?
            .is_some_and(|group| group.is_active() && group.epoch().as_u64() == outgoing.epoch))
    }

    async fn upload_photo(
        &self,
        net: &Net,
        outgoing: &Outgoing,
    ) -> Result<Option<Attachment>, BlobError> {
        let (Some(jpeg), Some(auth)) = (&outgoing.job.jpeg, &outgoing.auth) else {
            return Ok(None);
        };
        let (sealed, bytes) = crypto::seal_bytes(jpeg)?;
        let reserved = upload::reserve(net, auth, sealed.sealed_len).await?;
        upload::fill_checked(
            net,
            &reserved,
            Source::Bytes(&bytes),
            sealed.sealed_len,
            &|_, _| {},
            || async {
                let current = self
                    .with_session(|session| self.outgoing_current(session, net, outgoing))
                    .await?;
                if current {
                    Ok(())
                } else {
                    Err(BlobError::Interrupted)
                }
            },
            false,
        )
        .await?;
        Ok(Some(Attachment {
            blob_id: reserved.blob_id,
            key: b64url(&sealed.key),
            digest: b64url(&sealed.digest),
            size: sealed.plain_len,
            media_type: "image/jpeg".to_owned(),
            name: None,
            width: None,
            height: None,
            duration_ms: None,
            waveform: None,
            thumbnail: None,
            alt: None,
            document: None,
            // Avatars play nowhere progressively (E12).
            progressive_v1: None,
        }))
    }
}

struct Target {
    group_id: String,
    mls_group_id: Vec<u8>,
    epoch: u64,
    auth: Option<Auth>,
    own: bool,
}

fn target(conn: &Connection, chat: &str) -> Result<Option<Chat>, StoreError> {
    Ok(chats::target_by_id(conn, chat)?
        .filter(|chat| chat.state == ChatState::Active && chat.group_id.is_some()))
}

fn outgoing(session: &Session, job: &Job) -> Result<Option<Target>, Failure> {
    let Some(chat) =
        target(session.store.conn(), &job.chat_id)?.filter(|chat| !chat.internal || chat.can_post)
    else {
        return Ok(None);
    };
    let Some(group) = session
        .mls
        .load_group(&chat.mls_group_id)?
        .filter(|group| group.is_active())
    else {
        return Ok(None);
    };
    if crate::handles::gate::held_in(session, &chat, &group)?
        || crate::agents::consent_gate::held_in(session, &chat, &group)?
    {
        return Ok(None);
    }
    let group_id = chat.group_id.ok_or(Failure::State)?;
    let auth = if job.jpeg.is_some() {
        Some(Auth::Token {
            token: session.mls.token(&group)?,
            group_id: group_id.clone(),
        })
    } else {
        None
    };
    Ok(Some(Target {
        group_id,
        mls_group_id: chat.mls_group_id,
        epoch: group.epoch().as_u64(),
        auth,
        own: chat.internal,
    }))
}

fn matches_target(
    session: &Session,
    id: &str,
    group_id: &str,
    mls_group_id: &[u8],
    own_admitted: bool,
) -> Result<bool, Failure> {
    Ok(target(session.store.conn(), id)?.is_some_and(|chat| {
        chat.group_id.as_deref() == Some(group_id)
            && chat.mls_group_id == mls_group_id
            && (!own_admitted || (chat.internal && chat.can_post))
    }))
}

fn settle_outgoing(
    tx: &Connection,
    outgoing: &Outgoing,
    result: Result<Option<Attachment>, BlobError>,
) -> Result<bool, StoreError> {
    let queued = match result {
        Ok(photo) => {
            let plaintext = encode(tx, &outgoing.job, photo)?;
            if outgoing.own {
                crate::own::queue_plaintext(tx, &plaintext)?
            } else {
                outbox::queue_message(tx, &outgoing.job.chat_id, None, &plaintext, unix_seconds())?;
                true
            }
        }
        Err(error) if temporary(&error, true) => {
            photos::retry_job(
                tx,
                &outgoing.job,
                retry_at(outgoing.job.attempts, Some(&error)),
            )?;
            return Ok(false);
        }
        Err(_) => false,
    };
    photos::complete(tx, &outgoing.job)?;
    Ok(queued)
}

fn encode(conn: &Connection, job: &Job, photo: Option<Attachment>) -> Result<Vec<u8>, StoreError> {
    let name = account::display_name(conn)?;
    let versioned = name.at != 0;
    let (id, at) = if versioned {
        (name.event, name.at)
    } else {
        (new_id(), unix_millis())
    };
    Envelope::new(
        id,
        at,
        Body::Profile(Profile {
            name: name.name,
            versioned,
            photo: photo.map(Box::new),
            photo_stamp: Some(job.version.clone()),
        }),
    )
    .to_bytes()
    .map_err(|_| StoreError::Db)
}
