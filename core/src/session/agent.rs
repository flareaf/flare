//! Host transport authority and its keychain-owned bearer (ARCHITECTURE.md
//! §6; docs/guidelines/agents.md A1, A2, A4; envelopes.md E3).

use std::sync::atomic::{AtomicBool, Ordering};

use ed25519_dalek::SigningKey;
use zeroize::Zeroizing;

use super::{CellAddr, Net, NetError};

pub(super) struct AgentLink {
    token: Zeroizing<String>,
    online: AtomicBool,
}

pub(crate) struct AgentFollow<'a>(&'a AtomicBool);

impl Drop for AgentFollow<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Net {
    pub(crate) fn for_host(
        cell: CellAddr,
        device: SigningKey,
        id: String,
        token: Zeroizing<String>,
    ) -> Result<Self, NetError> {
        let mut net = Self::new(cell, device, Some(id))?;
        net.agent = Some(AgentLink {
            token,
            online: AtomicBool::new(false),
        });
        Ok(net)
    }

    pub(crate) fn agent_token(&self) -> Option<&str> {
        self.agent.as_ref().map(|agent| agent.token.as_str())
    }

    pub(crate) fn agent_online(&self) -> bool {
        self.agent
            .as_ref()
            .is_some_and(|agent| agent.online.load(Ordering::Acquire))
    }

    pub(crate) fn follow_agent(&self) -> Option<AgentFollow<'_>> {
        self.agent.as_ref().map(|agent| {
            agent.online.store(true, Ordering::Release);
            AgentFollow(&agent.online)
        })
    }
}
