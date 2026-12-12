//! An agent's account on its host: keys made here and never sent, no
//! identity key, and the host's half of pairing (ARCHITECTURE.md §6;
//! docs/guidelines/agents.md A1–A5; docs/guidelines/envelopes.md E2, E3;
//! tmp/flare-backend/audit/m6-security.md C2).

mod install;
pub mod outcome;
pub(crate) mod renewal;
mod vault;
mod wire;

use std::process::Command;

use rand::{Rng, rngs::OsRng};
use zeroize::Zeroizing;

use crate::agent_card::{self, Role};
use crate::agents::outcome::AiLine;
use crate::agents::pairing_payload::{self, HostAi, HostMetadata, PayloadError, VerifiedReply};
use crate::codec::b64url;
use crate::engine::Core;
use crate::link::address_host;
use crate::net::app_metadata::VerifiedClient;
use crate::net::{NetError, Signer};
use crate::pake::{self, HostStart, PakeError, PakeSession};
use crate::text::clean_name;

use outcome::{Approval, PairAnswered, PairApproved, PairOpen};
pub(crate) use vault::{AGENT_ITEM, AgentVault, TOKEN_ITEM};
use wire::{State, WaitFor, Window};

pub(crate) struct Pending {
    window: Window,
    vault: AgentVault,
    expected_app: Option<agent_card::AiLine>,
    phase: Option<Phase>,
}

// Taken only while synchronously moving between phases, or when ending.
enum Phase {
    Waiting {
        start: HostStart,
        metadata: HostMetadata,
    },
    Submitting {
        session: PakeSession,
        details: String,
    },
    Detailed(PakeSession),
    Installing(Box<Installation>),
}

struct Installation {
    id: String,
    token: Zeroizing<String>,
    reply: VerifiedReply,
}

impl Core {
    /// Open a ten-minute pairing without creating an account or writing any keys.
    pub async fn agent_pair_open(&self, label: &str, ai: Option<AiLine>) -> PairOpen {
        self.agent_pair_open_inner(label, ai, None).await
    }

    /// Open the same CPace exchange with the exact verified app disclosure.
    pub async fn agent_pair_open_app(&self, client: &VerifiedClient) -> PairOpen {
        if !client.allowed_on(&self.inner.settings.cell) {
            return PairOpen::Failed;
        }
        self.agent_pair_open_inner(client.name(), None, Some(client.ai_line()))
            .await
    }

    async fn agent_pair_open_inner(
        &self,
        label: &str,
        ai: Option<AiLine>,
        expected_app: Option<agent_card::AiLine>,
    ) -> PairOpen {
        let mut pairing = self.inner.host_pairing.lock().await;
        match self.agent_pairing_available().await {
            Ok(false) => return PairOpen::Exists,
            Err(_) => return PairOpen::Failed,
            Ok(true) => {}
        }
        if pairing.as_ref().is_some_and(|pending| {
            !pending.window.expired() || matches!(pending.phase, Some(Phase::Installing(_)))
        }) {
            return PairOpen::Failed;
        }
        let Some(label) = clean_name(label) else {
            return PairOpen::InvalidLabel;
        };
        let ai = match ai {
            Some(ai) => {
                let (Some(name), Some(vendor)) = (clean_name(&ai.name), clean_name(&ai.vendor))
                else {
                    return PairOpen::Failed;
                };
                Some(HostAi { name, vendor })
            }
            None => None,
        };
        let Ok(machine) = tokio::task::spawn_blocking(machine_name).await else {
            return PairOpen::Failed;
        };
        let metadata = HostMetadata {
            label,
            machine,
            os: os_name().to_owned(),
            ai,
            asserted_url: expected_app
                .as_ref()
                .and_then(|line| line.proven_url.clone()),
        };
        let vault = AgentVault::generate();
        let digits = Zeroizing::new(format!("{:04}", OsRng.gen_range(0..10_000)));
        let Ok((start, hello)) = pake::host_start(&digits) else {
            return PairOpen::Failed;
        };
        let window = match Window::open(self.inner.settings.cell.clone(), &hello).await {
            Ok(window) => window,
            Err(NetError::Unreachable) => return PairOpen::Unreachable,
            Err(error) if error.status() == Some(503) && error.code() == Some("no_code_free") => {
                return PairOpen::NoCodeFree;
            }
            Err(error)
                if error.status() == Some(503) && error.code() == Some("agents_not_offered") =>
            {
                return PairOpen::NotOffered;
            }
            Err(error) if error.status() == Some(429) => return PairOpen::RateLimited,
            Err(_) => return PairOpen::Failed,
        };
        let code = format!("{}-{}", window.selector, digits.as_str());
        let expires_at = window.expires_at.clone();
        *pairing = Some(Pending {
            window,
            vault,
            expected_app,
            phase: Some(Phase::Waiting { start, metadata }),
        });
        PairOpen::Opened { code, expires_at }
    }

    /// Wait for the sponsor's answer, confirm it and submit the sealed Details.
    pub async fn agent_pair_answered(&self) -> PairAnswered {
        let mut pairing = self.inner.host_pairing.lock().await;
        let Some(pending) = pairing.as_mut() else {
            return PairAnswered::Failed;
        };
        let result = pending.answer().await;
        if pending.phase.is_none()
            || matches!(result, PairAnswered::Mismatch | PairAnswered::Expired)
        {
            *pairing = None;
        }
        result
    }

    /// Wait for the sponsor's decision. Only an authenticated approval can
    /// create the account; an approval whose one-time token was lost needs a
    /// new pairing, not a resumed account.
    pub async fn agent_pair_approved(&self) -> PairApproved {
        let mut pairing = self.inner.host_pairing.lock().await;
        let Some(pending) = pairing.as_mut() else {
            return PairApproved::Failed;
        };
        let result = pending.approve(self).await;
        if matches!(
            result,
            PairApproved::Approved { .. }
                | PairApproved::Expired
                | PairApproved::Refused
                | PairApproved::BadReply
        ) {
            *pairing = None;
        }
        result
    }
}

impl Pending {
    async fn answer(&mut self) -> PairAnswered {
        if matches!(self.phase, Some(Phase::Waiting { .. })) {
            let current = match self.window.wait(WaitFor::Answer).await {
                Ok(current) => current,
                Err(error) if error.expired() => return PairAnswered::Expired,
                Err(wire::Error::Net(NetError::Unreachable)) => return PairAnswered::Unreachable,
                Err(_) => return PairAnswered::Failed,
            };
            let answer = match current.state {
                State::Answered => current.answer.as_deref().and_then(wire::exchange),
                State::Expired => return PairAnswered::Expired,
                _ => None,
            };
            let Some(answer) = answer else {
                return PairAnswered::Failed;
            };
            let Some(Phase::Waiting { start, metadata }) = self.phase.take() else {
                return PairAnswered::Failed;
            };
            let (session, details) = match pairing_payload::seal_details(
                start,
                &answer,
                &self.window.id,
                &self.vault.device,
                metadata,
            ) {
                Ok(sealed) => sealed,
                Err(PayloadError::Pake(PakeError::Confirm)) => return PairAnswered::Mismatch,
                Err(_) => return PairAnswered::Failed,
            };
            self.phase = Some(Phase::Submitting {
                session,
                details: b64url(&details),
            });
        }
        match &self.phase {
            Some(Phase::Detailed(session)) => return words(session),
            Some(Phase::Submitting { details, .. }) => {
                let keyid = b64url(self.vault.device.verifying_key().as_bytes());
                let signer = Signer {
                    key: &self.vault.device,
                    keyid: &keyid,
                };
                match self.window.submit_details(&signer, details).await {
                    Ok(()) => {}
                    Err(error) if error.expired() => return PairAnswered::Expired,
                    Err(wire::Error::Net(NetError::Unreachable)) => {
                        return PairAnswered::Unreachable;
                    }
                    Err(_) => return PairAnswered::Failed,
                }
            }
            _ => return PairAnswered::Failed,
        }
        let Some(Phase::Submitting { session, .. }) = self.phase.take() else {
            return PairAnswered::Failed;
        };
        let result = words(&session);
        self.phase = Some(Phase::Detailed(session));
        result
    }

    async fn approve(&mut self, core: &Core) -> PairApproved {
        if let Some(Phase::Detailed(session)) = self.phase.as_ref() {
            let current = match self.window.wait(WaitFor::Decision).await {
                Ok(current) => current,
                Err(error) if error.expired() => return PairApproved::Expired,
                Err(wire::Error::Net(NetError::Unreachable)) => return PairApproved::Unreachable,
                Err(wire::Error::Net(NetError::Unexpected)) => return PairApproved::BadReply,
                Err(_) => return PairApproved::Failed,
            };
            match current.state {
                State::Approved => {}
                State::Refused => return PairApproved::Refused,
                State::Expired => return PairApproved::Expired,
                _ => return PairApproved::Failed,
            }
            let Some(install) = self.verified_approval(session, current) else {
                return PairApproved::BadReply;
            };
            // After this point a retry can only be local. Do not make another
            // claimed read, nor retain the claim or the PAKE session.
            self.window.forget_claim();
            self.phase = Some(Phase::Installing(Box::new(install)));
        }
        let Some(Phase::Installing(install)) = self.phase.as_ref() else {
            return PairApproved::Failed;
        };
        if core
            .install_agent(
                self.window.cell(),
                &install.id,
                &self.vault,
                install.token.clone(),
                &install.reply,
            )
            .await
            .is_err()
        {
            return PairApproved::Failed;
        }
        let Some(Phase::Installing(install)) = self.phase.take() else {
            return PairApproved::Failed;
        };
        PairApproved::Approved {
            approval: presentation(install.reply),
        }
    }

    fn verified_approval(
        &self,
        session: &PakeSession,
        current: wire::Pairing,
    ) -> Option<Installation> {
        let id = current.agent_id?;
        if address_host(&id) != Some(self.window.cell().host.as_str()) {
            return None;
        }
        let token = current.delivery_token.filter(|token| !token.is_empty())?;
        let sealed = wire::exchange(current.reply.as_deref()?)?;
        let now = current.observed_at;
        let reply = pairing_payload::open_reply(
            session,
            &self.window.id,
            &sealed,
            self.vault.device.verifying_key().as_bytes(),
            now,
        )
        .ok()?;
        if reply.card.expires_at > now.saturating_add(30 * 86_400)
            || self.expected_app.as_ref().map_or_else(
                || reply.card.ai.proven_url.is_some(),
                |expected| reply.card.ai != *expected,
            )
        {
            return None;
        }
        Some(Installation { id, token, reply })
    }
}

fn words(session: &PakeSession) -> PairAnswered {
    PairAnswered::Words {
        words: session.check_words().map(str::to_owned),
    }
}

fn presentation(reply: VerifiedReply) -> Approval {
    Approval {
        approved_on: reply.approved_on,
        label: reply.card.shown_label(),
        roles: reply
            .card
            .roles
            .into_iter()
            .map(|role| {
                match role {
                    Role::Read => "read",
                    Role::Send => "send",
                    Role::React => "react",
                    Role::Ask => "ask",
                    Role::SendFiles => "send files",
                }
                .to_owned()
            })
            .collect(),
        chats: reply.chat_names,
        until: reply.until,
    }
}

fn machine_name() -> String {
    Command::new("hostname")
        .output()
        .ok()
        .filter(|ran| ran.status.success())
        .and_then(|ran| {
            std::str::from_utf8(&ran.stdout)
                .ok()?
                .split(['.', '\n', '\r'])
                .next()
                .and_then(clean_name)
        })
        .unwrap_or_else(|| "this computer".to_owned())
}

fn os_name() -> &'static str {
    match std::env::consts::OS {
        "macos" => "macOS",
        "linux" => "Linux",
        "windows" => "Windows",
        other => other,
    }
}
