//! What an agent file may be before its source is opened or anything is
//! staged: the target and its role, media on, and the size the account's
//! own cell stores. No other cell is ever asked: a storing cell's refusal
//! of the size ends the send with a receipt instead (ARCHITECTURE.md §6,
//! §9, D14; agents.md A1; delivery.md D11–D13).

use super::super::{HostError, HostSend};
use super::queue;
use crate::agent_card::Role;
use crate::blob::padme::sealed_len;
use crate::cell::largest_plain;
use crate::engine::Core;

impl Core {
    /// Whether this agent may send a file into `chat` now, asked before any
    /// source is opened: `Err` is the outcome [`Core::host_file_send`] would
    /// give. The target and `SendFiles` on both cards, media on, then
    /// `size` (when known) against the home cell's limit, bounded by core's.
    /// Touches no file and no cell but the home.
    pub async fn host_file_preflight(&self, chat: &str, size: Option<u64>) -> Result<(), HostSend> {
        let limit = self.file_limit(chat).await?;
        size.map_or(Ok(()), |size| fits(limit, size))
    }

    /// The largest sealed file `chat` may be sent now.
    pub(super) async fn file_limit(&self, chat: &str) -> Result<u64, HostSend> {
        self.with_session(|session| Ok(queue::target(session, chat, Role::SendFiles).map(|_| ())))
            .await
            .map_err(|_| HostSend::Failed(HostError::Unavailable))?
            .map_err(HostSend::Failed)?;
        self.attachment_limit().await.ok_or(HostSend::NoMedia)
    }
}

/// A file of `size` plain bytes fits `limit` sealed ones; a refusal names
/// the largest that would.
pub(super) fn fits(limit: u64, size: u64) -> Result<(), HostSend> {
    if (1..=limit).contains(&sealed_len(size)) {
        return Ok(());
    }
    let max = Some(largest_plain(limit));
    Err(HostSend::Failed(HostError::TooLarge { max }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_names_the_largest_file_that_fits() {
        let max = largest_plain(1 << 20);
        let refused = HostSend::Failed(HostError::TooLarge { max: Some(max) });
        assert_eq!(fits(1 << 20, max + 1), Err(refused));
        assert_eq!(fits(1 << 20, max), Ok(()));
    }
}
