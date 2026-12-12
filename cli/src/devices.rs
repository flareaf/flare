//! `flare devices`: list this account's devices, approve a new one, remove
//! one and send history at once. Approving gives the new device this
//! account, so it shows who asks, needs the typed word, and shows the
//! comparison code here for the person to type on the new device; nothing
//! skips either step (ARCHITECTURE.md D12; docs/guidelines/keys.md K8;
//! docs/guidelines/mirror.md M3, M7; names as core cleaned them,
//! docs/guidelines/text.md T1–T3).

use std::collections::HashSet;
use std::time::Duration;

use clap::Subcommand;
use flare_core::outcome::{
    DeviceOs, DeviceSummary, Devices, Event, HistoryState, LinkInspection, OfferLink, RemoveDevice,
};
use tokio::time::{Instant, sleep_until, timeout_at};

mod send;
use self::send::send_history;

use crate::commands::{failed, rate_limited, ready, unreachable};
use crate::out::{DevicesLine, Out};
use crate::{Device, Outcome, invite_argument, prompt};

/// The pause between retries and between polls for the new device.
const PAUSE: Duration = Duration::from_secs(5);
/// How long `approve` retries while this account's reach is not ready.
const REACH_WAIT: Duration = Duration::from_secs(60);

#[derive(Subcommand)]
pub enum DevicesCommand {
    /// List this account's devices: id, name, this device, last seen.
    List,
    /// Approve a new device from its link (or - to read it from stdin):
    /// shows who asks, needs the word approve typed at the terminal, then
    /// shows a code to type on the new device. Outcomes: linked, pending,
    /// taken, expired, invalid, already_offered, busy, reach_not_ready,
    /// foreign_server, no_terminal.
    Approve {
        link: String,
        /// Seconds to wait for the new device to finish.
        #[arg(long, default_value_t = 120)]
        wait: u64,
    },
    /// Remove a device (a lost phone), after the word remove is typed at
    /// the terminal. Outcomes: removing, removed, this_device, not_found,
    /// no_terminal.
    Remove {
        #[arg(allow_hyphen_values = true)]
        device_id: String,
    },
    /// Send history to a newly linked device now instead of after its
    /// delay. Outcomes: sent, already_sent, history_failed, history_pending,
    /// history_unconfirmed, not_allowed.
    SendHistory {
        #[arg(allow_hyphen_values = true)]
        device_id: String,
        /// Seconds to keep trying while the new device is not yet admitted.
        #[arg(long, default_value_t = 120)]
        wait: u64,
    },
    /// Show this device's history transfer: its state and due time, and
    /// for an outgoing one the receiving device's name and id.
    History,
}

impl DevicesCommand {
    pub async fn run(self, device: &mut Device) -> Outcome {
        ready(device).await?;
        match self {
            Self::List => list(device).await,
            Self::Approve { link, wait } => {
                let link = invite_argument(link)?;
                approve(device, &link, Duration::from_secs(wait)).await
            }
            Self::Remove { device_id } => remove(device, &device_id).await,
            Self::SendHistory { device_id, wait } => {
                send_history(device, &device_id, Duration::from_secs(wait)).await
            }
            Self::History => history(device).await,
        }
    }
}

async fn devices(device: &Device) -> Result<Vec<DeviceSummary>, Out> {
    match device.core.devices().await {
        Devices::Ok { devices } => Ok(devices),
        Devices::Unreachable => Err(unreachable()),
        Devices::RateLimited => Err(rate_limited()),
        Devices::Refused => Err(Out::error("refused", "the cell refused this device")),
        Devices::Failed => Err(failed("could not read your devices")),
    }
}

async fn list(device: &Device) -> Outcome {
    for summary in devices(device).await? {
        device
            .print
            .print(&Out::Devices(Box::new(DevicesLine::device(
                summary.device_id,
                summary.name,
                None,
                summary.this_device,
                summary.last_seen_at,
            ))));
    }
    Ok(())
}

async fn approve(device: &mut Device, link: &str, wait: Duration) -> Outcome {
    let (name, os, asked) = match device.core.inspect_link(link).await {
        LinkInspection::Device {
            name,
            os,
            asked_seconds,
        } => (name, os, asked_seconds),
        LinkInspection::Taken => return Err(taken()),
        LinkInspection::Expired => return Err(expired()),
        LinkInspection::Invalid => return Err(invalid()),
        LinkInspection::ForeignServer => return Err(foreign_server()),
        LinkInspection::Unreachable => return Err(unreachable()),
        LinkInspection::RateLimited => return Err(rate_limited()),
        LinkInspection::Failed => return Err(failed("could not read the link")),
    };
    device
        .print
        .print(&Out::Devices(Box::new(DevicesLine::approve_ask(
            name.clone(),
            os_name(os).to_owned(),
            asked,
        ))));
    prompt::confirm_word(&format!("Give {name} this account"), "approve")?;
    let before: HashSet<String> = devices(device)
        .await?
        .into_iter()
        .map(|d| d.device_id)
        .collect();
    // offer_link answers ReachNotReady until the running loop has bound
    // every contact, so the loop starts first.
    device.run();
    let comparison = offer(device, link).await?;
    device
        .print
        .print(&Out::Devices(Box::new(DevicesLine::approved(comparison))));
    device.print.progress(&format!("Type this code on {name}."));
    let deadline = Instant::now() + wait;
    loop {
        // A failed or late read is retried until the deadline.
        if let Ok(Ok(now)) = timeout_at(deadline, devices(device)).await
            && let Some(new) = now.into_iter().find(|d| {
                !before.contains(&d.device_id) && d.name.as_deref() == Some(name.as_str())
            })
        {
            device
                .print
                .print(&Out::Devices(Box::new(DevicesLine::linked(
                    new.device_id,
                    name,
                ))));
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(Out::error(
                "pending",
                format!(
                    "The code is still valid. When {name} has finished, run {}: an approval \
                     is saved and finished when this directory next runs.",
                    online(device)
                ),
            ));
        }
        next_change(device, deadline).await;
    }
}

/// Offers the link, again every 5 s while this account's reach is not
/// ready, for up to a minute.
async fn offer(device: &Device, link: &str) -> Result<String, Out> {
    let deadline = Instant::now() + REACH_WAIT;
    loop {
        match device.core.offer_link(link).await {
            OfferLink::Offered { comparison } => return Ok(comparison),
            OfferLink::ReachNotReady if Instant::now() + PAUSE <= deadline => {
                tokio::time::sleep(PAUSE).await;
            }
            OfferLink::ReachNotReady => {
                return Err(Out::error(
                    "reach_not_ready",
                    format!(
                        "this account is not ready to approve yet; run {} for a minute, then \
                         try again",
                        online(device)
                    ),
                ));
            }
            OfferLink::AlreadyOffered => {
                return Err(Out::error(
                    "already_offered",
                    "another device already approved this link",
                ));
            }
            OfferLink::Expired => return Err(expired()),
            OfferLink::Invalid => return Err(invalid()),
            OfferLink::ForeignServer => return Err(foreign_server()),
            OfferLink::Busy => {
                return Err(Out::error("busy", "an approval is already in progress"));
            }
            OfferLink::Unreachable => return Err(unreachable()),
            OfferLink::RateLimited => return Err(rate_limited()),
            OfferLink::Failed => return Err(failed("could not approve the link")),
        }
    }
}

async fn remove(device: &Device, id: &str) -> Outcome {
    refuse_this(device, id, "remove").await?;
    prompt::confirm_word(&format!("Remove {id} from this account"), "remove")?;
    let status = match device.core.remove_device(id).await {
        RemoveDevice::Removing => "removing",
        RemoveDevice::Removed => "removed",
        RemoveDevice::ThisDevice => return Err(this_device("remove")),
        RemoveDevice::NotFound => {
            return Err(Out::error("not_found", format!("no device {id}")));
        }
        RemoveDevice::Unreachable => return Err(unreachable()),
        RemoveDevice::RateLimited => return Err(rate_limited()),
        RemoveDevice::Refused => {
            return Err(Out::error("refused", "the cell refused the removal"));
        }
        RemoveDevice::Failed => return Err(failed("could not remove the device")),
    };
    device
        .print
        .print(&Out::Devices(Box::new(DevicesLine::removed(
            id.to_owned(),
            status,
        ))));
    Ok(())
}

/// What keeps this directory online: a mirror's run, else `flare listen`
/// (docs/guidelines/mirror.md M2).
fn online(device: &Device) -> &'static str {
    if crate::mirror::marked(&device.dir) {
        "`flare mirror run`"
    } else {
        "`flare listen`"
    }
}

async fn history(device: &Device) -> Outcome {
    let line = match device.core.history_state().await {
        HistoryState::None => DevicesLine::history("none", None, None, None),
        HistoryState::Incoming { due_at } => {
            DevicesLine::history("incoming", None, None, Some(due_at))
        }
        HistoryState::Importing => DevicesLine::history("importing", None, None, None),
        HistoryState::Outgoing {
            device: name,
            device_id,
            due_at,
        } => DevicesLine::history("outgoing", Some(device_id), Some(name), Some(due_at)),
        HistoryState::Failed => DevicesLine::history("failed", None, None, None),
    };
    device.print.print(&Out::Devices(Box::new(line)));
    Ok(())
}

async fn refuse_this(device: &Device, id: &str, verb: &str) -> Outcome {
    if devices(device)
        .await?
        .iter()
        .any(|d| d.this_device && d.device_id == id)
    {
        return Err(this_device(verb));
    }
    Ok(())
}

/// Waits until core says the devices changed, 5 s pass or `deadline`
/// comes, whichever is first. Other events do not end the wait, so the
/// cell is asked again at most once a pause unless something changed.
async fn next_change(device: &mut Device, deadline: Instant) {
    let until = (Instant::now() + PAUSE).min(deadline);
    loop {
        match timeout_at(until, device.events.recv()).await {
            Ok(Some(Event::DevicesChanged)) | Err(_) => return,
            Ok(Some(_)) => {}
            Ok(None) => return sleep_until(until).await,
        }
    }
}

fn os_name(os: DeviceOs) -> &'static str {
    match os {
        DeviceOs::Ios => "ios",
        DeviceOs::Android => "android",
        DeviceOs::Macos => "macos",
        DeviceOs::Windows => "windows",
        DeviceOs::Linux => "linux",
        DeviceOs::Unknown => "unknown",
    }
}

fn this_device(verb: &str) -> Out {
    Out::error(
        "this_device",
        format!("this is this device; {verb} it from another device instead"),
    )
}

fn taken() -> Out {
    Out::error("taken", "another device already approved this link")
}

fn expired() -> Out {
    Out::error("expired", "the link has ended; ask for a new one")
}

fn invalid() -> Out {
    Out::error("invalid", "that is not a Flare device link")
}

fn foreign_server() -> Out {
    Out::error(
        "foreign_server",
        "the new device opened this link on another server; on that device, run flare link \
         again with --url set to this account's server",
    )
}

#[cfg(test)]
#[path = "devices_tests.rs"]
mod tests;
