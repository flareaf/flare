//! The sponsor checks the exact PAKE answer before reading private details
//! (ARCHITECTURE.md §6; docs/guidelines/agents.md A5).

use super::{Exchange, Pending};
use crate::agents::pairing_payload::{self, HostDetails};
use crate::agents::wire::{Pairing, PairingState};

pub(super) enum DetailsError {
    Waiting,
    Ended,
    Failed,
    Mismatch,
}

pub(super) fn receive_details(
    pending: &Pending,
    observed: &Pairing,
) -> Result<HostDetails, DetailsError> {
    let Exchange::Answered {
        answer, session, ..
    } = &pending.exchange
    else {
        return Err(DetailsError::Waiting);
    };
    match observed.state {
        PairingState::Waiting | PairingState::Answered => Err(DetailsError::Waiting),
        PairingState::Approved | PairingState::Refused | PairingState::Expired => {
            Err(DetailsError::Ended)
        }
        PairingState::Detailed => {
            if observed.answer.as_deref() != Some(answer.as_slice()) {
                return Err(DetailsError::Ended);
            }
            let details = observed.details.as_ref().ok_or(DetailsError::Failed)?;
            pairing_payload::open_details(session, &observed.id, details)
                .map_err(|_| DetailsError::Mismatch)
        }
    }
}
