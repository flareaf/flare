//! In-memory call and offer generations (envelopes.md E1, E4; app.md F2–F4).

mod exchange;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use super::turn::Relay;
use super::wire::{IceFragments, Subject, Wire, reason_frame};
use crate::codec::{b64url, random};
use crate::content::CallStep;
use crate::outcome::{
    CallDirection as Direction, CallStateView as State, CallView, EndReason, Event, SignalView,
};
use crate::session::Net;

const KEPT: Duration = Duration::from_secs(60);
const MAX_CALLS: usize = 16;
const MAX_CANDIDATES: usize = 32;
const MAX_REMOTE_DESCRIPTIONS: usize = 4;

#[derive(Default)]
pub(crate) struct Calls(pub(super) Mutex<Book>, pub(super) super::timers::Clock);

#[derive(Default)]
pub(super) struct Book {
    pub calls: HashMap<String, Call>,
    pub busy: VecDeque<Refusal>,
}

pub(super) struct Refusal {
    pub chat: String,
    pub wire: Wire,
    pub net: Weak<Net>,
}

impl Book {
    pub fn prune(&mut self) {
        self.calls
            .retain(|_, c| c.ended.is_none_or(|(_, at)| at.elapsed() < KEPT));
        self.busy.retain(|entry| entry.net.strong_count() != 0);
    }

    pub fn insert(&mut self, id: String, call: Call) {
        if self.calls.len() >= MAX_CALLS {
            let oldest = self
                .calls
                .iter()
                .filter_map(|(id, call)| call.ended.map(|(_, at)| (id, at)))
                .min_by_key(|(_, at)| *at)
                .map(|(id, _)| id.clone());
            if let Some(oldest) = oldest {
                self.calls.remove(&oldest);
            }
        }
        self.calls.insert(id, call);
    }

    pub fn active(&mut self) -> Option<(&String, &mut Call)> {
        self.calls.iter_mut().find(|(_, call)| call.live())
    }

    pub fn refuse(&mut self, refusal: Refusal) {
        if self.busy.len() == MAX_CALLS {
            self.busy.pop_front();
        }
        self.busy.push_back(refusal);
    }
}

pub(super) struct Call {
    pub chat: String,
    pub net: Weak<Net>,
    pub peer: Option<Subject>,
    pub direction: Direction,
    pub video: bool,
    pub state: State,
    pub ringing_offer: Option<String>,
    pub minting: bool,
    pub relay: Option<Relay>,
    pub ice_rev: u32,
    pub deadline: u64,
    pub timebox: Option<watch::Sender<()>>,
    pub stop: Option<watch::Sender<()>>,
    ended: Option<(EndReason, Instant)>,
    pub connected_at: Option<u64>,
    local_offer: Option<String>,
    remote_offer: Option<String>,
    established: Option<String>,
    local_ice: IceFragments,
    remote_ice: IceFragments,
    sent_candidates: usize,
    waiting: VecDeque<(Subject, Wire)>,
    ready: VecDeque<SignalView>,
    terminal: Option<(String, Option<Subject>)>,
}

impl Call {
    pub fn outgoing(chat: String, net: &Arc<Net>, video: bool) -> Self {
        Self {
            chat,
            net: Arc::downgrade(net),
            peer: None,
            direction: Direction::Out,
            video,
            state: State::RingingOut,
            ringing_offer: None,
            minting: false,
            relay: None,
            ice_rev: 0,
            stop: Some(watch::channel(()).0),
            deadline: 0,
            timebox: None,
            ended: None,
            connected_at: None,
            local_offer: None,
            remote_offer: None,
            established: None,
            local_ice: IceFragments::default(),
            remote_ice: IceFragments::default(),
            sent_candidates: 0,
            waiting: VecDeque::new(),
            ready: VecDeque::new(),
            terminal: None,
        }
    }

    pub fn incoming(
        chat: String,
        net: &Arc<Net>,
        subject: Subject,
        round: String,
        offer: String,
        video: bool,
    ) -> Self {
        let mut call = Self::outgoing(chat, net, video);
        call.direction = Direction::In;
        call.state = State::RingingIn;
        call.peer = Some(subject);
        call.remote_offer = Some(round);
        call.remote_ice = IceFragments::read(&offer);
        call.ringing_offer = Some(offer);
        call
    }

    pub fn live(&self) -> bool {
        self.ended.is_none()
    }

    pub fn own_net(&self, net: &Net) -> bool {
        std::ptr::eq(self.net.as_ptr(), net)
    }

    pub fn published(&self) -> bool {
        self.local_offer.is_some()
    }

    pub fn end(&mut self, reason: EndReason, terminal: Option<Wire>) {
        self.ended = Some((reason, Instant::now()));
        self.state = State::Ended;
        self.minting = false;
        self.relay = None;
        self.stop = None;
        self.ringing_offer = None;
        self.local_offer = None;
        self.remote_offer = None;
        self.established = None;
        self.local_ice = IceFragments::default();
        self.timebox = None;
        self.remote_ice = IceFragments::default();
        self.ready.clear();
        self.waiting.clear();
        self.terminal = terminal.map(|wire| (wire.round, wire.target));
    }

    pub fn mark_connected(&mut self, now: u64) -> bool {
        if self.state != State::Connecting || self.established.is_none() || now >= self.deadline {
            return false;
        }
        self.state = State::Active;
        self.connected_at = Some(now);
        self.timebox = None;
        true
    }

    pub fn view(&mut self, id: &str) -> (CallView, Vec<SignalView>) {
        let call = CallView {
            call_id: id.to_owned(),
            chat_id: self.chat.clone(),
            direction: self.direction,
            video: self.video,
            state: self.state,
            reason: self.ended.map(|(reason, _)| reason),
            connected_at: self.connected_at,
            ice_rev: self.ice_rev,
            ice_servers: self
                .relay
                .as_ref()
                .filter(|relay| !relay.expired())
                .map(|relay| relay.servers.clone())
                .unwrap_or_default(),
        };
        (call, self.ready.drain(..).collect())
    }

    pub fn prepare(&self, id: &str, step: CallStep, payload: Option<String>) -> Option<Wire> {
        if !self.live() || self.relay.is_none() {
            return None;
        }
        let round = match step {
            CallStep::Offer
                if self.direction == Direction::Out
                    && self.state == State::RingingOut
                    && self.local_offer.is_none() =>
            {
                id.to_owned()
            }
            CallStep::Offer
                if self.established.is_some()
                    && self.local_offer.is_none()
                    && self.remote_offer.is_none()
                    && self.description_room() =>
            {
                b64url(&random::<16>())
            }
            CallStep::Answer if self.state != State::RingingIn => self.remote_offer.clone()?,
            CallStep::Candidate
                if self.sent_candidates < MAX_CANDIDATES
                    && self.local_ice.matches(payload.as_deref()) =>
            {
                self.local_offer
                    .as_ref()
                    .or(self.established.as_ref())?
                    .clone()
            }
            _ => return None,
        };
        Some(Wire {
            id: id.to_owned(),
            round,
            target: self.peer,
            step,
            payload,
        })
    }

    pub fn sent(&mut self, wire: &Wire) {
        let sdp = wire.payload.as_deref().unwrap_or_default();
        match wire.step {
            CallStep::Offer => {
                self.local_offer = Some(wire.round.clone());
                self.local_ice = IceFragments::read(sdp);
                self.sent_candidates = 0;
                self.waiting.clear();
            }
            CallStep::Answer => {
                self.remote_offer = None;
                self.established = Some(wire.round.clone());
                self.local_ice = IceFragments::read(sdp);
                self.sent_candidates = 0;
                self.ringing_offer = None;
                if let Some(peer) = self.peer {
                    self.settle_candidates(peer, &wire.round);
                }
            }
            CallStep::Candidate => self.sent_candidates += 1,
            CallStep::Hangup => (),
        }
    }

    pub fn hangup(&self, id: &str, reason: EndReason) -> Option<Wire> {
        if reason == EndReason::AnsweredElsewhere {
            return None;
        }
        let round = self
            .local_offer
            .as_ref()
            .or(self.remote_offer.as_ref())
            .or(self.established.as_ref())?
            .clone();
        Some(Wire {
            id: id.to_owned(),
            round,
            target: self.peer,
            step: CallStep::Hangup,
            payload: Some(reason_frame(reason).to_owned()),
        })
    }

    pub fn permits(&self, wire: &Wire) -> bool {
        if !self.live() {
            return wire.step == CallStep::Hangup
                && self
                    .terminal
                    .as_ref()
                    .is_some_and(|(round, target)| *round == wire.round && *target == wire.target);
        }
        if wire.selection() {
            return self.peer == wire.target;
        }
        self.local_offer.as_ref().or(self.established.as_ref()) == Some(&wire.round)
            && (wire.target.is_none() || wire.target == self.peer)
    }
}

pub(super) fn changed(id: &str) -> Event {
    Event::CallChanged {
        call_id: id.to_owned(),
    }
}
