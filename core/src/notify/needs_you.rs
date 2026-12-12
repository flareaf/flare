//! A Needs You item drawn for the lock screen (ARCHITECTURE.md §6;
//! docs/guidelines/envelopes.md E3; docs/guidelines/agents.md A9; app.md F2).
//! An engagement request offers no action there: confirming signs for the
//! sponsor, so its Review opens the confirm screen in the app.

use super::{Notification, NotificationKind, Preview, Renderer, clipped};
use crate::codec::b64url;
use crate::engagement::JoinNotice;
use crate::outcome::{HeldContent, NeedsYouItem};

impl Renderer {
    pub(super) fn needs_you(&self, item: NeedsYouItem) -> Option<Notification> {
        let actions = self.preview != Preview::NewMessage;
        match item {
            NeedsYouItem::Ask {
                ask_id,
                chat_id,
                from_name,
                from_agent,
                question,
                options,
                ..
            } if self.agents || !from_agent => Some(self.draw(
                &ask_id,
                &chat_id,
                NotificationKind::Ask {
                    ask_id: ask_id.clone(),
                    options: if actions { options } else { Vec::new() },
                },
                || format!("{} asks", from_name.as_deref().unwrap_or("Someone")),
                || clipped([question.as_str()]),
            )),
            NeedsYouItem::HeldSend {
                send_id,
                chat_id,
                agent_label,
                content,
                ..
            } if self.agents => Some(self.draw(
                &send_id,
                &chat_id,
                NotificationKind::HeldSend {
                    send_id: send_id.clone(),
                    actions,
                },
                || format!("{agent_label} is waiting to send"),
                || match content {
                    HeldContent::Text { body, .. } => clipped([body.as_str()]),
                    HeldContent::Ask { question, .. } => clipped([question.as_str()]),
                    HeldContent::Media { files, .. } => format!("{} files", files.len()),
                },
            )),
            NeedsYouItem::Engagement {
                request_id,
                chat_id,
                agent_label,
                lander,
                ..
            } if self.agents => Some(self.draw(
                &request_id,
                &chat_id,
                NotificationKind::Engagement {
                    request_id: request_id.clone(),
                },
                || format!("{agent_label} asks to start a conversation"),
                || clipped([lander.title.as_str()]),
            )),
            _ => None,
        }
    }

    /// UC7: "<name> joined <title>", and whether their handle is verified.
    /// It opens the room; closing it is the sponsor's remedy.
    pub(super) fn joined(&self, notice: JoinNotice) -> Notification {
        let id = format!("engagement-joined-{}", b64url(&notice.mls_id));
        let title = crate::chats::title(&notice.chat)
            .unwrap_or_default()
            .to_owned();
        self.draw(
            &id,
            &notice.chat.id,
            NotificationKind::Message,
            || clipped([notice.name.as_str(), " joined ", title.as_str()]),
            || match &notice.handle {
                Some(handle) => format!("Verified @{handle}"),
                None => "Not verified".to_owned(),
            },
        )
    }
}
