//! `flare agent pair` against a disposable cell and a flare-core sponsor
//! (wireframe 5.3; docs/guidelines/agents.md A2, A5; m6-security.md C2).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "agent_pair/fixture.rs"]
mod fixture;
mod support;

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use flare_core::outcome::{Agents, DecidePairing, PairingDecision, PairingDetails, Roles, Scope};
use serde::de::IgnoredAny;
use serde_json::json;
use zeroize::Zeroizing;

use fixture::{Host, Sponsor, cell, command, run};
use support::{Cell, Terminal};

#[tokio::test]
async fn a_terminal_pairs_and_reopens_its_sponsors_chat() {
    let cell = cell();
    let sponsor = Sponsor::start(&cell).await;
    let terminal = Terminal::new(&cell);
    let mut host = Host::start(
        &terminal,
        &[
            "agent",
            "pair",
            "--label",
            "Deploybot",
            "--ai",
            "Claude · Anthropic",
        ],
    );
    let agents = terminal.dir.path().join("agents");
    let dir = agents.join("deploybot");
    let selection = host.event("agent").await;
    assert_eq!(selection["name"], "deploybot");
    assert_eq!(selection["dir"], dir.to_str().unwrap());
    let code = host.event("pairing_code").await;
    assert!(!dir.join("keys").exists());
    let (status, busy) = run(&mut command(
        &terminal,
        &["agent", "pair", "--agent", "deploybot", "--label", "Other"],
    ));
    assert_eq!(status, 1);
    assert_eq!(busy[0]["code"], "busy");

    let id = sponsor.answer(code["code"].as_str().unwrap()).await;
    let words = host.event("check_words").await;
    let PairingDetails::Ready { view } = sponsor.core.pairing_details(&id).await else {
        panic!("the sponsor received no details after matching the code");
    };
    assert_eq!(words["words"], json!(view.check_words));
    assert_eq!(view.label, "Deploybot");
    assert_eq!(view.proven_url, None);
    let ai = view.ai.unwrap();
    assert_eq!(ai.name, "Claude");
    assert_eq!(ai.vendor, "Anthropic");
    let before = now();
    let result = sponsor
        .core
        .decide_pairing(
            &id,
            PairingDecision::Approve(Scope {
                label: view.label,
                ai,
                roles: Roles {
                    read: true,
                    send: true,
                    react: true,
                    ask: true,
                    send_files: false,
                },
                chats: vec![],
                days: 7,
            }),
        )
        .await;
    let DecidePairing::Approved { agent_id, .. } = result else {
        panic!("the sponsor could not approve the pairing");
    };
    let approved = host.event("approved").await;
    assert_eq!(approved["approved_on"], "Jordan");
    assert_eq!(approved["label"], "Deploybot");
    assert_eq!(approved["roles"], json!(["read", "send", "react", "ask"]));
    assert_eq!(approved["chats"], json!([]));
    let joined = host.event("joined").await;
    host.finish(0).await;

    let Agents::List { agents: roster } = sponsor.core.agents().await else {
        panic!("the sponsor could not read the agent roster");
    };
    let [agent] = roster.as_slice() else {
        panic!("expected one sponsored agent");
    };
    assert_eq!(agent.agent_id, agent_id);
    assert!(
        agent.chat_id.is_some(),
        "the sponsor has its side of the room"
    );
    let expires_at = u64::try_from(agent.expires_at).unwrap();
    let week = 7 * 86_400;
    // Core ends the credential a minute short of the week (its clock margin),
    // never later; allow a few seconds for the run itself.
    let margin = 60;
    assert!((before + week - margin - 5..=now() + week).contains(&expires_at));
    assert!(expires_at <= now() + week - margin);
    assert_eq!(approved["until"], utc_day(expires_at));

    let (status, chats) = run(command(&terminal, &["chats"]).env("FLARE_AGENT", "deploybot"));
    assert_eq!(status, 0);
    let [chat] = chats.as_slice() else {
        panic!("expected exactly the sponsor's chat");
    };
    assert_eq!(chat["event"], "chat");
    assert_eq!(chat["kind"], "agent");
    assert_eq!(chat["id"], joined["chat"]);
    let (status, account) = run(&mut command(&terminal, &["whoami", "--agent", "deploybot"]));
    assert_eq!(status, 0);
    assert_eq!(account[0]["state"], "ready");
    assert_eq!(account[0]["name"], "Deploybot");
    let chat_id = chat["id"].as_str().unwrap();
    let (status, _) = run(&mut command(
        &terminal,
        &["read", chat_id, "--agent", "deploybot"],
    ));
    assert_eq!(status, 0);

    let keyfile = dir.join("keys");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(agents.as_path()), 0o700);
        assert_eq!(mode(dir.as_path()), 0o700);
        assert_eq!(mode(keyfile.as_path()), 0o600);
    }
    let bytes = Zeroizing::new(std::fs::read(&keyfile).unwrap());
    let items: BTreeMap<String, IgnoredAny> =
        serde_json::from_slice(&bytes).expect("agent key file is a JSON keychain");
    assert!(
        items.len() == 2 && items.contains_key("agent") && items.contains_key("agent_token"),
        "the keychain must have an agent vault and token, and no person vault"
    );
    assert!(!terminal.dir.path().join("keys").exists());
}

#[tokio::test]
async fn a_wrong_code_gets_no_details() {
    let cell = cell();
    let sponsor = Sponsor::start(&cell).await;
    let terminal = Terminal::new(&cell);
    let mut host = Host::start(
        &terminal,
        &["--agent", "wrong-code", "agent", "pair", "--label", "配對"],
    );
    assert_eq!(host.event("agent").await["name"], "wrong-code");
    let code = host.event("pairing_code").await;
    let (selector, digits) = code["code"].as_str().unwrap().split_once('-').unwrap();
    let changed = (digits.parse::<u16>().unwrap() + 1) % 10_000;
    let id = sponsor.answer(&format!("{selector}-{changed:04}")).await;
    host.event("mismatch").await;
    host.finish(1).await;
    assert!(matches!(
        sponsor.core.pairing_details(&id).await,
        PairingDetails::Waiting
    ));
    assert!(!terminal.dir.path().join("agents/wrong-code/keys").exists());
}

#[test]
fn a_cell_without_agents_refuses_the_pairing_plainly() {
    let cell = Cell::start_with(&[("FLARE_AGENTS", "off")]);
    let terminal = Terminal::new(&cell);
    let (status, lines) = terminal.run(&["agent", "pair", "--label", "Deploybot"]);
    assert_eq!(status, 1);
    assert_eq!(lines.last().unwrap()["code"], "agents_off");
    assert!(!terminal.dir.path().join("agents/deploybot/keys").exists());
}

#[test]
fn an_agent_selector_cannot_escape_its_directory_or_run_person_commands() {
    let cell = cell();
    let terminal = Terminal::new(&cell);
    for name in [
        "../escape",
        "a/b",
        "a\\b",
        "..",
        "A",
        "a--b",
        &"x".repeat(65),
    ] {
        let opt = format!("--agent={name}");
        let (status, failure) = run(&mut command(&terminal, &[&opt, "whoami"]));
        assert_eq!(status, 2);
        assert_eq!(failure[0]["code"], "usage");
    }
    for args in [
        &["agent", "pair", "--label", "配對"][..],
        &["agent", "pair", "--label", "Deploybot", "--ai", "Claude"],
        &[
            "agent",
            "pair",
            "--label",
            "Deploybot",
            "--ai",
            "· Anthropic",
        ],
    ] {
        let (status, failure) = run(&mut command(&terminal, args));
        assert_eq!(status, 2);
        assert_eq!(failure[0]["code"], "usage");
    }
    for args in [
        &["invite"][..],
        &["send", "chat", "text"],
        &["group", "create", "chat", "Jordan"],
        &["listen", "--echo"],
    ] {
        let (status, failure) = run(command(&terminal, args).env("FLARE_AGENT", "deploybot"));
        assert_eq!(status, 2);
        assert_eq!(
            failure[0]["detail"],
            "with --agent, use agent pair, mcp, whoami, chats or read"
        );
    }
    assert!(!terminal.dir.path().join("agents").exists());

    #[cfg(unix)]
    {
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), terminal.dir.path().join("agents")).unwrap();
        let (status, failure) = run(&mut command(&terminal, &["--agent", "deploybot", "whoami"]));
        assert_eq!(status, 1);
        assert_eq!(failure[0]["code"], "agent_dir_exposed");
        assert!(
            std::fs::read_dir(elsewhere.path())
                .unwrap()
                .next()
                .is_none()
        );
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn utc_day(seconds: u64) -> String {
    let mut day = seconds / 86_400;
    let mut year = 1970;
    let leap = |year: u64| {
        year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
    };
    while day >= 365 + u64::from(leap(year)) {
        day -= 365 + u64::from(leap(year));
        year += 1;
    }
    let mut month = 1;
    for days in [
        31,
        28 + u64::from(leap(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ] {
        if day < days {
            break;
        }
        day -= days;
        month += 1;
    }
    format!("{year:04}-{month:02}-{:02}", day + 1)
}
