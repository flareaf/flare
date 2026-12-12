//! One browser sign-in, without a password or a network-visible agent key
//! (ARCHITECTURE.md §6; wireframe 10.4; docs/guidelines/agents.md A5).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use flare_core::agents::oauth::OAuthError;
use flare_core::codec::new_id;
use flare_core::net::app_metadata::VerifiedClient;
use flare_core::outcome::{PairAnswered, PairApproved, PairOpen};
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};
use zeroize::Zeroizing;

use super::State;
use crate::out::Out;

const WINDOW: Duration = Duration::from_secs(600);
const START: Duration = Duration::from_secs(10);

pub(super) struct Request {
    pub client: VerifiedClient,
    pub redirect: String,
    pub challenge: String,
    pub state: Option<String>,
}

#[derive(Default)]
pub(super) struct SignIns {
    active: Mutex<Option<Arc<Attempt>>>,
}

pub(super) enum Phase {
    Starting,
    Pairing {
        code: Zeroizing<String>,
        words: Option<[String; 3]>,
    },
    Sponsor,
    Approved(Zeroizing<String>),
    Denied,
    Consumed,
}

pub(super) struct Attempt {
    pub id: String,
    pub input: Request,
    until: Instant,
    phase: watch::Sender<Phase>,
}

impl SignIns {
    pub fn reserve(&self, input: Request) -> Option<Arc<Attempt>> {
        let mut active = self.active.lock().ok()?;
        if active.as_ref().is_some_and(|attempt| !attempt.expired()) {
            return None;
        }
        let (phase, _) = watch::channel(Phase::Starting);
        let attempt = Arc::new(Attempt {
            id: new_id(),
            input,
            until: Instant::now() + WINDOW,
            phase,
        });
        *active = Some(Arc::clone(&attempt));
        Some(attempt)
    }

    pub fn get(&self, id: &str) -> Option<Arc<Attempt>> {
        self.active
            .lock()
            .ok()?
            .as_ref()
            .filter(|attempt| attempt.id == id)
            .cloned()
    }

    pub fn release(&self, attempt: &Attempt) {
        if let Ok(mut active) = self.active.lock()
            && active
                .as_ref()
                .is_some_and(|saved| std::ptr::eq(saved.as_ref(), attempt))
        {
            *active = None;
        }
    }
}

impl Attempt {
    pub fn expired(&self) -> bool {
        Instant::now() >= self.until
    }

    pub fn phase(&self) -> watch::Ref<'_, Phase> {
        self.phase.borrow()
    }

    pub async fn started(&self) {
        let mut watch = self.phase.subscribe();
        let _ = timeout_at(
            Instant::now() + START,
            watch.wait_for(|phase| !matches!(phase, Phase::Starting)),
        )
        .await;
    }

    pub fn take_redirect(&self) -> Option<Result<Zeroizing<String>, ()>> {
        let mut result = None;
        self.phase.send_if_modified(|phase| {
            if self.expired() && !matches!(phase, Phase::Consumed) {
                *phase = Phase::Consumed;
                result = Some(Err(()));
                return true;
            }
            if matches!(phase, Phase::Approved(_) | Phase::Denied) {
                result = Some(match std::mem::replace(phase, Phase::Consumed) {
                    Phase::Approved(code) => Ok(code),
                    _ => Err(()),
                });
                return true;
            }
            false
        });
        result
    }
}

pub(super) fn launch(state: Arc<State>, attempt: Arc<Attempt>, paired: bool) {
    tokio::spawn(async move {
        let result = timeout_at(attempt.until, continue_sign_in(&state, &attempt, paired)).await;
        let phase = match result {
            Ok(Ok(code)) if !attempt.expired() => Phase::Approved(Zeroizing::new(code)),
            _ => Phase::Denied,
        };
        attempt.phase.send_if_modified(|current| {
            if matches!(current, Phase::Consumed) {
                return false;
            }
            *current = phase;
            true
        });
    });
}

async fn continue_sign_in(
    state: &State,
    attempt: &Attempt,
    paired: bool,
) -> Result<String, OAuthError> {
    if paired {
        state.start_core();
        ready(state).await?;
        state
            .print
            .progress("Waiting for the sponsor to approve this sign-in in Flare");
        let id = state
            .core
            .host_oauth_ask(attempt.input.client.client_id())
            .await?;
        attempt.phase.send_replace(Phase::Sponsor);
        let mut changes = state.changes();
        loop {
            changes.borrow_and_update();
            match state.core.host_oauth_answer(&id).await {
                Ok(Some(true)) => break,
                Ok(Some(false)) => return Err(OAuthError::InvalidGrant),
                Ok(None) | Err(OAuthError::Unavailable) => (),
                Err(error) => return Err(error),
            }
            changes
                .changed()
                .await
                .map_err(|_| OAuthError::Unavailable)?;
        }
    } else {
        let PairOpen::Opened { code, expires_at } =
            state.core.agent_pair_open_app(&attempt.input.client).await
        else {
            return Err(OAuthError::Unavailable);
        };
        state
            .print
            .progress(&format!("{} wants to connect", attempt.input.client.host()));
        state.print.print(&Out::PairingCode {
            code: code.clone(),
            expires_at,
        });
        attempt.phase.send_replace(Phase::Pairing {
            code: Zeroizing::new(code),
            words: None,
        });
        let PairAnswered::Words { words } = state.core.agent_pair_answered().await else {
            return Err(OAuthError::InvalidGrant);
        };
        state.print.print(&Out::CheckWords {
            words: words.clone(),
        });
        attempt.phase.send_if_modified(|phase| {
            if let Phase::Pairing { words: shown, .. } = phase {
                *shown = Some(words);
                true
            } else {
                false
            }
        });
        let PairApproved::Approved { approval } = state.core.agent_pair_approved().await else {
            return Err(OAuthError::InvalidGrant);
        };
        state.print.print(&Out::Approved {
            approval: Box::new(approval),
        });
        state.start_core();
        ready(state).await?;
    }
    state
        .core
        .oauth_code(
            attempt.input.client.client_id(),
            &state.resource,
            &attempt.input.redirect,
            &attempt.input.challenge,
        )
        .await
}

async fn ready(state: &State) -> Result<(), OAuthError> {
    let mut changes = state.changes();
    loop {
        changes.borrow_and_update();
        if state.core.host_oauth_room_ready().await {
            return Ok(());
        }
        changes
            .changed()
            .await
            .map_err(|_| OAuthError::Unavailable)?;
    }
}
