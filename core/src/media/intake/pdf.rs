//! What a sealed PDF intake says of itself before it is sent: the page
//! count core counted on the staged ciphertext, whether it is encrypted,
//! and the cover the person's app drew (docs/guidelines/envelopes.md E2,
//! E10; docs/guidelines/app.md F2).
//!
//! A person's PDF is held while core reads it: from `media_finish` sealing
//! it until that call has recorded what it read, it can be neither taken
//! for a send nor given a cover, so nothing leaves before core knows
//! whether it is encrypted.

use zeroize::Zeroizing;

use super::{IntakeError, Intakes, State};
use crate::codec::b64url;
use crate::document::Kind;
use crate::media::source::{MediaSource, MediaSourceFields};

/// A PDF intake's description, carried by `take` into its pointer.
#[derive(Clone, Debug, Default)]
pub(crate) struct Described {
    pub pages: Option<u32>,
    pub protected: bool,
    pub cover: Option<String>,
    /// Being read by `media_finish`: not yet taken or covered.
    pub inspecting: bool,
}

impl Intakes {
    /// The sealed, staged PDF as a readable source; `None` for any other
    /// file or an intake not yet sealed.
    pub(crate) fn staged_pdf(&self, transfer_id: &str) -> Result<Option<MediaSource>, IntakeError> {
        let held = self.0.lock().map_err(|_| IntakeError::Failed)?;
        let intake = held.get(transfer_id).ok_or(IntakeError::Unknown)?;
        let State::Ready { staged, sealed, .. } = &intake.state else {
            return Ok(None);
        };
        if Kind::of(&intake.meta.media_type) != Some(Kind::Pdf) {
            return Ok(None);
        }
        Ok(Some(MediaSource::new(MediaSourceFields {
            name: intake.meta.name.clone(),
            media_type: intake.meta.media_type.clone(),
            plain_len: sealed.plain_len,
            sealed_len: sealed.sealed_len,
            path: staged.path().to_path_buf(),
            key: Zeroizing::new(sealed.key),
            stamp: b64url(&sealed.digest),
        })))
    }

    /// Holds a person's PDF while `media_finish` seals and reads it; a
    /// forward's copy, already described, is never held.
    pub(crate) fn hold_for_inspection(&self, transfer_id: &str) -> Result<(), IntakeError> {
        let mut held = self.0.lock().map_err(|_| IntakeError::Failed)?;
        let intake = held.get_mut(transfer_id).ok_or(IntakeError::Unknown)?;
        if intake.draft && Kind::of(&intake.meta.media_type) == Some(Kind::Pdf) {
            intake.described.inspecting = true;
        }
        Ok(())
    }

    /// Ends the hold once `media_finish` is done, whether or not it could
    /// read the file.
    pub(crate) fn inspected(&self, transfer_id: &str) -> Result<(), IntakeError> {
        let mut held = self.0.lock().map_err(|_| IntakeError::Failed)?;
        let intake = held.get_mut(transfer_id).ok_or(IntakeError::Unknown)?;
        intake.described.inspecting = false;
        Ok(())
    }

    /// Records what core read of a sealed PDF and ends its hold; a later
    /// cover is kept only for one that is not protected.
    pub(crate) fn set_pdf(
        &self,
        transfer_id: &str,
        pages: Option<u32>,
        protected: bool,
    ) -> Result<(), IntakeError> {
        let mut held = self.0.lock().map_err(|_| IntakeError::Failed)?;
        let intake = held.get_mut(transfer_id).ok_or(IntakeError::Unknown)?;
        intake.described.pages = pages;
        intake.described.protected = protected;
        intake.described.inspecting = false;
        if protected {
            intake.described.cover = None;
        }
        Ok(())
    }

    /// Keeps the person's cover on a sealed, unprotected PDF not yet sent
    /// and no longer being read: `false` for anything else.
    pub(crate) fn set_cover(&self, transfer_id: &str, cover: String) -> Result<bool, IntakeError> {
        let mut held = self.0.lock().map_err(|_| IntakeError::Failed)?;
        let intake = held.get_mut(transfer_id).ok_or(IntakeError::Unknown)?;
        let ready = matches!(intake.state, State::Ready { .. });
        let pdf = Kind::of(&intake.meta.media_type) == Some(Kind::Pdf);
        let described = &intake.described;
        if !ready || !pdf || !intake.draft || described.protected || described.inspecting {
            return Ok(false);
        }
        intake.described.cover = Some(cover);
        Ok(true)
    }

    /// A forward's copy carries its source's page count and cover as they
    /// were checked when they arrived.
    pub(crate) fn describe(
        &self,
        transfer_id: &str,
        described: Described,
    ) -> Result<(), IntakeError> {
        let mut held = self.0.lock().map_err(|_| IntakeError::Failed)?;
        let intake = held.get_mut(transfer_id).ok_or(IntakeError::Unknown)?;
        if Kind::of(&intake.meta.media_type) == Some(Kind::Pdf) {
            intake.described = described;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::super::{IntakeError, Intakes};
    use crate::media::MediaMeta;

    fn meta(media_type: &str) -> MediaMeta {
        MediaMeta {
            name: Some("Plan.pdf".into()),
            media_type: media_type.into(),
            size: 9,
            width: None,
            height: None,
            duration_ms: None,
            waveform: None,
            thumbnail: None,
            alt: None,
        }
    }

    /// Sealed as `media_finish` seals it, before it has read the file.
    fn sealed(intakes: &Intakes, dir: &std::path::Path, media_type: &str) -> String {
        let id = intakes.begin(dir, "chat", meta(media_type), false).unwrap();
        intakes.put_chunk(&id, 0, b"%PDF-1.7\n").unwrap();
        intakes.hold_for_inspection(&id).unwrap();
        intakes.finish(&id).unwrap();
        id
    }

    #[test]
    fn a_pdf_waits_for_its_reading() {
        let dir = tempfile::tempdir().unwrap();
        let intakes = Intakes::default();
        let id = sealed(&intakes, dir.path(), "application/pdf");
        // Between the seal and the reading: no send, no cover.
        let ids = std::slice::from_ref(&id);
        assert!(matches!(
            intakes.take("chat", ids),
            Err(IntakeError::Unknown)
        ));
        assert!(!intakes.set_cover(&id, "AAAA".into()).unwrap());
        // Read as encrypted: still no cover, and it may be sent.
        intakes.set_pdf(&id, None, true).unwrap();
        assert!(!intakes.set_cover(&id, "AAAA".into()).unwrap());
        assert_eq!(intakes.take("chat", ids).unwrap().len(), 1);

        // A reading that failed still ends the hold.
        let id = sealed(&intakes, dir.path(), "application/pdf");
        intakes.inspected(&id).unwrap();
        assert!(intakes.set_cover(&id, "AAAA".into()).unwrap());
        assert_eq!(intakes.take("chat", &[id]).unwrap().len(), 1);
        // Any other file is never held.
        let id = sealed(&intakes, dir.path(), "application/zip");
        assert_eq!(intakes.take("chat", &[id]).unwrap().len(), 1);
    }
}
