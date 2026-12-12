//! Present the local account state and retain the writer through a pending
//! erase (docs/guidelines/app.md F3; docs/guidelines/envelopes.md E2).

use super::me;
use crate::engine::{Core, Loaded};
use crate::outcome::AccountState;
use crate::session::Session;

impl Core {
    /// What is on this device (F3's first-run table). A marked account
    /// never reopens as an ordinary session; only its deletion resumes.
    pub async fn account(&self) -> AccountState {
        let (guard, loaded) = self.session().await;
        if self.inner.erasure.pending() {
            let Ok(writer) = guard.writer() else {
                return AccountState::Unavailable;
            };
            drop(guard);
            return self.resume_account_delete(writer).await;
        }
        match loaded {
            Loaded::None => {
                let cell = self.signup_cell();
                self.bind_cell(&cell, Some(&self.signup_name_for(&cell.host)));
                AccountState::None
            }
            Loaded::Locked => AccountState::Locked,
            Loaded::Unavailable => AccountState::Unavailable,
            Loaded::Ready => match guard.as_ref().map(Session::account) {
                Some(Ok(account)) => match account.device_id {
                    None => AccountState::Unpublished {
                        server: account
                            .server
                            .unwrap_or_else(|| self.signup_name_for(&account.cell_host)),
                        name: account.name,
                    },
                    Some(_) if account.access_lost => {
                        AccountState::DeviceAccessLost { me: me(&account) }
                    }
                    Some(_) => AccountState::Ready { me: me(&account) },
                },
                _ => AccountState::Unavailable,
            },
        }
    }

    /// The registered person's home for native integrations, never a pre-signup choice.
    pub async fn published_cell(&self) -> Option<crate::net::CellAddr> {
        self.with_session(|session| {
            let account = session.account()?;
            Ok(
                (account.device_id.is_some() && !account.access_lost && session.agent.is_none())
                    .then(|| session.net.client.cell().clone()),
            )
        })
        .await
        .ok()
        .flatten()
    }
}
