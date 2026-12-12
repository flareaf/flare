//! A real paired host can only ask its exact sponsor to approve a send
//! (ARCHITECTURE.md §6; docs/guidelines/envelopes.md E4; roadmap task 26).

use super::{choices, delivery, heard, held, items, post, sibling_chat, view};
use crate::clock::{rfc3339, unix_seconds};
use crate::codec::b64url;
use crate::content::{AppReport, AppStatus, Body};
use crate::foundation_tests::agent_conversation::{named, paired_with_roles};
use crate::foundation_tests::agent_pairing::{active_group, join_direct};
use crate::foundation_tests::fixture::verified_peer;
use crate::foundation_tests::{Cell, Registered, Run, own_group};
use crate::member_id;
use crate::net::mailbox;
use crate::outcome::{
    AddAgent, AgentChatSetting, AgentConsentOutcome, Agents, AnswerAsk, Audience, ChatAgents,
    GroupChange, GroupSettings, HeldContent, NeedsYouItem, Roles, SetAgentSetting, Verdict, Who,
    WithoutAsking,
};
use crate::store::agent_activity;
use crate::support::eventually;

#[tokio::test]
async fn held_verdicts_are_private_and_a_policy_refusal_restores_an_unshared_answer() {
    let cell = Cell::start().await;
    let sponsor = Registered::original(&cell, "Ana", false).await;
    let sibling = Registered::sibling(&cell, &sponsor).await;
    own_group::admit(&sponsor.core, &sibling.core).await;
    let peer = Registered::original(&cell, "Ben", false).await;
    let peer_id = verified_peer(&sponsor, &peer).await;
    let chat = named(&sponsor.core, &peer_id, "Release crew").await;
    let shared = delivery(&sponsor.core, &chat).await;
    let outside = named(&sponsor.core, &peer_id, "Unscoped room").await;
    let outside_delivery = delivery(&sponsor.core, &outside).await;
    peer.core.drain().await.unwrap();
    let peer_chat = peer.chat(&shared).await;
    let host = paired_with_roles(
        &cell,
        &sponsor.core,
        vec![chat.clone()],
        Roles {
            read: true,
            send: true,
            ask: true,
            ..Roles::default()
        },
    )
    .await;
    let worker = Run::start(&sponsor.core);
    let private = eventually("the sponsor's host room is admitted", || {
        active_group(&sponsor.core, &host.id)
    })
    .await;
    drop(worker);
    let mut host_private = join_direct(&host, &private).await;
    let sponsor_private = sponsor.chat(&private).await;
    sibling.core.drain().await.unwrap();
    sibling.chat(&private).await;
    let scoped_target = b64url(sponsor.group(&shared).await.group_id().as_slice());
    let outside_target = b64url(sponsor.group(&outside_delivery).await.group_id().as_slice());

    assert_eq!(
        sponsor
            .core
            .set_agent_setting(
                &host.id,
                &outside,
                AgentChatSetting {
                    send_without_asking: false,
                    without_asking_until: None,
                    mentions_only: true,
                }
            )
            .await,
        SetAgentSetting::NotInCard
    );
    assert_eq!(
        sponsor
            .core
            .set_agent_setting(
                &host.id,
                &chat,
                AgentChatSetting {
                    send_without_asking: false,
                    without_asking_until: None,
                    mentions_only: true,
                }
            )
            .await,
        SetAgentSetting::Sent
    );
    sponsor.core.flush().await.unwrap();
    let mut before = 0;
    let settings = heard(&host, &private, &mut host_private, &mut before).await;
    assert!(settings.iter().any(|body| matches!(
        body,
        Body::AgentSetting {
            mentions_only: true,
            ..
        }
    )));

    post(
        &host,
        &private,
        &mut host_private,
        held("out-of-scope", &outside_target),
    )
    .await;
    let held_id = "host-proposed-42";
    post(
        &host,
        &private,
        &mut host_private,
        held(held_id, &scoped_target),
    )
    .await;
    let private_ask = post(
        &host,
        &private,
        &mut host_private,
        Body::Ask {
            question: "Release now?".into(),
            options: choices(),
        },
    )
    .await;
    post(
        &host,
        &private,
        &mut host_private,
        Body::AgentStatus {
            working: true,
            app: AppReport::Connected(AppStatus {
                client: "  Team\u{200B} App ".into(),
                last_used: "2000-01-01T00:00:00Z".into(),
            }),
        },
    )
    .await;
    sponsor.core.drain().await.unwrap();
    sibling.core.drain().await.unwrap();
    let listed = items(&sponsor.core).await;
    let [
        NeedsYouItem::HeldSend {
            send_id,
            chat_id,
            content,
            ..
        },
        NeedsYouItem::Ask {
            ask_id,
            from_agent: true,
            ..
        },
    ] = listed.as_slice()
    else {
        panic!("exactly one valid held message and the agent's separate question: {listed:?}");
    };
    assert_eq!(chat_id, &chat);
    assert_ne!(send_id, held_id);
    assert_eq!(ask_id, &private_ask);
    assert_eq!(
        content,
        &HeldContent::Text {
            body: "Ready 🌱 HTTPS://example.org".into(),
            chars: 27,
            links: 1
        }
    );
    assert_eq!(
        view(&sponsor.core, &sponsor_private, &private_ask)
            .await
            .audience,
        Audience::You
    );
    assert!(
        items(&sibling.core)
            .await
            .iter()
            .any(|item| matches!(item, NeedsYouItem::HeldSend { .. }))
    );
    assert!(items(&peer.core).await.is_empty());
    assert!(
        matches!(sponsor.core.chat_agents(&sponsor_private).await, ChatAgents::List {agents} if agents[0].working)
    );
    assert!(
        matches!(sponsor.core.agents().await, Agents::List {agents} if agents.iter().all(|a| a.app.is_none()))
    );

    super::notifications::refused_held(&sponsor.core, &chat, &outside, send_id).await;

    let started = unix_seconds();
    assert_eq!(
        sponsor
            .core
            .approve_send(send_id, WithoutAsking::OneHour)
            .await,
        Verdict::Sent
    );
    assert_eq!(sponsor.core.decline_send(send_id).await, Verdict::Gone);
    sponsor.core.flush().await.unwrap();
    sibling.core.drain().await.unwrap();
    assert!(
        !items(&sibling.core)
            .await
            .iter()
            .any(|item| matches!(item, NeedsYouItem::HeldSend { .. }))
    );
    let wire = heard(&host, &private, &mut host_private, &mut before).await;
    assert!(
        wire.iter().any(
            |body| matches!(body, Body::SendVerdict {send_id, send:true} if send_id == held_id)
        )
    );
    assert!(wire.iter().any(|body| matches!(body, Body::AgentSetting {conversation, send_without_asking:true, mentions_only:true,
        without_asking_until:Some(until)} if conversation == &scoped_target &&
        rfc3339(until).is_some_and(|at| (started + 3600..=unix_seconds() + 3600).contains(&at)))));
    assert!(
        sibling
            .core
            .with_session(|s| Ok(agent_activity::setting_get(
                s.store.conn(),
                &host.key,
                &sibling_chat(s, &shared)?
            )?
            .is_some_and(|(s, _)| s.mentions_only && s.send_without_asking)))
            .await
            .unwrap()
    );

    for (host_id, choice) in [
        ("just-once", Some(WithoutAsking::NotYet)),
        ("allow-next-time", Some(WithoutAsking::FromNowOn)),
        ("don't-send", None),
    ] {
        post(
            &host,
            &private,
            &mut host_private,
            held(host_id, &scoped_target),
        )
        .await;
        sponsor.core.drain().await.unwrap();
        let NeedsYouItem::HeldSend { send_id, .. } = &items(&sponsor.core).await[0] else {
            panic!("the reconsidered send must be shown before the question");
        };
        let verdict = match choice {
            Some(WithoutAsking::FromNowOn) => {
                sponsor
                    .core
                    .approve_send(send_id, WithoutAsking::FromNowOn)
                    .await
            }
            _ => {
                sponsor
                    .core
                    .decide_notification_send(&chat, send_id, choice.is_some(), || true)
                    .await
            }
        };
        assert_eq!(verdict, Verdict::Sent);
        sponsor.core.flush().await.unwrap();
        let mut expected = vec![Body::SendVerdict {
            send_id: host_id.into(),
            send: choice.is_some(),
        }];
        if choice == Some(WithoutAsking::FromNowOn) {
            expected.push(Body::AgentSetting {
                conversation: scoped_target.clone(),
                send_without_asking: true,
                without_asking_until: None,
                mentions_only: true,
            });
        }
        assert_eq!(
            heard(&host, &private, &mut host_private, &mut before).await,
            expected
        );
    }

    // The signed own claims used during sponsor admission can spend tickets
    // for the agent too. A real host refills; exercise that before the next Add.
    host.publish().await;
    assert_eq!(
        sponsor.core.add_agent(&chat, &host.id).await,
        AddAgent::Queued
    );
    sponsor.core.flush().await.unwrap();
    peer.core.drain().await.unwrap();
    let welcome = host
        .mailbox()
        .await
        .into_iter()
        .find(|item| {
            item.kind == mailbox::Kind::Welcome && item.group_id.as_deref() == Some(&shared)
        })
        .unwrap();
    let (mut host_shared, _, _) = host.mls.join(&welcome.bytes, None).unwrap();
    // A valid agent is still not allowed to plant a sponsor prompt outside its private room.
    post(
        &host,
        &shared,
        &mut host_shared,
        held("in-the-group", &scoped_target),
    )
    .await;
    post(
        &host,
        &shared,
        &mut host_shared,
        Body::AgentStatus {
            working: true,
            app: AppReport::Connected(AppStatus {
                client: "Not from the private room".into(),
                last_used: "2001-01-01T00:00:00Z".into(),
            }),
        },
    )
    .await;
    let shared_ask = post(
        &host,
        &shared,
        &mut host_shared,
        Body::Ask {
            question: "Reuse the cache?".into(),
            options: choices(),
        },
    )
    .await;
    sponsor.core.drain().await.unwrap();
    peer.core.drain().await.unwrap();
    assert!(
        matches!(peer.core.chat_agents(&peer_chat).await, ChatAgents::List {agents}
        if agents[0].working && agents[0].setting.is_none())
    );
    assert!(matches!(sponsor.core.agents().await, Agents::List {agents}
        if agents[0].app.is_none()));
    assert!(
        !items(&sponsor.core)
            .await
            .iter()
            .any(|item| matches!(item, NeedsYouItem::HeldSend { .. }))
    );
    assert_eq!(
        view(&peer.core, &peer_chat, &shared_ask).await.audience,
        Audience::Group
    );
    assert_eq!(
        peer.core.answer_ask(&peer_chat, &shared_ask, 1).await,
        AnswerAsk::Sent
    );
    peer.core.flush().await.unwrap();
    sponsor.core.drain().await.unwrap();
    assert!(
        view(&sponsor.core, &chat, &shared_ask)
            .await
            .answers
            .is_empty()
    );
    assert_eq!(
        view(&peer.core, &peer_chat, &shared_ask).await.mine,
        Some(1)
    );
    assert_eq!(
        sponsor
            .core
            .set_group_settings(
                &chat,
                GroupSettings {
                    send_messages: Some(Who::Admins),
                    ..GroupSettings::default()
                }
            )
            .await,
        GroupChange::Done
    );
    sponsor.core.flush().await.unwrap();
    peer.core.drain().await.unwrap();
    assert_eq!(
        peer.core
            .agent_consent(&peer_chat, &member_id(&host.key), true)
            .await,
        AgentConsentOutcome::Sent
    );
    peer.core.flush().await.unwrap();
    sponsor.core.drain().await.unwrap();
    assert_eq!(view(&peer.core, &peer_chat, &shared_ask).await.mine, None);
    assert!(
        view(&sponsor.core, &chat, &shared_ask)
            .await
            .answers
            .is_empty()
    );
}
