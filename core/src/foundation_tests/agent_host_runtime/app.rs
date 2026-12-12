//! Independent app proof during real CPace and renewal (docs/guidelines/agents.md A3, A5).

use super::*;
use crate::net::app_metadata;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn metadata(names: [&'static str; 2]) -> (String, String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let id = format!("{base}/client.json");
    let redirect = format!("{base}/callback");
    let (document, callback) = (id.clone(), redirect.clone());
    let serve = tokio::spawn(async move {
        for name in names {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            let body =
                json!({"client_id": document, "client_name": name, "redirect_uris": [callback]});
            let reply = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{body}");
            socket.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    (id, redirect, serve)
}

#[tokio::test]
async fn app_pairing_uses_the_independently_proved_line_and_preserves_it_on_renewal() {
    let cell = Cell::start().await;
    let sponsor = Registered::original(&cell, "Ana", false).await;
    for sponsor_name in ["Verified app", "Changed since sign-in"] {
        let (id, redirect, serve) = metadata(["Verified app", sponsor_name]).await;
        let client = app_metadata::verify(&id, Some(&redirect), true)
            .await
            .unwrap();
        let disk = Device::new(&cell.addr);
        let (host, _) = disk.open();
        let PairOpen::Opened { code, .. } = host.agent_pair_open_app(&client).await else {
            panic!("open verified app pairing");
        };
        let FindPairing::Found { pairing_id } = sponsor.core.find_pairing(&code).await else {
            panic!("find host pairing");
        };
        assert_eq!(
            sponsor.core.answer_pairing(&pairing_id).await,
            AnswerPairing::Answered
        );
        let PairAnswered::Words { words } = host.agent_pair_answered().await else {
            panic!("confirm host details");
        };
        let PairingDetails::Ready { view } = sponsor.core.pairing_details(&pairing_id).await else {
            panic!("open verified sponsor details");
        };
        serve.await.unwrap();
        assert_eq!(view.check_words, words.each_ref().map(String::as_str));
        assert_eq!(view.proven_url.as_deref(), Some(id.as_str()));
        assert_eq!(
            view.ai.unwrap(),
            AiLine {
                name: sponsor_name.into(),
                vendor: "127.0.0.1".into()
            }
        );
        let decision = PairingDecision::Approve(Scope {
            label: view.label,
            ai: AiLine {
                name: "Unverified replacement".into(),
                vendor: "Somebody else".into(),
            },
            roles: Roles {
                read: true,
                ..Roles::default()
            },
            chats: Vec::new(),
            days: 1,
        });
        let DecidePairing::Approved { agent_id, .. } =
            sponsor.core.decide_pairing(&pairing_id, decision).await
        else {
            panic!("approve the verified subject");
        };
        let result = host.agent_pair_approved().await;
        if sponsor_name != client.name() {
            assert!(matches!(result, PairApproved::BadReply));
            continue;
        }
        assert!(matches!(result, PairApproved::Approved { .. }));
        let worker = Run::start(&sponsor.core);
        host.drain().await.unwrap();
        eventually("exact sponsor room", || {
            active_group(&sponsor.core, &agent_id)
        })
        .await;
        drop(worker);
        host.drain().await.unwrap();
        let RenewAgent::Renewed { expires_at } = sponsor.core.renew_agent(&agent_id, 7).await
        else {
            panic!("renew the verified app");
        };
        sponsor.core.flush().await.unwrap();
        host.drain().await.unwrap();
        host.with_session(|session| {
            let host = session.agent.as_ref().unwrap();
            assert_eq!(host.card.ai, client.ai_line());
            assert_eq!(host.card.expires_at, u64::try_from(expires_at).unwrap());
            Ok(())
        })
        .await
        .unwrap();
        let Agents::List { agents } = sponsor.core.agents().await else {
            panic!("list signed app disclosures");
        };
        let summary = agents
            .iter()
            .find(|agent| agent.agent_id == agent_id)
            .unwrap();
        assert_eq!(summary.proven_url.as_deref(), Some(id.as_str()));
    }
}
