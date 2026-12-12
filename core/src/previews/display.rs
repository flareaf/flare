//! Whether this device draws web previews at all, for the signed-in person
//! (docs/guidelines/release.md R9; docs/guidelines/envelopes.md E2, E11;
//! docs/guidelines/app.md F3). One local SQLCipher boolean, on until the
//! person turns it off, never a signed setting, own-group sync, a backup or
//! transferred history. Off withholds every card's words and image without
//! erasing a snapshot or a card hidden one by one; On brings back those not
//! hidden. Changing it contacts no site and sends nothing.

use rusqlite::Connection;

use super::outcome::WebPreviewDisplay;
use crate::engine::{Core, Loaded};
use crate::outcome::ServerInfo;
use crate::store::{StoreError, card_display};

impl Core {
    /// The switch as this device keeps it; `unavailable` while the cell
    /// offers no previews.
    pub async fn web_preview_display(&self) -> WebPreviewDisplay {
        self.web_display(None).await
    }

    /// Sets the switch to `shown`, whatever it was.
    pub async fn set_web_preview_display(&self, shown: bool) -> WebPreviewDisplay {
        self.web_display(Some(shown)).await
    }

    async fn web_display(&self, set: Option<bool>) -> WebPreviewDisplay {
        let (mut guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_mut()) else {
            return WebPreviewDisplay::Failed;
        };
        if session.agent.is_some() || session.net.access_lost() {
            return WebPreviewDisplay::Failed;
        }
        // The session first, then the home's cached offer held unchanged
        // through the transaction: a withdrawal waits for it, or wins.
        let home = session.net.client.cell().clone();
        self.with_home_offer(&home, |info| {
            if !info.link_previews() {
                return WebPreviewDisplay::Unavailable;
            }
            let kept = session.save(|tx| {
                if let Some(shown) = set {
                    card_display::set_web_shown(tx, shown)?;
                }
                card_display::web_shown(tx)
            });
            match kept {
                Ok(shown) => WebPreviewDisplay::Ok { shown },
                Err(_) => WebPreviewDisplay::Failed,
            }
        })
    }
}

/// Whether message `id` has a web preview this device draws now: offered,
/// the switch on, and a snapshot that still holds against its text.
pub(crate) fn drawn(
    conn: &Connection,
    chat_id: &str,
    id: &str,
    now: u64,
    info: &ServerInfo,
) -> Result<bool, StoreError> {
    Ok(info.link_previews()
        && card_display::web_shown(conn)?
        && super::commit::checked(conn, chat_id, id, now, info.media())?.is_some())
}
