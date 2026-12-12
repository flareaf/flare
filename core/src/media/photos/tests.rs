//! Real-cell profile photo delivery through the bounded native relay (D11–D13, E2).

use rusqlite::params;

use super::{PROFILE_SLOT, SetProfilePhoto, jpeg};
use crate::Core;
use crate::media::MediaMeta;
use crate::outcome::{
    ChatKind, Contacts, CreateGroup, GroupChange, MediaBegin, MediaFinish, ProfileResult, PutChunk,
    ServerInfo, SetProfile,
};
use crate::session::Failure;
use crate::support::{Cell, eventually, people::*};

#[tokio::test]
async fn photo_reaches_existing_and_later_conversations_with_distinct_relays() -> Result<(), Failure>
{
    let cell = Cell::start_with(&[("FLARE_MEDIA", "on"), ("FLARE_BLOB_MIN_FREE_BYTES", "1")]).await;
    let anne = make_account(&cell, "Anne").await;
    let ben = make_account(&cell, "Ben").await;
    let (an_actor_chat, ben_chat) = connect(&anne, &ben).await;
    for core in [&anne.core, &ben.core] {
        assert!(matches!(
            core.server_info().await,
            ServerInfo::Known { media: true, .. }
        ));
    }
    let jpeg = jpeg::tests::picture(1);
    let meta = MediaMeta {
        name: None,
        media_type: "image/jpeg".to_owned(),
        size: jpeg.len() as u64,
        width: None,
        height: None,
        duration_ms: None,
        waveform: None,
        thumbnail: None,
        alt: None,
    };
    let other = stage(&anne.core, &an_actor_chat, &jpeg, meta.clone()).await?;
    assert_eq!(
        anne.core.set_profile_photo(Some(&other)).await,
        SetProfilePhoto::NotFound
    );
    let transfer = stage(&anne.core, PROFILE_SLOT, &jpeg, meta).await?;
    assert_eq!(
        anne.core.set_profile_photo(Some(&transfer)).await,
        SetProfilePhoto::Saved
    );
    let ProfileResult::Ok {
        photo_stamp: Some(event),
        ..
    } = anne.core.profile().await
    else {
        return Err(Failure::State);
    };
    let identity = anne
        .core
        .with_session(|session| Ok(session.identity))
        .await?;
    let owner = crate::member_id(&identity);
    let mut expected = jpeg;
    assert!(jpeg::normalize(&mut expected));
    assert_eq!(
        anne.core
            .photo_bytes("account", "me", &event)
            .await
            .as_ref(),
        Some(&expected)
    );
    let ben_relay = received(&ben.core, &ben_chat, &owner, &event, &expected).await;

    let contact = reachable(&anne.core, "Ben").await;
    let CreateGroup::Started { chat_id: room } = anne
        .core
        .create_group("Trail crew", &[contact], false)
        .await
    else {
        return Err(Failure::State);
    };
    let ben_room = joined_room(&ben.core, 2).await;
    let first_room_relay = received(&ben.core, &ben_room, &owner, &event, &expected).await;
    assert_ne!(first_room_relay, ben_relay);

    // This conversation has never seen the earlier announcement. Seeding it
    // must not copy the existing conversation's pointer or encrypted stream.
    let cat = make_account(&cell, "Cat").await;
    assert!(matches!(
        cat.core.server_info().await,
        ServerInfo::Known { media: true, .. }
    ));
    let (_, cat_chat) = connect(&anne, &cat).await;
    let cat_relay = received(&cat.core, &cat_chat, &owner, &event, &expected).await;
    assert_ne!(cat_relay, ben_relay);
    let contact = reachable(&anne.core, "Cat").await;
    assert_eq!(
        anne.core.add_members(&room, &[contact]).await,
        GroupChange::Done,
    );
    let cat_room = joined_room(&cat.core, 3).await;
    let later_room_relay = received(&cat.core, &cat_room, &owner, &event, &expected).await;
    assert_ne!(later_room_relay, first_room_relay);

    assert_eq!(
        anne.core.set_profile("Anne Taylor").await,
        SetProfile::Saved
    );
    eventually("name changed on Ben's device", || {
        chat_named(&ben.core, "Anne Taylor")
    })
    .await;
    assert!(ben.core.photo_is_current(&ben_chat, &owner, &event).await);
    assert_eq!(
        anne.core.set_profile_photo(None).await,
        SetProfilePhoto::Saved
    );
    eventually(
        "removed avatar no longer authorizes the old path",
        || async { (!ben.core.photo_is_current(&ben_chat, &owner, &event).await).then_some(()) },
    )
    .await;
    assert_eq!(ben.core.photo_bytes(&ben_chat, &owner, &event).await, None);
    Ok(())
}

async fn reachable(core: &Core, name: &str) -> String {
    eventually("contact can be invited", || async {
        let Contacts::Ok { contacts } = core.contacts().await else {
            return None;
        };
        contacts
            .into_iter()
            .find(|row| row.reachable && row.name.as_deref() == Some(name))
            .map(|row| row.id)
    })
    .await
}

async fn joined_room(core: &Core, people: u32) -> String {
    eventually("group Welcome arrives", || async {
        chat_named(core, "Trail crew")
            .await
            .filter(|row| row.kind == ChatKind::Group && row.people == people)
            .map(|row| row.id)
    })
    .await
}

async fn stage(core: &Core, slot: &str, jpeg: &[u8], meta: MediaMeta) -> Result<String, Failure> {
    let result = if slot == PROFILE_SLOT {
        core.profile_photo_begin(meta).await
    } else {
        core.media_begin(slot, meta, false).await
    };
    let MediaBegin::Ok { transfer_id: id } = result else {
        return Err(Failure::State);
    };
    assert!(matches!(core.put_chunk(&id, 0, jpeg), PutChunk::Ok { .. }));
    assert_eq!(
        core.media_finish(&id).await,
        MediaFinish::Sealed {
            pages: None,
            protected: false
        }
    );
    Ok(id)
}

async fn received(core: &Core, chat: &str, owner: &str, event: &str, expected: &[u8]) -> String {
    eventually("authenticated photo bytes arrive", || async {
        let got = core.photo_bytes(chat, owner, event).await?;
        assert_eq!(got, expected);
        core.with_session(|session| {
            session.store.conn().query_row(
                "SELECT blob_id FROM received_photos WHERE chat_id = ?1 AND owner = ?2 AND event = ?3",
                params![chat, owner, event], |row| row.get(0),
            ).map_err(|_| crate::session::Failure::Store)
        }).await.ok()
    }).await
}
