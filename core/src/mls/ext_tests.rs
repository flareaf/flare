//! MLS group-context and permission fixtures (docs/guidelines/envelopes.md
//! E1, E4; wireframes 4.4 and 11.2).

#![allow(clippy::unwrap_used)]

use super::*;
use serde_json::json;

fn wire_state() -> serde_json::Value {
    json!({
        "name": "A group", "photo": null, "agents": "ask_first", "sensitive": false,
        "admins": [b64url(&[1; 32])], "add_members": "everyone", "link_asks_admins": true,
        "change_settings": "admins", "send_messages": "everyone", "posting_agents": [],
        "agents_answer_people_only": true
    })
}

#[test]
fn a_small_group_starts_open_a_large_one_with_admins() {
    for (people, who) in [(12, Who::Everyone), (13, Who::Admins)] {
        let state = GroupState::new("A group", &[1; 32], people);
        assert_eq!(
            [
                state.add_members,
                state.change_settings,
                state.send_messages
            ],
            [who; 3]
        );
        assert_eq!(state.admins, [b64url(&[1; 32])]);
        assert_eq!(state.agents, AgentPolicy::AskFirst);
    }
}

#[test]
fn state_round_trips_the_wire_names() {
    let value = wire_state();
    let state: GroupState = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(state).unwrap(), value);
}

#[test]
fn an_unknown_field_is_kept_out() {
    let mut value = wire_state();
    value["future_field"] = json!(true);
    let state: GroupState = serde_json::from_value(value).unwrap();
    // Keep optional photo backwards compatible, too.
    assert!(state.photo.is_none());
    assert_eq!(serde_json::to_value(state).unwrap(), wire_state());
}

#[test]
fn required_or_malformed_refs_are_not_legacy() {
    let only_capabilities =
        Extensions::single(Extension::RequiredCapabilities(required())).unwrap();
    assert!(matches!(read(&only_capabilities), Err(MlsError::Policy)));
    let mut malformed = extensions(None, &LeafRefs::default()).unwrap();
    malformed
        .add_or_replace(Extension::Unknown(
            LEAF_REFS,
            UnknownExtension(b"null".to_vec()),
        ))
        .unwrap();
    assert!(matches!(read(&malformed), Err(MlsError::Policy)));
    assert!(read(&Extensions::empty()).unwrap().is_none());
}

#[test]
fn an_invalid_photo_in_an_authenticated_context_is_refused() {
    let mut value = wire_state();
    value["photo"] = json!("+/8=");
    let refs = LeafRefs::default();
    let mut context = extensions(None, &refs).unwrap();
    context.add(encode(GROUP_STATE, &value).unwrap()).unwrap();
    assert!(matches!(read(&context), Err(MlsError::Policy)));
}

/// A Welcome from a client that still builds rejoin rooms, to a stored
/// 1.0.x package: both leaves advertise 0xF1A6, and the context requires it
/// only for a room. Everything else about the group is valid.
fn welcome_from_a_shipped_client(room: bool) -> Result<Option<GroupState>, MlsError> {
    use crate::mls::{Mls, SUITE, capabilities, tests::key};
    use openmls::prelude::tls_codec::Serialize as _;
    let retired = ExtensionType::Unknown(0xF1A6);
    let mut advertised = capabilities().extensions().to_vec();
    advertised.push(retired);
    let leaf = Capabilities::new(
        None,
        Some(&[SUITE]),
        Some(&advertised),
        None,
        Some(&[CredentialType::Basic]),
    );
    let host = Mls::new(&key(1), &key(2), vec![]).unwrap();
    let joiner = Mls::new(&key(3), &key(4), vec![]).unwrap();
    let mut refs = LeafRefs::default();
    for (mls, at) in [(&host, "host@cell.test"), (&joiner, "joiner@cell.test")] {
        let leaf_key = b64url(mls.credential.signature_key.as_slice());
        refs.0.insert(leaf_key, at.to_owned());
    }
    let state = GroupState::new("Room", &host.identity, 2);
    let mut context = extensions(Some(&state), &refs).unwrap();
    if room {
        let required = [REQUIRED[0], REQUIRED[1], retired];
        context
            .add_or_replace(Extension::RequiredCapabilities(
                RequiredCapabilitiesExtension::new(&required, &[], &[CredentialType::Basic]),
            ))
            .unwrap();
    }
    let config = MlsGroupCreateConfig::builder()
        .ciphersuite(SUITE)
        .capabilities(leaf.clone())
        .with_group_context_extensions(context)
        .wire_format_policy(PURE_CIPHERTEXT_WIRE_FORMAT_POLICY)
        .use_ratchet_tree_extension(true)
        .build();
    let mut group = MlsGroup::new(
        host.provider(),
        &host.signer,
        &config,
        host.credential.clone(),
    )
    .unwrap();
    let package = KeyPackage::builder()
        .leaf_node_capabilities(leaf)
        .build(
            SUITE,
            joiner.provider(),
            &joiner.signer,
            joiner.credential.clone(),
        )
        .unwrap();
    let (_, welcome, _) = group
        .add_members(
            host.provider(),
            &host.signer,
            &[package.key_package().clone()],
        )
        .unwrap();
    let (_, _, state) = joiner.join(&welcome.tls_serialize_detached().unwrap(), None)?;
    Ok(state)
}

#[test]
fn a_context_requiring_the_retired_rejoin_capability_is_refused() {
    let joined = welcome_from_a_shipped_client(false).unwrap().unwrap();
    assert_eq!(joined.name, "Room");
    assert!(matches!(
        welcome_from_a_shipped_client(true),
        Err(MlsError::Policy)
    ));
}
