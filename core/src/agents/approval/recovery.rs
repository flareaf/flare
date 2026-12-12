//! Reconcile a saved approval without repeating an ambiguous write
//! (docs/guidelines/agents.md A5; ARCHITECTURE.md §6).

use super::super::outcome::DecidePairing;
use super::super::wire::{self, Agent, Pairing, PairingState};
use crate::session::{Failure, Net};
use crate::store::agent_decisions::PendingDecision;

pub(super) struct Resolution {
    pub agent: Option<Agent>,
    pub outcome: DecidePairing,
    pub terminal: bool,
    pub retry_at: Option<i64>,
}

pub(super) async fn resolve(net: &Net, data: &PendingDecision, first: bool) -> Resolution {
    if !first {
        let held = wire::read(net, &data.pairing_id, None).await;
        if !matches!(&held, Ok(pairing) if pairing.state == PairingState::Detailed) {
            return reconcile(net, data, held).await;
        }
        if data.not_before > net.client.cell_now() as i64 {
            return Resolution {
                retry_at: Some(data.not_before),
                ..result(DecidePairing::Confirming, false)
            };
        }
    }
    let Ok(credential) = wire::Credential::new(&data.envelope, data.expires_at) else {
        return result(DecidePairing::Failed, false);
    };
    match wire::decide(
        net,
        &data.pairing_id,
        wire::Decision::Approve {
            credential: &credential,
            reply: &data.sealed_reply,
        },
    )
    .await
    {
        Ok(Some(agent))
            if agent.agent_key == data.agent_key && agent.expires_at == data.expires_at =>
        {
            recover(agent)
        }
        Err(Failure::Net(error))
            if error.status() == Some(409) && error.code() == Some("too_many_agents") =>
        {
            result(DecidePairing::TooManyAgents, true)
        }
        Err(Failure::Net(error))
            if error.status() == Some(429) && error.code() == Some("rate_limited") =>
        {
            let delay = error
                .retry_after()
                .and_then(|delay| i64::try_from(delay).ok())
                .unwrap_or(60);
            Resolution {
                retry_at: Some((net.client.cell_now() as i64).saturating_add(delay.max(1))),
                ..result(DecidePairing::RateLimited, false)
            }
        }
        _ => reconcile(net, data, wire::read(net, &data.pairing_id, None).await).await,
    }
}

async fn reconcile(
    net: &Net,
    data: &PendingDecision,
    held: Result<Pairing, Failure>,
) -> Resolution {
    let swept = match held {
        Ok(pairing) => match pairing.state {
            PairingState::Approved
                if pairing.reply.as_deref() == Some(data.sealed_reply.as_slice()) =>
            {
                false
            }
            PairingState::Approved | PairingState::Refused | PairingState::Expired => {
                return result(DecidePairing::Ended, true);
            }
            _ => return result(DecidePairing::Confirming, false),
        },
        Err(Failure::Net(error))
            if error.status() == Some(404) && error.code() == Some("no_such_pairing") =>
        {
            true
        }
        Err(_) => return result(DecidePairing::Confirming, false),
    };
    let Ok(agents) = wire::list(net).await else {
        return result(DecidePairing::Confirming, false);
    };
    let mut exact = agents
        .into_iter()
        .filter(|actor| actor.agent_key == data.agent_key);
    if let Some(actor) = exact.next() {
        if exact.next().is_none() && actor.expires_at >= data.expires_at {
            return recover(actor);
        }
        return result(DecidePairing::Confirming, false);
    }
    if swept && net.client.cell_now() as i64 > data.expires_at {
        return result(DecidePairing::Ended, true);
    }
    result(DecidePairing::Confirming, false)
}

fn result(outcome: DecidePairing, terminal: bool) -> Resolution {
    Resolution {
        agent: None,
        outcome,
        terminal,
        retry_at: None,
    }
}

fn recover(agent: Agent) -> Resolution {
    Resolution {
        agent: Some(agent),
        outcome: DecidePairing::Confirming,
        terminal: true,
        retry_at: None,
    }
}
