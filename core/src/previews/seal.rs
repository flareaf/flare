//! The optional preview offer at the actual local seal (docs/guidelines/
//! release.md R9; envelopes.md E11; delivery.md D15–D17). The flusher probes
//! only after prepare's send checks ask for it; the final check, stripping,
//! MLS seal and outbox write hold the registry against offer transitions.

use rusqlite::params;

use super::commit::keep;
use crate::content::Envelope;
use crate::engine::Core;
use crate::session::{Failure, Session};
use crate::store::outbox;

/// A bounded fresh observation for the account that requested this seal.
/// A negative observation still settles the probe: seal text only.
pub(crate) struct SealOffer {
    identity: [u8; 32],
    epoch: u64,
    offered: bool,
}

impl SealOffer {
    /// Called with the registry held through encryption and the outbox
    /// write. A newer revocation or another account invalidates the answer.
    pub(crate) fn allows(&self, identity: &[u8; 32], epoch: u64) -> bool {
        self.offered && self.identity == *identity && self.epoch == epoch
    }
}

impl Core {
    /// Called only after the unsealed-text branch has passed its send
    /// checks. A missing, slow or revoked offer sends text without a card.
    pub(crate) async fn preview_seal_offer(&self, identity: [u8; 32]) -> SealOffer {
        let epoch = self.inner.previews.epoch();
        let offered = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            self.link_previews_fresh(),
        )
        .await
        .unwrap_or(false);
        SealOffer {
            identity,
            epoch,
            offered,
        }
    }
}

/// True only for queued plaintext carrying the optional field. It is
/// inspected after send eligibility and only on an unsealed entry.
pub(crate) fn carries_preview(plaintext: &[u8]) -> bool {
    plaintext
        .windows(b"\"link_preview\"".len())
        .any(|window| window == b"\"link_preview\"")
}

/// Removes withdrawn metadata before encryption, updating both the entry
/// used by the sealer and the stored plaintext/visible card. The caller
/// holds the registry until the seal and its outbox write are complete.
pub(crate) fn fence(
    session: &mut Session,
    entry: &mut outbox::Entry,
    offered: bool,
    media: bool,
) -> Result<(), Failure> {
    let Some(plaintext) = entry.plaintext.as_deref() else {
        return Ok(());
    };
    let mut envelope = Envelope::from_bytes(plaintext).map_err(|_| Failure::State)?;
    let Some(mut preview) = envelope.link_preview.take() else {
        return Ok(());
    };
    if offered && (media || preview.image.is_none()) {
        return Ok(());
    }
    if !media {
        preview.image = None;
    }
    envelope.link_preview = offered.then_some(preview);
    let bytes = envelope.to_bytes().map_err(|_| Failure::State)?;
    session.save(|tx| {
        tx.prepare_cached("UPDATE outbox SET plaintext = ?2 WHERE seq = ?1 AND token IS NULL")?
            .execute(params![entry.seq, &bytes])?;
        if let Some(message_id) = entry.message_id.as_deref() {
            tx.prepare_cached(
                "UPDATE messages SET link_preview = NULL WHERE chat_id = ?1 AND id = ?2",
            )?
            .execute([&entry.chat_id, message_id])?;
            keep(
                tx,
                &entry.chat_id,
                message_id,
                envelope.link_preview.as_ref(),
            )?;
        }
        Ok(())
    })?;
    entry.plaintext = Some(bytes);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::previews::Previews;

    #[test]
    fn revoked_and_other_account_offers_cannot_keep_metadata() {
        let previews = Previews::default();
        previews.record_offer(true, true);
        let offer = SealOffer {
            identity: [7; 32],
            epoch: previews.epoch(),
            offered: true,
        };
        previews.sealing(|epoch, _| assert!(offer.allows(&[7; 32], epoch)));
        previews.record_offer(false, false);
        previews.record_offer(true, false);
        previews.sealing(|epoch, media| {
            assert!(!offer.allows(&[7; 32], epoch));
            assert!(!media);
        });
        let other = SealOffer {
            identity: [7; 32],
            epoch: previews.epoch(),
            offered: true,
        };
        previews.sealing(|epoch, _| assert!(!other.allows(&[8; 32], epoch)));
    }
}
