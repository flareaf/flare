//! `flare mirror`: a linked device of the person's own account that stays
//! online and keeps a copy of everything sent to it (docs/guidelines/mirror.md
//! M1). It never sends a message, a reaction or a read receipt: it runs
//! only in a directory `flare link --mirror` marked, and no command there
//! sends; core's protocol traffic still goes out (M2). It prints and writes state, counts
//! and unix times only (M3), refuses a directory others can reach before
//! opening it (M4), counts contact with the cell only while online and
//! reports a gap over the mailbox's 30 days (M5), and exits 3 (or 0 with
//! `--removed-exit 0`), keeping its files, once its device is removed (M6).

mod describe;
mod removed;
mod status;
mod stop;

use std::path::Path;
use std::time::Duration;

use clap::Subcommand;
use flare_core::outcome::{
    AccountState, Chats, ConnectionState, Devices, DownloadPrefs, Event, MediaPrefsResult, Network,
    SetNetwork,
};
use tokio::time::{Instant, MissedTickBehavior};

use self::describe::Describe;
pub use self::removed::RemovedExit;
use self::removed::ended;
pub use self::status::{MirrorState, Status, mark, marked};
use self::status::{Verdict, now, staleness, write_atomic};
pub use self::stop::Stop;
use crate::commands::{failed, ready};
use crate::out::{MirrorLine, Out, Printer};
use crate::{Device, Outcome};

#[derive(Subcommand)]
pub enum MirrorCommand {
    /// Stay online and keep a copy of everything this device is sent; never
    /// send or mark read. Runs only in a <dir> linked with `flare link
    /// --mirror <name>`, and refuses any other (not_a_mirror); an ordinary
    /// device stays online with `flare listen`.
    /// Writes <dir>/mirror.status.json every interval. Exits 0 on SIGTERM
    /// or SIGINT, 3 once this device is removed (see --removed-exit).
    Run {
        /// Seconds between status file writes.
        #[arg(long, default_value_t = 60)]
        interval: u64,
        /// Stop after this many seconds.
        #[arg(long)]
        seconds: Option<u64>,
        /// The exit code once this device is removed: 3, or 0 for a
        /// supervisor that restarts every failure and cannot skip one code
        /// (launchd). The status file says removed and `mirror status`
        /// exits 3 either way.
        #[arg(long, value_name = "CODE", default_value = "3")]
        removed_exit: RemovedExit,
    },
    /// Read <dir>/mirror.status.json without opening the device: exits 0
    /// when fresh, 1 when stopped, stale (not running) or a gap (no contact
    /// with the cell for over 30 days), 3 when removed, whatever the run
    /// exited with.
    Status {
        /// The interval the mirror runs with, in seconds.
        #[arg(long, default_value_t = 60)]
        interval: u64,
    },
}

impl MirrorCommand {
    /// `stop` is the run's stop when it was armed before the device opened.
    pub async fn run(self, device: &mut Device, stop: Option<Stop>) -> Outcome {
        match self {
            Self::Run {
                interval,
                seconds,
                removed_exit,
            } => {
                let stop = stop.unwrap_or_else(|| Stop::arm(seconds));
                let interval = Duration::from_secs(interval.max(1));
                run(device, interval, stop, removed_exit).await
            }
            Self::Status { interval } => show(&device.dir, interval, device.print),
        }
    }
}

/// `flare mirror status`, from the file alone: no store, no lock.
pub fn show(dir: &Path, interval: u64, print: Printer) -> Outcome {
    let Some(status) = status::read(dir)? else {
        return Err(Out::error(
            "no_status",
            format!("no mirror has run in {}", dir.display()),
        ));
    };
    let verdict = staleness(now(), &status, Duration::from_secs(interval.max(1)));
    let line = Out::Mirror(Box::new(MirrorLine::status(status, verdict.name())));
    if verdict == Verdict::Fresh {
        print.print(&line);
        return Ok(());
    }
    Err(line)
}

/// Refuses a directory the group or others can reach, before anything
/// opens or writes it (M4); flare never changes its mode itself.
pub fn refuse_exposed(dir: &Path) -> Outcome {
    if status::exposed(dir)? {
        return Err(Out::error(
            "dir_exposed",
            format!(
                "{} can be reached by others; run chmod 700 on it if it is yours",
                dir.display()
            ),
        ));
    }
    Ok(())
}

/// Refuses, in a mirror's directory, a command that would send a message
/// or a reaction or mark a chat read (M2).
pub fn refuse_sending(dir: &Path) -> Outcome {
    if status::marked(dir) {
        return Err(Out::error(
            "mirror",
            format!(
                "{} is a mirror: it never sends a message or a reaction and never marks a chat \
                 read; do this on another of your devices",
                dir.display()
            ),
        ));
    }
    Ok(())
}

/// Refuses `mirror run` in a directory not linked as a mirror's, so an
/// ordinary device never becomes one by accident (M2).
pub fn refuse_unmarked(dir: &Path) -> Outcome {
    if status::marked(dir) {
        return Ok(());
    }
    Err(Out::error(
        "not_a_mirror",
        format!(
            "{} was not linked as a mirror; link a new directory with flare link --mirror \
             <name>, or keep this device online with flare listen",
            dir.display()
        ),
    ))
}

/// The stop that came while the device was still opening: nothing ran, so
/// the status file, which a run holding the lock may own, is left as it
/// is. A mirror it already says was removed still ends as removed (M6).
pub fn stopped_opening(dir: &Path, print: Printer, exit: RemovedExit) -> Outcome {
    if status::read(dir).is_ok_and(|s| s.is_some_and(|s| s.state == MirrorState::Removed)) {
        return ended(Ok(()), print, exit);
    }
    print.print(&Out::Mirror(Box::new(MirrorLine::state(
        MirrorState::Stopping.name(),
    ))));
    Ok(())
}

/// What the loop keeps between status writes.
struct Mirror {
    status: Status,
    shown: Option<MirrorState>,
    gap_shown: bool,
    /// Whether every kind of media is set to download.
    downloads: bool,
    describe: Describe,
    removed_exit: RemovedExit,
}

impl Mirror {
    /// Prints a state once each time it changes.
    fn show(&mut self, device: &Device, state: MirrorState) {
        self.status.state = state;
        if self.shown != Some(state) {
            self.shown = Some(state);
            device
                .print
                .print(&Out::Mirror(Box::new(MirrorLine::state(state.name()))));
        }
    }

    /// Only `Online` is contact with the cell; connecting after a closed
    /// stream is not (M5).
    fn connection(&mut self, device: &Device, state: ConnectionState) {
        self.status.connected = state == ConnectionState::Online;
        let shown = if self.status.connected {
            MirrorState::Online
        } else {
            MirrorState::Offline
        };
        self.show(device, shown);
    }

    /// Checks the gap, counts the chats and writes the file.
    async fn write(&mut self, device: &Device) -> Outcome {
        let gap = self.status.tick(now());
        if let Chats::Ok { chats } = device.core.chats().await {
            self.status.chats = u32::try_from(chats.len()).unwrap_or(u32::MAX);
            self.status.last_message_at = chats
                .iter()
                .filter_map(|chat| chat.last.as_ref().map(|last| last.at / 1000))
                .max();
        }
        match gap {
            Some(days) if !self.gap_shown => {
                self.gap_shown = true;
                device
                    .print
                    .print(&Out::Mirror(Box::new(MirrorLine::gap(days))));
            }
            Some(_) => {}
            None => self.gap_shown = false,
        }
        write_atomic(&device.dir, &self.status)
    }

    async fn count_devices(&mut self, device: &Device) {
        if let Devices::Ok { devices } = device.core.devices().await {
            self.status.devices = u32::try_from(devices.len()).unwrap_or(u32::MAX);
        }
    }

    /// Writes `removed` and ends with its exit code (M6); the files stay.
    async fn removed(&mut self, device: &Device) -> Outcome {
        self.status.state = MirrorState::Removed;
        self.status.connected = false;
        ended(self.write(device).await, device.print, self.removed_exit)
    }

    async fn stopping(&mut self, device: &Device) -> Outcome {
        self.show(device, MirrorState::Stopping);
        self.status.connected = false;
        self.write(device).await
    }

    /// Sets every kind of media to download once core knows the cell
    /// offers media; until then core answers media off, so this runs again
    /// when the cell's description changes.
    async fn downloads(&mut self, device: &Device) -> Outcome {
        if !self.downloads {
            self.downloads = download_everything(device).await?;
        }
        Ok(())
    }

    /// Asks the cell for its description off the loop while media is not
    /// yet set; the loop sees it end, and a change comes back as
    /// `ServerInfoChanged`.
    fn describe(&mut self, device: &Device) {
        if !self.downloads {
            self.describe.ask(&device.core);
        }
    }
}

/// Whether this device's access is lost; checked outside any race with a
/// stop, so a removal always outranks a clean stop (M6).
async fn lost(device: &Device) -> bool {
    matches!(
        device.core.account().await,
        AccountState::DeviceAccessLost { .. }
    )
}

/// How the run's start ended.
enum Begun {
    Ready,
    Removed,
}

pub async fn run(
    device: &mut Device,
    interval: Duration,
    mut stop: Stop,
    removed_exit: RemovedExit,
) -> Outcome {
    let previous = status::read(&device.dir).ok().flatten();
    let mut mirror = Mirror {
        status: Status::new(now(), previous.as_ref()),
        shown: None,
        gap_shown: false,
        downloads: false,
        describe: Describe::default(),
        removed_exit,
    };
    let begun = tokio::select! {
        begun = begin(device, &mut mirror) => Some(begun),
        () = stop.wait() => None,
    };
    match begun {
        Some(Ok(Begun::Ready)) => {}
        Some(Ok(Begun::Removed)) => return mirror.removed(device).await,
        Some(Err(out)) => return Err(out),
        None => return end(device, &mut mirror).await,
    }
    mirror.show(device, MirrorState::Offline);
    mirror.write(device).await?;
    device.run();
    let mut ticks = tokio::time::interval_at(Instant::now() + interval, interval);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        let event = tokio::select! {
            event = device.events.recv() => event,
            _ = ticks.tick() => {
                mirror.write(device).await?;
                continue;
            }
            () = stop.wait() => break,
            step = mirror.describe.next() => {
                mirror.downloads(device).await?;
                mirror.describe.settle(&device.core, step, mirror.downloads);
                continue;
            }
        };
        let Some(event) = event else { break };
        mirror.status.last_event_at = Some(now());
        match event {
            Event::Connection(state) => {
                mirror.connection(device, state);
                mirror.write(device).await?;
                if state == ConnectionState::Online {
                    mirror.describe(device);
                }
            }
            Event::ServerInfoChanged => mirror.downloads(device).await?,
            Event::DevicesChanged => {
                if lost(device).await {
                    return mirror.removed(device).await;
                }
                // A stop never waits for the roster.
                tokio::select! {
                    () = mirror.count_devices(device) => {}
                    () = stop.wait() => break,
                }
            }
            _ => {}
        }
    }
    end(device, &mut mirror).await
}

/// A stop ends the run cleanly unless the device was removed meanwhile.
async fn end(device: &Device, mirror: &mut Mirror) -> Outcome {
    if lost(device).await {
        return mirror.removed(device).await;
    }
    mirror.stopping(device).await
}

/// Opens the run: a removed device ends it, and a linked device whose
/// publication did not complete is published. The directory was marked
/// as a mirror's when it was linked, before anything could go out (M2).
async fn begin(device: &Device, mirror: &mut Mirror) -> Result<Begun, Out> {
    match device.core.account().await {
        AccountState::Ready { .. } => {}
        AccountState::DeviceAccessLost { .. } => return Ok(Begun::Removed),
        AccountState::Unpublished { .. } if crate::link::resume(device).await?.is_some() => {}
        _ => ready(device).await?,
    }
    match device.core.set_network(Network::Wifi).await {
        SetNetwork::Ok => {}
        SetNetwork::Failed => return Err(failed("could not set this device's network")),
    }
    mirror.downloads(device).await?;
    mirror.describe(device);
    mirror.count_devices(device).await;
    Ok(Begun::Ready)
}

/// Every kind of media downloads by itself on either network, so the copy
/// is whole; nothing here writes a message or a receipt (M2). False while
/// core does not yet know the cell offers media.
async fn download_everything(device: &Device) -> Result<bool, Out> {
    let all = DownloadPrefs {
        photo: true,
        voice: true,
        video: true,
        file: true,
    };
    match device.core.media_prefs().await {
        MediaPrefsResult::Ok { mut prefs } => {
            prefs.wifi = all;
            prefs.cellular = all;
            match device.core.set_media_prefs(prefs).await {
                MediaPrefsResult::Ok { .. } => Ok(true),
                MediaPrefsResult::MediaOff => Ok(false),
                _ => Err(failed("could not set this device's downloads")),
            }
        }
        MediaPrefsResult::MediaOff => Ok(false),
        MediaPrefsResult::Invalid | MediaPrefsResult::Failed => {
            Err(failed("could not read this device's downloads"))
        }
    }
}
