//! Observe the exact agent renewal on the real encrypted sponsor channel
//! (docs/guidelines/agents.md A3; docs/guidelines/envelopes.md E4).

use openmls::prelude::MlsGroup;

use super::{ClaimedHost, Registered};
use crate::agent_card;
use crate::codec::unb64url;
use crate::content::{Body, Envelope};
use crate::credential::{self, Kind};
use crate::mls::Processed;
use crate::net::mailbox;

pub(super) async fn assert_renewal(
    host: &ClaimedHost,
    group: &mut MlsGroup,
    group_id: &str,
    laptop: &Registered,
    expires: u64,
) {
    let mut renewals = 0;
    for item in host.mailbox().await {
        if item.kind != mailbox::Kind::Message || item.group_id.as_deref() != Some(group_id) {
            continue;
        }
        let Processed::Application {
            bytes,
            sender,
            subject_key,
            kind,
            ..
        } = host.mls.process(group, &item.bytes).unwrap()
        else {
            panic!("the host could not authenticate a sponsor direct message");
        };
        let Body::AgentRenewal { credential, card } = Envelope::from_bytes(&bytes).unwrap().body
        else {
            continue;
        };
        assert_eq!(
            (sender, subject_key, kind),
            (laptop.identity, laptop.subject, Kind::Device)
        );
        let envelope = credential::verify(&unb64url(&credential).unwrap()).unwrap();
        assert_eq!(
            (
                envelope.kind,
                envelope.identity_key,
                envelope.subject_key,
                envelope.not_after
            ),
            (Kind::Agent, laptop.identity, host.key, Some(expires))
        );
        let mut expected = agent_card::verify(&host.card).unwrap();
        expected.expires_at = expires;
        assert_eq!(
            agent_card::verify(&unb64url(&card).unwrap()).unwrap(),
            expected
        );
        renewals += 1;
    }
    assert_eq!(
        renewals, 1,
        "the host received exactly one renewed credential"
    );
}
