//! Real-cell notification replacements (docs/app-push.md; docs/guidelines/app.md F4, F5).

use flare_core::outcome::Edit;

use super::{
    Arc, BUDGET, Conversation, Mutex, completed, eventually, headless, next_seq, queued_message,
    this_device, timeline,
};
#[tokio::test]
async fn edits_replace_the_original_slot_but_replayed_arrivals_do_not_alert_again() {
    let chat = Conversation::start().await;
    let notices = Arc::new(Mutex::new(Vec::new()));
    let heard = Arc::clone(&notices);
    chat.ben
        .core
        .set_notifier(Box::new(move |notice| heard.lock().unwrap().push(notice)));
    chat.send_to_ben("the old plan").await;
    let (id, native_id) = eventually("the running app renders the message", || async {
        notices
            .lock()
            .unwrap()
            .iter()
            .find(|n| n.body == "the old plan")
            .map(|n| (n.id.clone(), n.native_id))
    })
    .await;
    let device = this_device(&chat.ben.core).await;
    chat.ben.core.pause().await;
    assert!(completed(headless(&chat.phone, BUDGET).await, 1).is_empty());

    let from = next_seq(&chat.cell, &device);
    assert!(matches!(
        chat.ana
            .core
            .edit(&chat.ana_chat, &id, "the new plan")
            .await,
        Edit::Ok { .. }
    ));
    eventually(
        "the revised message is queued for the suspended phone",
        || async { queued_message(&chat.cell, &device, from) },
    )
    .await;
    let updates = completed(headless(&chat.phone, BUDGET).await, 1);
    let [update] = updates.as_slice() else {
        panic!("one edit, not a new arrival: {updates:?}");
    };
    assert!(update.update_only);
    assert_eq!(update.id, id);
    assert_eq!(update.native_id, native_id);
    assert_eq!(update.body, "the new plan");
    assert!(completed(headless(&chat.phone, BUDGET).await, 1).is_empty());
    chat.ben.core.resume();
    let messages = timeline(&chat.ben.core, &chat.ben_chat).await;
    let edited = messages.iter().find(|m| m.id == id).unwrap();
    assert_eq!(edited.text, "the new plan");
    assert!(edited.edited);
    assert!(matches!(
        chat.ana
            .core
            .edit(&chat.ana_chat, &id, "the final plan")
            .await,
        Edit::Ok { .. }
    ));
    eventually(
        "the running app updates the slot drawn during the wake",
        || async {
            notices
                .lock()
                .unwrap()
                .iter()
                .find(|seen| seen.body == "the final plan")
                .map(|seen| {
                    assert!(seen.update_only && seen.id == id && seen.native_id == native_id)
                })
        },
    )
    .await;
}
