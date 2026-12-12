//! A timed mute quiets new alerts but still replaces one already shown, so
//! no stale text stays in the drawer (E3; app.md F4).
use super::*;
use crate::content::SyncSetting;
use crate::messages::notify::mute_key;
use crate::store::settings;

#[test]
fn an_edit_after_a_mute_still_replaces_its_shown_alert() -> Result<(), StoreError> {
    let mut store = room(ChatKind::Person)?;
    let before = Before::read(store.conn())?;
    let row = put(store.conn(), "shown", "the old plan", false)?;
    assert_eq!(after(&mut store, before, &[event(&row)])?.len(), 1);

    let until = crate::clock::unix_millis() + 3_600_000;
    let mute = SyncSetting {
        value: until.to_string(),
        at: 1,
        credential: String::new(),
        signature: String::new(),
    };
    assert!(settings::put(store.conn(), &mute_key(GROUP), &mute, &ME)?);
    let before = Before::read(store.conn())?;
    let fresh = put(store.conn(), "fresh", "while muted", false)?;
    assert!(after(&mut store, before, &[event(&fresh)])?.is_empty());

    store.conn().execute(
        "UPDATE messages SET text = 'the new plan' WHERE id = 'shown'",
        [],
    )?;
    let edited = messages::get(store.conn(), ROOM, "shown")?.ok_or(StoreError::Db)?;
    let before = Before::read(store.conn())?;
    let updates = store.tx(|tx| Renderer::after_store(tx, before, &[event(&edited)], &ME, true))?;
    let [update] = updates.as_slice() else {
        return Err(StoreError::Db);
    };
    assert!(update.update_only);
    assert_eq!(
        (update.id.as_str(), update.body.as_str()),
        ("shown", "the new plan")
    );
    Ok(())
}
