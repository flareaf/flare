//! Accept only the live negotiation and authenticated signing subject
//! (envelopes.md E1/E4; app.md F2).

use super::{Call, Direction, MAX_CANDIDATES, MAX_REMOTE_DESCRIPTIONS, State};
use crate::calls::wire::{IceFragments, Subject, Wire, pending_end, wire_reason};
use crate::content::CallStep;
use crate::outcome::{EndReason, SignalView};

impl Call {
    pub fn selects(&self, wire: &Wire) -> bool {
        wire.step == CallStep::Answer
            && self.direction == Direction::Out
            && self.peer.is_none()
            && self.local_offer.as_ref() == Some(&wire.round)
            && self.description_room()
    }

    /// Classify terminal frames before saving their timeline disposition.
    pub fn remote_end(
        &self,
        sibling: bool,
        own: Subject,
        subject: Subject,
        wire: &Wire,
    ) -> Option<EndReason> {
        if !self.live() || subject == own {
            return None;
        }
        if self.direction == Direction::In && wire.round == wire.id {
            let root_pending =
                self.established.is_none() && self.remote_offer.as_ref() == Some(&wire.round);
            if (root_pending || !sibling && wire.selection())
                && let Some(reason) = pending_end(wire, self.peer?, own, subject, sibling)
            {
                return Some(reason);
            }
        }
        // Established termination is call-wide, even during rolled-back glare.
        if sibling
            || self.peer.is_some_and(|peer| peer != subject)
            || wire.target.is_some_and(|target| target != own)
            || wire.step != CallStep::Hangup
        {
            return None;
        }
        ((self.peer == Some(subject) && self.established.is_some())
            || self.local_offer.as_ref() == Some(&wire.round)
            || self.remote_offer.as_ref() == Some(&wire.round))
        .then(|| wire_reason(wire.payload.as_deref()))
        .flatten()
    }

    pub fn remote(
        &mut self,
        own_account: bool,
        self_subject: Subject,
        subject: Subject,
        wire: Wire,
    ) -> bool {
        if let Some(reason) = self.remote_end(own_account, self_subject, subject, &wire) {
            self.end(reason, None);
            return true;
        }
        if !self.live()
            || subject == self_subject
            || own_account
            || self.peer.is_some_and(|peer| peer != subject)
            || wire.selection()
            || wire.target.is_some_and(|target| target != self_subject)
        {
            return false;
        }
        match wire.step {
            CallStep::Offer
                if self.peer == Some(subject)
                    && self.established.is_some()
                    && self.remote_offer.is_none()
                    && self.description_room()
                    && (self.local_offer.is_none() || self.direction == Direction::In)
                    && wire.round != wire.id
                    && self.established.as_ref() != Some(&wire.round) =>
            {
                self.local_offer = None;
                self.remote_offer = Some(wire.round.clone());
                self.local_ice = IceFragments::default();
                self.remote_description(subject, wire);
                true
            }
            CallStep::Answer
                if self.local_offer.as_ref() == Some(&wire.round) && self.description_room() =>
            {
                self.peer = Some(subject);
                self.local_offer = None;
                self.established = Some(wire.round.clone());
                if self.state == State::RingingOut {
                    self.state = State::Connecting;
                }
                self.remote_description(subject, wire);
                true
            }
            CallStep::Candidate
                if self.local_offer.as_ref() == Some(&wire.round)
                    || (self.direction == Direction::In
                        && self.established.is_none()
                        && self.remote_offer.as_ref() == Some(&wire.round)) =>
            {
                if self.waiting.len() < MAX_CANDIDATES
                    && self
                        .waiting
                        .iter()
                        .filter(|(from, _)| *from == subject)
                        .count()
                        < MAX_CANDIDATES / 2
                {
                    self.waiting.push_back((subject, wire));
                }
                false
            }
            CallStep::Candidate
                if self.peer == Some(subject)
                    && self.remote_offer.as_ref().or(self.established.as_ref())
                        == Some(&wire.round)
                    && self.remote_ice.matches(wire.payload.as_deref()) =>
            {
                self.push_candidate(wire)
            }
            _ => false,
        }
    }

    pub(super) fn description_room(&self) -> bool {
        self.ready
            .iter()
            .filter(|signal| signal.step != CallStep::Candidate)
            .count()
            < MAX_REMOTE_DESCRIPTIONS
    }

    fn remote_description(&mut self, subject: Subject, mut wire: Wire) {
        self.remote_ice = IceFragments::read(wire.payload.as_deref().unwrap_or_default());
        self.ready
            .retain(|signal| signal.step != CallStep::Candidate);
        if let Some(payload) = wire.payload.take() {
            self.ready.push_back(SignalView {
                step: wire.step,
                payload: Some(payload),
            });
        }
        self.settle_candidates(subject, &wire.round);
    }

    pub(super) fn settle_candidates(&mut self, subject: Subject, round: &str) {
        while let Some((from, wire)) = self.waiting.pop_front() {
            if from == subject
                && wire.round == round
                && self.remote_ice.matches(wire.payload.as_deref())
            {
                self.push_candidate(wire);
            }
        }
    }

    fn push_candidate(&mut self, wire: Wire) -> bool {
        if self
            .ready
            .iter()
            .filter(|signal| signal.step == CallStep::Candidate)
            .count()
            >= MAX_CANDIDATES
        {
            return false;
        }
        self.ready.push_back(wire.view());
        true
    }
}

#[cfg(test)]
#[path = "exchange_tests.rs"]
mod tests;
