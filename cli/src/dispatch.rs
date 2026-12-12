//! What a device command may do to its directory, checked before the device
//! opens and again once its lock is held, then the command itself. In a
//! mirror's directory every command that sends a message or a reaction or
//! marks a chat read is refused, and `mirror run` runs only there; device
//! administration and the history traffic core sends still run
//! (docs/guidelines/mirror.md M2). `link` and `mirror run` refuse a
//! directory others can reach before opening it (M4), and flare makes a
//! new one owner-only (docs/guidelines/cells.md C4). A mirror's stop is
//! armed before its device opens (M5, M6).

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::engagement::EngagementCommand;
use crate::groups::GroupCommand;
use crate::mirror::{MirrorCommand, RemovedExit, Stop};
use crate::out::{Out, Printer};
use crate::{
    Device, DeviceCommand, Outcome, commands, groups, invite_argument, link, live, mirror,
    open_device,
};

impl DeviceCommand {
    pub(crate) fn agent_inspection(&self) -> bool {
        matches!(self, Self::Whoami | Self::Chats | Self::Read { .. })
    }

    /// Whether the command sends a message or a reaction, joins or changes
    /// a chat, or marks one read: what a mirror never does (M2).
    fn sends(&self) -> bool {
        match self {
            Self::Send { .. } | Self::Read { .. } | Self::Accept { .. } => true,
            Self::Listen { echo, .. } => *echo,
            Self::Group { command } => match command {
                GroupCommand::Create { .. }
                | GroupCommand::Add { .. }
                | GroupCommand::Remove { .. }
                | GroupCommand::Rename { .. }
                | GroupCommand::Leave { .. } => true,
                GroupCommand::List | GroupCommand::Members { .. } => false,
            },
            Self::Engagement { command } => match command {
                EngagementCommand::Accept { .. }
                | EngagementCommand::Decline { .. }
                | EngagementCommand::Done { .. }
                | EngagementCommand::Confirm { .. }
                | EngagementCommand::Refuse { .. }
                | EngagementCommand::Close { .. } => true,
                EngagementCommand::Open { .. }
                | EngagementCommand::List
                | EngagementCommand::Pending => false,
            },
            Self::Create { .. }
            | Self::Link { .. }
            | Self::Whoami
            | Self::Invite { .. }
            | Self::Chats
            | Self::Contacts
            | Self::Devices { .. }
            | Self::Mirror { .. } => false,
        }
    }

    /// Whether the command makes the directory a device that must be
    /// owner-only from its first byte (M4).
    fn owner_only(&self) -> bool {
        matches!(
            self,
            Self::Link { .. }
                | Self::Mirror {
                    command: MirrorCommand::Run { .. }
                }
        )
    }

    /// The stop of `mirror run`, armed now.
    fn stop(&self) -> Option<Stop> {
        match self {
            Self::Mirror {
                command: MirrorCommand::Run { seconds, .. },
            } => Some(Stop::arm(*seconds)),
            _ => None,
        }
    }

    /// The exit code `mirror run` ends with once its device is removed.
    fn removed_exit(&self) -> RemovedExit {
        match self {
            Self::Mirror {
                command: MirrorCommand::Run { removed_exit, .. },
            } => *removed_exit,
            _ => RemovedExit::Failure,
        }
    }
}

/// Refuses what the directory does not allow, then makes it owner-only
/// when flare makes it.
pub fn prepare(command: &DeviceCommand, dir: &Path) -> Outcome {
    if command.owner_only() {
        mirror::refuse_exposed(dir)?;
    }
    refuse(command, dir)?;
    make_dir(dir)
}

/// What a mirror's directory refuses, and what only it allows (M2). A
/// directory `flare link --mirror` marked stays a mirror's even when that
/// link failed: no account of its own is made there.
fn refuse(command: &DeviceCommand, dir: &Path) -> Outcome {
    if command.sends() {
        mirror::refuse_sending(dir)?;
    }
    if matches!(command, DeviceCommand::Create { .. }) && mirror::marked(dir) {
        return Err(Out::error(
            "role",
            "this directory was linked as a mirror's; run flare link --mirror here, or create \
             an account in a new, empty directory",
        ));
    }
    if let DeviceCommand::Mirror {
        command: MirrorCommand::Run { .. },
    } = command
    {
        mirror::refuse_unmarked(dir)?;
    }
    Ok(())
}

/// Opens the device, checks its directory again under the lock, since the
/// role may have changed since `prepare`, and runs the command. A mirror's
/// stop is armed first, so it also ends a start that hangs opening.
pub async fn open_and_run(
    command: DeviceCommand,
    dir: PathBuf,
    url: Option<&str>,
    print: Printer,
) -> Outcome {
    let mut stop = command.stop();
    let mut device = match stop.as_mut() {
        None => open_device(dir, url, print).await?,
        Some(stop) => {
            let kept = dir.clone();
            tokio::select! {
                device = open_device(dir, url, print) => device?,
                () = stop.wait() => {
                    return mirror::stopped_opening(&kept, print, command.removed_exit());
                }
            }
        }
    };
    refuse(&command, &device.dir)?;
    run_device(command, &mut device, stop).await
}

async fn run_device(command: DeviceCommand, device: &mut Device, stop: Option<Stop>) -> Outcome {
    match command {
        DeviceCommand::Create { name } => commands::create(device, &name).await,
        DeviceCommand::Link { name, wait, mirror } => {
            link::link(device, &name, Duration::from_secs(wait), mirror).await
        }
        DeviceCommand::Whoami => commands::whoami(device).await,
        DeviceCommand::Invite { reset } => commands::invite(device, reset).await,
        DeviceCommand::Accept { link } => {
            let link = invite_argument(link)?;
            live::accept(device, &link).await
        }
        DeviceCommand::Chats => commands::chats(device).await,
        DeviceCommand::Read { chat } => commands::read(device, &chat).await,
        DeviceCommand::Send { chat, text } => live::send(device, &chat, &text).await,
        DeviceCommand::Listen { echo, seconds } => live::listen(device, echo, seconds).await,
        DeviceCommand::Group { command } => command.run(device).await,
        DeviceCommand::Contacts => groups::contacts(device).await,
        DeviceCommand::Engagement { command } => command.run(device).await,
        DeviceCommand::Devices { command } => command.run(device).await,
        DeviceCommand::Mirror { command } => command.run(device, stop).await,
    }
}

/// The account's directory, made owner-only when flare makes it.
pub(crate) fn make_dir(dir: &Path) -> Outcome {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(dir)
        .map_err(|_| Out::error("failed", format!("cannot make {}", dir.display())))
}
