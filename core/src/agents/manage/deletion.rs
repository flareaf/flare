//! Revoke the account's agents and flush their Remove commits before group
//! leave (roadmap decision 38; docs/guidelines/agents.md A4).

use super::{
    State, agents, exact_agent, exact_row, revoke_local, revoke_remote, roster, state, wire,
};
use crate::Core;
use crate::session::Failure;

impl Core {
    pub(crate) async fn revoke_agents_for_deletion(&self) -> Result<(), Failure> {
        let sponsor = self.sponsor().await?;
        let local = self
            .with_session(|session| {
                if !sponsor.matches(session) {
                    return Err(Failure::State);
                }
                Ok(agents::list(session.store.conn())?)
            })
            .await?;
        let remote = roster(&sponsor).await?;
        if local.is_empty() && remote.is_empty() {
            return Ok(());
        }
        for row in &local {
            let observed = exact_agent(&remote, row)?;
            if observed.map_or(row.state != State::Revoked, |actor| {
                actor.revoked_at.is_none()
            }) {
                revoke_remote(&sponsor, row).await?;
            }
        }
        let now = sponsor.net.client.cell_now();
        let changed = self
            .with_session(|session| {
                if !sponsor.matches(session) {
                    return Err(Failure::State);
                }
                session.save(|tx| {
                    let mut changed = false;
                    for row in &local {
                        let current = exact_row(tx, row)?;
                        changed |= revoke_local(tx, &current, now)?.1;
                    }
                    Ok(changed)
                })
            })
            .await?;
        if changed {
            self.emit(crate::outcome::Event::ChatsChanged);
            self.agent_roster_changed();
        }
        for actor in remote
            .iter()
            .filter(|actor| !local.iter().any(|row| row.id == actor.id))
        {
            if actor.revoked_at.is_none() {
                // The authenticated account-wide roster can include a
                // pairing not yet delivered to this device's own group.
                wire::revoke(&sponsor.net, &actor.id).await?;
            }
            self.with_session(|session| {
                if !sponsor.matches(session) {
                    return Err(Failure::State);
                }
                session.save(|tx| {
                    let chats = agents::chats_holding(tx, &actor.agent_key)?;
                    state::queue_removals(
                        tx,
                        &actor.agent_key,
                        &chats,
                        sponsor.net.client.cell_now(),
                    )
                })
            })
            .await?;
        }
        self.flush().await?;
        self.with_session(|session| {
            let conn = session.store.conn();
            for key in local
                .iter()
                .map(|row| &row.key)
                .chain(remote.iter().map(|actor| &actor.agent_key))
            {
                if conn
                    .query_row(
                        "SELECT EXISTS (SELECT 1 FROM members m JOIN chats c ON c.id = m.chat_id
                     WHERE m.identity = ?1 AND m.kind = 'agent' AND m.left_at IS NULL
                     AND c.state IN ('active', 'leaving'))",
                        [key.as_slice()],
                        |row| row.get(0),
                    )
                    .map_err(crate::store::StoreError::from)?
                {
                    return Err(Failure::State);
                }
            }
            Ok(())
        })
        .await
    }
}
