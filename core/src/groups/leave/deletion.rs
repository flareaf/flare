//! Deliver the voluntary-leave proposal before deleting its signer (roadmap
//! decision 38; docs/guidelines/delivery.md D15–D17).

use crate::Core;
use crate::outcome::GroupChange;
use crate::session::Failure;

impl Core {
    pub(crate) async fn leave_groups_for_deletion(&self) -> Result<(), Failure> {
        let ids = self
            .with_session(|session| {
                let mut statement = session.store.conn().prepare_cached(
                    "SELECT id FROM chats WHERE kind = 'group' AND state IN ('active', 'leaving')
                     ORDER BY id",
                ).map_err(crate::store::StoreError::from)?;
                let rows = statement
                    .query_map([], |row| row.get::<_, String>(0))
                    .map_err(crate::store::StoreError::from)?;
                Ok(rows
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(crate::store::StoreError::from)?)
            })
            .await?;
        if ids.is_empty() {
            return Ok(());
        }
        for id in &ids {
            if !matches!(
                self.leave_group(id).await,
                GroupChange::Pending | GroupChange::NotFound
            ) {
                return Err(Failure::State);
            }
        }
        // `Pending` alone says only that local intent is durable. A preceding
        // commit can hold the proposal back, so give it its turn before we
        // give up the credential needed to post the leave.
        self.flush().await?;
        self.with_session(|session| {
            session.save(|tx| {
                for id in &ids {
                    tx.execute(
                        "UPDATE chats SET leave_sent_at = 0 WHERE id = ?1 AND state = 'leaving'
                         AND EXISTS (SELECT 1 FROM outbox WHERE chat_id = ?1 AND failed = 1
                             AND kind = 'message' AND plaintext IS NULL AND message_id IS NULL)",
                        [id],
                    )?;
                }
                Ok(())
            })
        })
        .await?;
        self.repropose_leaves().await?;
        self.flush().await?;
        self.with_session(|session| {
            let conn = session.store.conn();
            let waiting = conn
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM chats c WHERE c.kind = 'group' AND (
                     c.state = 'active' OR (c.state = 'leaving' AND (
                         COALESCE(c.leave_sent_at, 0) = 0 OR EXISTS (
                             SELECT 1 FROM outbox o WHERE o.chat_id = c.id AND o.kind = 'message'
                             AND o.plaintext IS NULL AND o.message_id IS NULL)))))",
                    [],
                    |row| row.get(0),
                )
                .map_err(crate::store::StoreError::from)?;
            if waiting { Err(Failure::State) } else { Ok(()) }
        })
        .await
    }
}
