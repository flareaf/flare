//! Sponsor-side PAKE, between entering a code and confirming approval
//! (ARCHITECTURE.md §6; docs/guidelines/agents.md A5, app.md F3).

mod incoming;

use std::sync::Arc;

use tokio::sync::Mutex;
use zeroize::Zeroizing;

use super::outcome::{AiLine, AnswerPairing, FindPairing, PairingDetails, PairingView};
use super::pairing_payload::HostDetails;
use super::wire::{self, PairingState};
use crate::engine::Core;
use crate::net::NetError;
use crate::net::app_metadata::{self, VerifiedClient};
use crate::pake::{PakeSession, sponsor_answer};
use crate::session::{Failure, Net, Session};
use incoming::{DetailsError, receive_details};

#[derive(Default)]
pub(crate) struct Pairings {
    /// Serializes a new code, an answer and a person's explicit decision.
    /// Reading an offer may long-poll, and never holds this turn.
    pub(super) turn: Mutex<()>,
    pub(super) pending: Mutex<Option<Pending>>,
}

impl Pairings {
    pub(crate) async fn exclusive(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.turn.lock().await
    }

    pub(crate) async fn reset(&self) {
        self.pending.lock().await.take();
    }

    pub(super) async fn expiry(&self) -> Option<std::time::Duration> {
        let mut pending = self.pending.lock().await;
        if pending.as_ref().is_some_and(Pending::expired) {
            pending.take();
        }
        pending.as_ref().map(|pending| {
            pending
                .deadline
                .saturating_duration_since(tokio::time::Instant::now())
        })
    }
}

#[derive(Clone)]
pub(crate) struct Sponsor {
    pub net: Arc<Net>,
    pub identity: [u8; 32],
    pub device_id: String,
}

impl Sponsor {
    pub(super) fn matches(&self, session: &Session) -> bool {
        Arc::ptr_eq(&self.net, &session.net)
            && session.identity == self.identity
            && session.net.registered()
    }

    pub(super) fn now(&self) -> i64 {
        self.net.client.cell_now() as i64
    }
}

pub(super) struct Pending {
    id: String,
    deadline: tokio::time::Instant,
    pub(super) sponsor: Sponsor,
    exchange: Exchange,
    details: Option<HostDetails>,
    app: Option<VerifiedClient>,
}

enum Exchange {
    Found {
        hello: Vec<u8>,
        password: Zeroizing<String>,
    },
    Answered {
        answer: Vec<u8>,
        session: PakeSession,
        queued: bool,
    },
}

impl Pending {
    pub(super) fn is(&self, id: &str) -> bool {
        self.id == id
    }

    pub(super) fn expired(&self) -> bool {
        tokio::time::Instant::now() >= self.deadline || !self.sponsor.net.registered()
    }

    pub(super) fn confirmed(&self) -> Option<(&PakeSession, &HostDetails)> {
        let Exchange::Answered { session, .. } = &self.exchange else {
            return None;
        };
        Some((session, self.details.as_ref()?))
    }

    pub(super) fn app(&self) -> Option<&VerifiedClient> {
        self.app.as_ref()
    }

    fn view(&self) -> Option<PairingView> {
        let (session, details) = self.confirmed()?;
        let meta = &details.metadata;
        Some(PairingView {
            check_words: session.check_words(),
            label: self
                .app()
                .map_or_else(|| meta.label.clone(), |app| app.name().to_owned()),
            machine: meta.machine.clone(),
            os: meta.os.clone(),
            proven_url: self.app().map(|app| app.client_id().to_owned()),
            ai: if let Some(app) = self.app() {
                Some(AiLine {
                    name: app.name().to_owned(),
                    vendor: app.host().to_owned(),
                })
            } else {
                meta.ai.as_ref().map(|ai| AiLine {
                    name: ai.name.clone(),
                    vendor: ai.vendor.clone(),
                })
            },
        })
    }
}

fn halves(code: &str) -> Option<(&str, &str)> {
    let code = code.trim();
    let (selector, rest) = code.split_at_checked(4)?;
    let secret = rest.strip_prefix('-').unwrap_or(rest);
    if secret.len() != 4
        || !selector
            .bytes()
            .chain(secret.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some((selector, secret))
}

impl Core {
    pub(crate) async fn sponsor(&self) -> Result<Sponsor, Failure> {
        self.with_session(|session| {
            if !session.net.registered() {
                return Err(Failure::State);
            }
            Ok(Sponsor {
                net: Arc::clone(&session.net),
                identity: session.identity,
                device_id: session.net.device_id().ok_or(Failure::State)?,
            })
        })
        .await
    }

    pub async fn find_pairing(&self, code: &str) -> FindPairing {
        let Some((selector, password)) = halves(code) else {
            return FindPairing::Invalid;
        };
        let _turn = self.inner.pairings.turn.lock().await;
        let Ok(sponsor) = self.sponsor().await else {
            return FindPairing::Failed;
        };
        let found = match wire::find(&sponsor.net, selector).await {
            Ok(pairing) => pairing,
            Err(error) => {
                return match failure(&error) {
                    Refusal::Ended => FindPairing::NoAgentWaiting,
                    Refusal::Rate => FindPairing::RateLimited,
                    Refusal::Unreachable => FindPairing::Unreachable,
                    Refusal::Other => FindPairing::Failed,
                };
            }
        };
        let lifetime = found.expires_at.saturating_sub(sponsor.now()).clamp(0, 600);
        if !sponsor.net.registered() || found.state != PairingState::Waiting || lifetime == 0 {
            return FindPairing::NoAgentWaiting;
        }
        *self.inner.pairings.pending.lock().await = Some(Pending {
            id: found.id.clone(),
            sponsor,
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(lifetime as u64),
            details: None,
            app: None,
            exchange: Exchange::Found {
                hello: found.hello,
                password: Zeroizing::new(password.to_owned()),
            },
        });
        self.inner.agents_wake.notify_one();
        FindPairing::Found {
            pairing_id: found.id,
        }
    }

    pub async fn answer_pairing(&self, id: &str) -> AnswerPairing {
        let _turn = self.inner.pairings.turn.lock().await;
        let (net, answer) = {
            let mut pending = self.inner.pairings.pending.lock().await;
            let Some(pending) = pending.as_mut().filter(|p| p.is(id) && !p.expired()) else {
                return AnswerPairing::Ended;
            };
            if let Exchange::Found { hello, password } = &pending.exchange {
                let Ok((session, answer)) = sponsor_answer(hello, password) else {
                    return AnswerPairing::Failed;
                };
                pending.exchange = Exchange::Answered {
                    answer,
                    session,
                    queued: false,
                };
            }
            let Exchange::Answered { answer, queued, .. } = &pending.exchange else {
                return AnswerPairing::Failed;
            };
            if *queued {
                return AnswerPairing::Answered;
            }
            (Arc::clone(&pending.sponsor.net), answer.clone())
        };
        let result = answer_once(&net, id, &answer).await;
        if result == AnswerPairing::Answered
            && let Some(pending) = self
                .inner
                .pairings
                .pending
                .lock()
                .await
                .as_mut()
                .filter(|p| p.is(id))
            && let Exchange::Answered { queued, .. } = &mut pending.exchange
        {
            *queued = true;
        }
        result
    }

    pub async fn pairing_details(&self, id: &str) -> PairingDetails {
        let net = {
            let pending = self.inner.pairings.pending.lock().await;
            let Some(pending) = pending.as_ref().filter(|p| p.is(id) && !p.expired()) else {
                return PairingDetails::Ended;
            };
            if let Some(view) = pending.view() {
                return PairingDetails::Ready { view };
            }
            if !matches!(pending.exchange, Exchange::Answered { queued: true, .. }) {
                return PairingDetails::Waiting;
            }
            Arc::clone(&pending.sponsor.net)
        };
        let observed = match wire::read(&net, id, Some(PairingState::Answered)).await {
            Ok(pairing) => pairing,
            Err(error) => {
                return match failure(&error) {
                    Refusal::Ended => PairingDetails::Ended,
                    Refusal::Rate => PairingDetails::RateLimited,
                    Refusal::Unreachable => PairingDetails::Unreachable,
                    Refusal::Other => PairingDetails::Failed,
                };
            }
        };
        let _turn = self.inner.pairings.turn.lock().await;
        let details = {
            let pending = self.inner.pairings.pending.lock().await;
            let Some(pending) = pending
                .as_ref()
                .filter(|p| p.is(id) && !p.expired() && Arc::ptr_eq(&p.sponsor.net, &net))
            else {
                return PairingDetails::Ended;
            };
            if let Some(view) = pending.view() {
                return PairingDetails::Ready { view };
            }
            receive_details(pending, &observed)
        };
        let details = match details {
            Ok(details) => details,
            Err(DetailsError::Mismatch) => {
                // Failed confirmation reveals no host details.
                let _ = wire::decide(&net, id, wire::Decision::Refuse).await;
                self.inner.pairings.pending.lock().await.take();
                return PairingDetails::Mismatch;
            }
            Err(DetailsError::Waiting) => return PairingDetails::Waiting,
            Err(DetailsError::Ended) => return PairingDetails::Ended,
            Err(DetailsError::Failed) => return PairingDetails::Failed,
        };
        let app = if let Some(url) = &details.metadata.asserted_url {
            let local = app_metadata::local_cell(net.client.cell());
            match app_metadata::verify(url, None, local).await {
                Ok(app) => Some(app),
                Err(_) => {
                    let _ = wire::decide(&net, id, wire::Decision::Refuse).await;
                    self.inner.pairings.pending.lock().await.take();
                    return PairingDetails::Failed;
                }
            }
        } else {
            None
        };
        let mut held = self.inner.pairings.pending.lock().await;
        let Some(pending) = held
            .as_mut()
            .filter(|p| p.is(id) && !p.expired() && Arc::ptr_eq(&p.sponsor.net, &net))
        else {
            return PairingDetails::Ended;
        };
        pending.details = Some(details);
        pending.app = app;
        pending
            .view()
            .map_or(PairingDetails::Failed, |view| PairingDetails::Ready {
                view,
            })
    }
}

async fn answer_once(net: &Net, id: &str, answer: &[u8]) -> AnswerPairing {
    let error = match wire::answer(net, id, answer).await {
        Ok(()) => return AnswerPairing::Answered,
        Err(error) => error,
    };
    let conflict = matches!(&error, Failure::Net(error) if error.status() == Some(409));
    let retryable =
        matches!(&error, Failure::Net(error) if error.status().is_some_and(|code| code >= 500));
    if (conflict || retryable || matches!(failure(&error), Refusal::Unreachable))
        && let Ok(held) = wire::read(net, id, None).await
    {
        if matches!(held.state, PairingState::Answered | PairingState::Detailed) {
            return if held.answer.as_deref() == Some(answer) {
                AnswerPairing::Answered
            } else {
                AnswerPairing::AlreadyAnswered
            };
        }
        if matches!(
            held.state,
            PairingState::Approved | PairingState::Refused | PairingState::Expired
        ) {
            return AnswerPairing::Ended;
        }
    }
    match failure(&error) {
        Refusal::Ended => AnswerPairing::Ended,
        Refusal::Rate => AnswerPairing::RateLimited,
        Refusal::Unreachable => AnswerPairing::Unreachable,
        Refusal::Other if conflict => AnswerPairing::AlreadyAnswered,
        Refusal::Other => AnswerPairing::Failed,
    }
}

pub(super) enum Refusal {
    Ended,
    Rate,
    Unreachable,
    Other,
}

pub(super) fn failure(error: &Failure) -> Refusal {
    match error {
        Failure::Net(NetError::Unreachable) => Refusal::Unreachable,
        Failure::Net(error) if matches!(error.status(), Some(404 | 410)) => Refusal::Ended,
        Failure::Net(error) if error.status() == Some(429) => Refusal::Rate,
        _ => Refusal::Other,
    }
}
