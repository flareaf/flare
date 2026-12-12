//! Authenticated own-group applications and their local consequences (D12,
//! docs/guidelines/delivery.md D2, envelopes.md E2/E4, keys.md K3).

use crate::content::{AccountNotice, Body, Envelope, Sync};
use crate::outcome::{Event, Notice, NoticeKind};
use crate::session::{Failure, Session};
use crate::store::{
    StoreError, account,
    contacts::shared::{self, GrantHint},
    link, notices,
};
use crate::text::clean_name;
use crate::tokens::ContactToken;

use super::{signed_setting, state::key32};

#[derive(Default)]
pub(crate) struct Delivery {
    pub events: Vec<Event>,
    pub reach_dirty: bool,
    pub approval_ready: bool,
    pub queued: bool,
    pub history: bool,
}

pub(crate) fn receive(
    session: &mut Session,
    seq: u64,
    bytes: &[u8],
    subject: &[u8; 32],
) -> Result<Delivery, Failure> {
    let body = Envelope::from_bytes(bytes).ok().filter(|env| {
        env.v == crate::content::VERSION && env.sent_at > 0 && i64::try_from(env.sent_at).is_ok()
    });
    let me = session.identity;
    let account = body.as_ref().map(|_| session.account()).transpose()?;
    let history_net = body
        .as_ref()
        .filter(|envelope| matches!(envelope.body, Body::History(_)))
        .map(|_| std::sync::Arc::clone(&session.net));
    let mut deleted = false;
    let delivery = session.save(|tx| {
        account::set_since(tx, seq)?;
        let Some((envelope, account)) = body.zip(account) else {
            return Ok(Delivery::default());
        };
        match envelope.body {
            Body::Profile(profile) => {
                let photo_changed = if let Some(chat_id) = crate::store::own::delivery_id(tx)? {
                    crate::media::photos::receive_own(
                        tx,
                        &chat_id,
                        profile.photo_stamp.as_ref(),
                        profile.photo.as_deref(),
                    )?
                } else {
                    false
                };
                let mut name_changed = false;
                if profile.versioned
                    && crate::history::valid_message_id(&envelope.id)
                    && let Some(name) = clean_name(&profile.name)
                {
                    name_changed = account::set_name(tx, &name, envelope.sent_at, &envelope.id)?
                        && account.name != name;
                }
                let events = if photo_changed || name_changed {
                    vec![Event::ChatsChanged]
                } else {
                    Vec::new()
                };
                Ok(Delivery {
                    events,
                    ..Delivery::default()
                })
            }
            Body::AccountNotice(content) => {
                let notice = notice(
                    envelope.id,
                    envelope.sent_at,
                    &content,
                    account.device_id.as_deref(),
                );
                if let Some(notice) = notice {
                    let mut queued = false;
                    if notice.event != NoticeKind::DeviceLinked {
                        let Some(removals) =
                            crate::agents::state::receive_notice(tx, &me, &notice, &content)?
                        else {
                            return Ok(Delivery::default());
                        };
                        queued = removals;
                    }
                    if !notices::insert(tx, &notice)? {
                        return Ok(Delivery::default());
                    }
                    let mut events = Vec::with_capacity(2);
                    if notice.event == NoticeKind::DeviceLinked
                        && let Some(device_id) = notice.device_id.as_deref()
                        && crate::link::address_host(device_id) == Some(&account.cell_host)
                    {
                        events.push(Event::DevicesChanged);
                    }
                    if notice.event != NoticeKind::DeviceLinked {
                        events.push(Event::AgentsChanged);
                        if queued {
                            events.push(Event::ChatsChanged);
                        }
                    }
                    events.push(Event::AccountNotice {
                        notice_id: notice.id,
                    });
                    return Ok(Delivery {
                        events,
                        queued,
                        ..Delivery::default()
                    });
                }
                Ok(Delivery::default())
            }
            Body::Sync(sync) => {
                let received = sync
                    .link_receipt
                    .as_deref()
                    .and_then(key32)
                    .map(|digest| link::received(tx, subject, &digest))
                    .transpose()?
                    .unwrap_or(false);
                let (events, dirty) = apply(tx, &account, &me, envelope.sent_at as i64, sync)?;
                Ok(Delivery {
                    events,
                    reach_dirty: dirty,
                    approval_ready: received,
                    ..Delivery::default()
                })
            }
            Body::History(pointer) => {
                let Some(net) = history_net else {
                    return Ok(Delivery::default());
                };
                let queued = crate::history::receive::accept(tx, subject, &net, &pointer)?;
                let history =
                    !queued && crate::history::peers::observe(tx, &net, subject, &pointer)?;
                let events = if queued {
                    vec![Event::DevicesChanged]
                } else {
                    Vec::new()
                };
                Ok(Delivery {
                    events,
                    queued,
                    history,
                    ..Delivery::default()
                })
            }
            Body::HistoryReceipt(receipt) => {
                let changed = crate::history::receive::receipt(tx, subject, receipt)?;
                let events = if changed {
                    vec![Event::DevicesChanged]
                } else {
                    Vec::new()
                };
                Ok(Delivery {
                    events,
                    ..Delivery::default()
                })
            }
            Body::DeleteForMe { targets } => {
                let events =
                    crate::messages::forget_here(tx, &targets, crate::clock::unix_seconds())?;
                deleted = !events.is_empty();
                Ok(Delivery {
                    events,
                    ..Delivery::default()
                })
            }
            _ => Ok(Delivery::default()),
        }
    })?;
    if deleted {
        let _ = crate::store::search::optimize(session.store.conn());
    }
    Ok(delivery)
}

fn notice(id: String, at: u64, content: &AccountNotice, my_id: Option<&str>) -> Option<Notice> {
    if crate::codec::unb64url(&id)?.len() != 16 {
        return None;
    }
    let event = NoticeKind::parse(&content.event)?;
    if matches!(
        event,
        NoticeKind::KeyLogForeignBinding | NoticeKind::KeyLogServerFreed | NoticeKind::KeyLogVrfKey
    ) {
        return None;
    }
    let name = clean_name(&content.name)?;
    let approved_on = clean_name(&content.approved_on)?;
    let device_id = content
        .device_id
        .as_deref()
        .filter(|id| {
            (1..=256).contains(&id.len())
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"@:_-.".contains(&byte))
        })
        .map(str::to_owned);
    if event == NoticeKind::DeviceLinked && device_id.is_some() && device_id.as_deref() == my_id {
        return None;
    }
    Some(Notice {
        id,
        event,
        name,
        approved_on,
        device_id,
        at,
    })
}

fn apply(
    conn: &rusqlite::Transaction<'_>,
    account: &account::Account,
    me: &[u8; 32],
    at: i64,
    sync: Sync,
) -> Result<(Vec<Event>, bool), StoreError> {
    let mut privacy_changed = false;
    let mut notify_changed = false;
    for (key, setting) in sync.settings {
        if let Some(writer) = signed_setting::verify(me, &key, &setting) {
            match super::merge_setting(conn, &key, &setting, &writer)? {
                Some(super::SettingImpact::Privacy) => privacy_changed = true,
                Some(super::SettingImpact::Chats) => notify_changed = true,
                None => {}
            }
        }
    }
    let peer = |text: &str| key32(text).filter(|peer| peer != me);
    let mut changed = crate::messages::receipts::apply_reads(conn, &sync.reads)? || notify_changed;
    let mut check = false;
    for contact in sync.contacts {
        let Some(peer) = peer(&contact.identity_key) else {
            continue;
        };
        if contact.removed {
            let scheduled =
                shared::check_grant(conn, &peer, contact.grant_generation, GrantHint::Remove, at)?;
            check |= scheduled;
            changed |= scheduled;
            continue;
        }
        let name = contact.name.as_deref().and_then(clean_name);
        let reach = contact.reach_for_me.as_deref().and_then(|text| {
            let token = ContactToken::parse(shared::bounded_token(text)?)?;
            let generation = i64::try_from(contact.reach_generation).ok()?;
            (account.cells.contains(&token.host) || token.host == account.cell_host)
                .then_some((text, generation))
        });
        let merged = shared::merge(conn, &peer, name.as_deref(), reach, at, !sync.baseline)?;
        if let Some(handle) = contact.handle_hint.as_deref() {
            changed |= crate::store::contacts::requests::hint(conn, &peer, handle)?;
        }
        changed |= merged;
        if merged || contact.grant_generation != 0 {
            let generation = if merged { 0 } else { contact.grant_generation };
            check |= shared::check_grant(conn, &peer, generation, GrantHint::Check, at)?;
        }
    }
    for block in sync.blocks {
        let Some(peer) = peer(&block.identity_key) else {
            continue;
        };
        let hint = if block.blocked {
            GrantHint::Block
        } else {
            GrantHint::Check
        };
        let scheduled = shared::check_grant(conn, &peer, block.grant_generation, hint, at)?;
        check |= scheduled;
        changed |= scheduled && block.blocked;
    }
    changed |= crate::store::keylog::ingest_acts(conn, sync.handle_acts)?;
    let mut events = Vec::new();
    if privacy_changed {
        events.push(Event::PrivacyChanged);
    }
    for frame in sync
        .handle_proofs
        .into_iter()
        .filter(|frame| &frame.identity != me)
    {
        let (applied, moved) = crate::store::contacts::handles::merge(conn, &frame)?;
        changed |= applied;
        if moved {
            events.push(Event::KeyChanged {
                contact_id: crate::member_id(&frame.identity),
            });
        }
    }
    if changed {
        events.push(Event::ChatsChanged);
    }
    Ok((events, check))
}
