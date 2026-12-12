//! Human-readable timeline events (ARCHITECTURE.md C4; docs/guidelines/text.md T3).

use flare_core::outcome::{Sender, SystemLine};

fn sender_name(sender: &Sender) -> &str {
    sender.name.as_deref().unwrap_or("someone")
}

fn actor(by: &Option<Sender>) -> &str {
    by.as_ref().map_or("you", sender_name)
}

fn member_names(members: &[Sender]) -> String {
    members
        .iter()
        .map(sender_name)
        .collect::<Vec<_>>()
        .join(", ")
}

pub(super) fn system_text(line: &SystemLine) -> String {
    match line {
        SystemLine::Removed => "removed from this chat".into(),
        SystemLine::Reset => "some messages were lost".into(),
        SystemLine::Rejoined => "joined again".into(),
        SystemLine::DeviceJoined { member, .. } => match member {
            Some(member) => format!("{}'s new device joined", sender_name(member)),
            None => "your new device joined".into(),
        },
        SystemLine::GroupCreated { by, name } => format!("{} created {name}", actor(by)),
        SystemLine::MemberAdded { by, members } => {
            format!("{} added {}", actor(by), member_names(members))
        }
        SystemLine::MemberRemoved { by, members } => {
            format!("{} removed {}", actor(by), member_names(members))
        }
        SystemLine::MemberLeft { member } => format!("{} left the group", sender_name(member)),
        SystemLine::GroupRenamed { by, name } => {
            format!("{} renamed the group to {name}", actor(by))
        }
        SystemLine::SettingsChanged { by } => format!("{} changed group settings", actor(by)),
        SystemLine::TimerSet {
            by,
            seconds: Some(seconds),
        } => {
            format!(
                "{} set disappearing messages to {seconds} seconds",
                actor(by)
            )
        }
        SystemLine::TimerSet { by, seconds: None } => {
            format!("{} turned off disappearing messages", actor(by))
        }
        SystemLine::AgentProposed { by, agent, .. } => {
            format!("{} asked to add agent {}", actor(by), sender_name(agent))
        }
        SystemLine::AgentAdded { by, agent, .. } => {
            format!("{} added agent {}", actor(by), sender_name(agent))
        }
        SystemLine::AgentRemoved { by, agent } => {
            format!("{} removed agent {}", actor(by), sender_name(agent))
        }
        SystemLine::AgentsForbidden { by, removed } => {
            format!(
                "{} turned off agents and removed {}",
                actor(by),
                member_names(removed)
            )
        }
        SystemLine::EngagementOpener { agent, text } => {
            format!("{} · {}: {}", text.title, sender_name(agent), text.opener)
        }
        SystemLine::EngagementClosed { agents } if agents.is_empty() => {
            "this conversation closed".into()
        }
        SystemLine::EngagementClosed { agents } => {
            format!("this conversation closed; {} left", member_names(agents))
        }
        SystemLine::ChangeNotAllowed { .. } => "the group change is no longer allowed".into(),
        SystemLine::Refused { code, .. } if code == "group_full" => "the group is full".into(),
        SystemLine::Refused { .. } => "the cell refused the group change".into(),
        SystemLine::CallMissed { video: true } => "missed video call".into(),
        SystemLine::CallMissed { video: false } => "missed call".into(),
        SystemLine::CallNoAnswer { .. } => "no answer".into(),
        SystemLine::CallDeclined { by_me: true } => "declined".into(),
        SystemLine::CallDeclined { by_me: false } => "call declined".into(),
        SystemLine::CallEnded { video, seconds } => {
            let call = if *video { "video call" } else { "call" };
            let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
            if hours == 0 {
                format!("{call} · {minutes}:{seconds:02}")
            } else {
                format!("{call} · {hours}:{minutes:02}:{seconds:02}")
            }
        }
        SystemLine::CallFailed => "call failed".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::Out;
    use super::SystemLine;

    #[test]
    fn call_history_does_not_wrap_minutes_at_one_hour() {
        let ended = |seconds| Out::System {
            chat: String::new(),
            line: Box::new(SystemLine::CallEnded {
                video: true,
                seconds,
            }),
        };
        assert_eq!(ended(3599).plain(), "-- video call · 59:59 --");
        assert_eq!(ended(3600).plain(), "-- video call · 1:00:00 --");
    }
}
