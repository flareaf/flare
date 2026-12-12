//! The host's pairing transcript (wireframe 5.3): the code, check words,
//! approval and a real sponsor chat, no delivery token (agents.md A2, A5;
//! docs/guidelines/text.md T3).

use std::time::Duration;

use flare_core::outcome::{
    AiLine, ChatKind, ChatState, Chats, Event, PairAnswered, PairApproved, PairOpen,
};
use tokio::time::timeout;

use super::agents_off;
use crate::commands::{failed, rate_limited, unreachable};
use crate::out::Out;
use crate::{Device, Outcome};

// The sponsor's device waits up to 120 seconds for us to come online.
const JOIN_WAIT: Duration = Duration::from_secs(150);

pub async fn pair(device: &mut Device, name: String, label: &str, ai: Option<AiLine>) -> Outcome {
    let print = device.print;
    print.print(&Out::Agent {
        name: name.clone(),
        dir: device.dir.display().to_string(),
    });
    let (code, expires_at) = match device.core.agent_pair_open(label, ai).await {
        PairOpen::Opened { code, expires_at } => (code, expires_at),
        PairOpen::Exists => {
            return Err(Out::error(
                "exists",
                "this directory already holds an account or an agent",
            ));
        }
        PairOpen::InvalidLabel => return Err(Out::error("usage", "the agent label is empty")),
        PairOpen::NoCodeFree => {
            return Err(Out::error(
                "busy",
                "the cell has no pairing code free; try again in a minute",
            ));
        }
        PairOpen::NotOffered => return Err(agents_off()),
        PairOpen::RateLimited => return Err(rate_limited()),
        PairOpen::Unreachable => return Err(unreachable()),
        PairOpen::Failed => return Err(failed("could not open a pairing")),
    };
    print.progress("Making keys on this machine… done");
    print.print(&Out::PairingCode { code, expires_at });
    print.progress("Enter the code in Flare on any of your devices.\nWaiting for the code…");

    let words = match device.core.agent_pair_answered().await {
        PairAnswered::Words { words } => words,
        PairAnswered::Mismatch => return Err(Out::Mismatch),
        PairAnswered::Expired => return Err(Out::Expired),
        PairAnswered::Unreachable => return Err(unreachable()),
        PairAnswered::Failed => return Err(failed("could not confirm the pairing code")),
    };
    print.print(&Out::CheckWords { words });
    print.progress("The same words must show in Flare.\nWaiting for approval…");

    let approval = match device.core.agent_pair_approved().await {
        PairApproved::Approved { approval } => approval,
        PairApproved::Refused => return Err(Out::Refused),
        PairApproved::Expired => return Err(Out::Expired),
        PairApproved::BadReply => {
            return Err(Out::error(
                "bad_reply",
                "could not verify or recover the approval; run flare agent pair again",
            ));
        }
        PairApproved::Unreachable => {
            return Err(Out::error(
                "unreachable",
                "could not reach the cell during approval; run flare agent pair again",
            ));
        }
        PairApproved::Failed => return Err(failed("could not save the approved agent")),
    };
    print.print(&Out::Approved {
        approval: Box::new(approval),
    });
    print.progress("Waiting to join your sponsor's chat…");
    let core = device.core.clone();
    let chat = tokio::select! {
        result = timeout(JOIN_WAIT, sponsor_chat(device)) => result.ok().flatten(),
        () = core.run() => None,
    };
    let Some(chat) = chat else {
        if !print.json {
            print.progress(&format!(
                "Run flare mcp --agent {name} to finish joining your sponsor's chat."
            ));
        }
        return Err(Out::error(
            "not_joined",
            "approved, but the sponsor's chat did not arrive",
        ));
    };
    print.print(&Out::Joined { chat, name });
    Ok(())
}

async fn sponsor_chat(device: &mut Device) -> Option<String> {
    // The listener was attached when Core was made. Inspect the mounted
    // snapshot first, and refresh it on every queued change to the list.
    loop {
        if let Chats::Ok { chats } = device.core.chats().await
            && let Some(chat) = chats
                .into_iter()
                .find(|chat| chat.kind == ChatKind::Agent && chat.state == ChatState::Active)
        {
            return Some(chat.id);
        }
        loop {
            if matches!(device.events.recv().await?, Event::ChatsChanged) {
                break;
            }
        }
    }
}
