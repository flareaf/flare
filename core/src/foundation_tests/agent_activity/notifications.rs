//! Notification mutations use existing real-cell ask and held-send journeys
//! (docs/guidelines/app.md F2, F5; wireframe 7.5).

use crate::Core;
use crate::notify::{Preview, SetNotificationSettings};
use crate::outcome::{AnswerAsk, Verdict};

pub(super) async fn answer_once(core: &Core, chat: &str, id: &str, labels: &[String]) {
    let mut different = labels.to_vec();
    different.swap(0, 1);
    assert_eq!(
        core.answer_notification_ask(chat, id, 0, &different, || true)
            .await,
        AnswerAsk::Gone
    );
    assert_eq!(
        core.answer_notification_ask(chat, id, 0, labels, || false)
            .await,
        AnswerAsk::Gone
    );
    assert_eq!(
        core.set_notification_settings(Preview::NewMessage, true)
            .await,
        SetNotificationSettings::Ok
    );
    assert_eq!(
        core.answer_notification_ask(chat, id, 0, labels, || true)
            .await,
        AnswerAsk::Gone
    );
    // Turning off agent attention still lets people answer other people.
    assert_eq!(
        core.set_notification_settings(Preview::NameOnly, false)
            .await,
        SetNotificationSettings::Ok
    );
    assert_eq!(
        core.answer_notification_ask(chat, id, 0, labels, || true)
            .await,
        AnswerAsk::Sent
    );
    assert_eq!(
        core.answer_notification_ask(chat, id, 1, labels, || true)
            .await,
        AnswerAsk::Gone
    );
}

pub(super) async fn refused_held(core: &Core, target: &str, other: &str, id: &str) {
    assert_eq!(
        core.decide_notification_send(other, id, true, || true)
            .await,
        Verdict::Gone
    );
    assert_eq!(
        core.set_notification_settings(Preview::NameAndMessage, false)
            .await,
        SetNotificationSettings::Ok
    );
    assert_eq!(
        core.decide_notification_send(target, id, false, || true)
            .await,
        Verdict::Gone
    );
    assert_eq!(
        core.set_notification_settings(Preview::NameAndMessage, true)
            .await,
        SetNotificationSettings::Ok
    );
}
