//! Invalidate locally identified contact grants before removing the signing
//! device (roadmap decision 38; docs/guidelines/keys.md K1, K3).

use std::sync::Arc;

use super::wire::Mode;
use crate::Core;
use crate::contacts::delete_token;
use crate::session::Failure;
use crate::store::{account, contacts};

impl Core {
    /// The caller holds both token-issuer turns. A managed slot identifies
    /// the current selector even when a sibling minted it or a reply was
    /// lost. Do not create new slots during deletion.
    pub(crate) async fn delete_all_reach(&self) -> Result<(), Failure> {
        let (net, rows, invite) = self
            .with_session(|session| {
                let conn = session.store.conn();
                Ok((
                    Arc::clone(&session.net),
                    contacts::reach_due(conn, true, "")?,
                    account::invite_get(conn)?,
                ))
            })
            .await?;
        for row in rows {
            let slot = self.reach_slot(&row.identity).await?;
            if let Mode::Live { selector } = slot.read().await?.mode {
                delete_token(&slot.net, &selector).await?;
                if matches!(slot.read().await?.mode, Mode::Live { .. }) {
                    return Err(Failure::State);
                }
            }
            if let Some(selector) = row.previous {
                delete_token(&net, &selector).await?;
            }
        }
        self.revoke_minted(&net).await?;
        if let Some(invite) = invite {
            delete_token(&net, &invite.selector).await?;
        }
        Ok(())
    }
}
