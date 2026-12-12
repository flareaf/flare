//! Host availability is proved by the bound mailbox, not by a send-path
//! refusal (ARCHITECTURE.md §6; docs/guidelines/agents.md A4; keys.md K1).

use crate::engine::Core;
use crate::link::Roster;
use crate::net::{Client, Signer};
use crate::outcome::{ConnectionState, Event};
use crate::session::{Failure, Net};
use crate::store::agent_self;

pub(crate) fn authenticated_stream(response: &reqwest::Response) -> bool {
    let headers = response.headers();
    response.status() == reqwest::StatusCode::OK
        && headers
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            == Some("application/x-ndjson")
        && headers
            .get("flare-nonce")
            .and_then(|value| value.to_str().ok())
            .and_then(crate::codec::unb64url)
            .is_some_and(|nonce| nonce.len() == 32)
}

impl Core {
    pub(crate) fn wake_host_after_mail(&self, net: &Net, files: bool) {
        if net.agent_token().is_some() {
            if files {
                self.inner.host_files_wake.notify_one();
            }
            self.inner.host_settled.notify_waiters();
        }
    }

    /// Stream errors carry no problem body. Confirm a potential end on the
    /// same home with independent challenges and the exact `signature` code.
    pub(crate) async fn verify_host_refusal(&self, net: &Net, error: &Failure) {
        if !matches!(error, Failure::Net(error) if error.status() == Some(401)) {
            return;
        }
        let Ok(Some(server)) = self
            .with_session(|session| {
                if !session.owns_active_net(net)
                    || session
                        .agent
                        .as_ref()
                        .is_none_or(|host| host.card.expires_at <= net.client.cell_now())
                {
                    return Ok(None);
                }
                Ok(session.account()?.server)
            })
            .await
        else {
            return;
        };

        let Ok(fresh) = Client::new(net.client.cell().clone()) else {
            return;
        };
        let Ok(roster) = Roster::read(&fresh).await else {
            return;
        };
        if roster.server != server {
            return;
        }
        let Some(id) = net.device_id() else { return };
        let signer = Signer {
            key: net.registration_signer().key,
            keyid: &id,
        };
        if !fresh
            .signed_fresh_status(&signer, "/v1/mailbox?follow=false")
            .await
            .is_err_and(|error| error.signature_refused())
        {
            return;
        }
        let changed = self
            .with_session(|session| {
                if !session.owns_active_net(net)
                    || session.agent.as_ref().is_none_or(|host| {
                        host.id != id || host.card.expires_at <= fresh.cell_now()
                    })
                {
                    return Ok(false);
                }
                let changed = session.save(|tx| {
                    let changed = agent_self::mark_revoked(tx, &id)?;
                    if changed {
                        super::hold::revoke(tx)?;
                    }
                    Ok(changed)
                })?;
                if changed {
                    session.net.set_access_lost(true);
                }
                Ok(changed)
            })
            .await
            .unwrap_or(false);
        if changed {
            self.inner.host_settled.notify_waiters();
            self.set_connection(ConnectionState::Offline);
            self.emit(Event::AgentsChanged);
            self.emit(Event::ChatsChanged);
        }
    }
}
