//! `flare link`: make this empty directory a new device of an account the
//! person already has. It opens a link window, shows the link and a
//! terminal QR, waits for a device already signed in to approve, and asks
//! the person to type the code that device shows; nothing skips that check
//! (ARCHITECTURE.md D12; docs/guidelines/keys.md K8; docs/guidelines/
//! mirror.md M7; the directory and its key file, docs/guidelines/cells.md
//! C4). It needs a person, so without a terminal it opens no window. With
//! `--mirror` it marks the directory a mirror's before anything can go out
//! (mirror.md M2), and the role stays as first linked. Run again where a
//! confirmed link was not yet published, it finishes publishing without a
//! new window; a refused one needs a new directory.

use std::future::Future;
use std::io::IsTerminal;
use std::time::Duration;

use flare_core::outcome::{
    AccountState, CancelLink, ConfirmLink, LinkOffer, Me, OpenLink, Publish,
};
use qrcode::QrCode;
use qrcode::render::unicode::Dense1x2;

use crate::commands::{failed, locked, rate_limited, unreachable};
use crate::out::{LinkLine, Out};
use crate::{Device, Outcome, mirror, prompt};

/// How long to wait before polling again after a transient failure.
const RETRY_PAUSE: Duration = Duration::from_secs(2);
/// Typed codes that may miss before the attempt is cancelled.
const TRIES: u32 = 3;
/// The longest line read for the code.
const CODE_MAX: usize = 64;

pub async fn link(device: &mut Device, name: &str, wait: Duration, as_mirror: bool) -> Outcome {
    // The role is fixed when the directory is first linked (M2): a retry
    // cannot turn an ordinary device into a mirror, nor a mirror's directory
    // into an ordinary device.
    let marked = mirror::marked(&device.dir);
    match device.core.account().await {
        AccountState::None if marked && !as_mirror => return Err(role(true)),
        AccountState::None => {}
        AccountState::Unpublished { .. } if as_mirror != marked => return Err(role(marked)),
        AccountState::Unpublished { .. } => {
            let me = resume(device).await?.ok_or_else(exists)?;
            return finished(device, me, None);
        }
        _ => return Err(exists()),
    }
    // The code is typed by a person: a script gets no window to wait on.
    let mut terminal = prompt::terminal()?;
    if as_mirror {
        mirror::mark(&device.dir)?;
    }
    let (attempt_id, link, expires_at) = match device.core.open_link_window(name).await {
        OpenLink::Open {
            attempt_id,
            link,
            expires_at,
            ..
        } => (attempt_id, link, expires_at),
        OpenLink::InvalidName => {
            return Err(Out::error(
                "invalid_name",
                "a device name is one line of 1 to 64 visible characters",
            ));
        }
        OpenLink::Locked => return Err(locked()),
        OpenLink::AlreadyRegistered => return Err(exists()),
        OpenLink::Busy => return Err(busy()),
        OpenLink::Unreachable => return Err(unreachable()),
        OpenLink::RateLimited => return Err(rate_limited()),
        OpenLink::Failed => return Err(failed("could not open a link window; try again")),
    };
    let shown = !device.print.json && std::io::stdout().is_terminal();
    let qr = if shown { terminal_qr(&link) } else { None };
    device.print.print(&Out::Linking(Box::new(LinkLine::window(
        link, expires_at, qr,
    ))));
    let result = finish(device, &attempt_id, wait, &mut terminal).await;
    // Ends the window here too; a confirmed attempt is left as it is, to be
    // published by the next `flare link` (or a mirror's `flare mirror run`)
    // here. A refusal stays a refusal: publishing again cannot change it.
    if let Err(out) = &result
        && !matches!(
            out,
            Out::Error {
                code: "refused",
                ..
            }
        )
        && device.core.cancel_link(&attempt_id).await == CancelLink::AlreadyConfirmed
    {
        return Err(Out::error(
            "unpublished",
            format!(
                "this device is linked but the cell has not confirmed it yet; run {} again \
                 here to finish, without a new link",
                again(device)
            ),
        ));
    }
    result
}

async fn finish(
    device: &Device,
    attempt_id: &str,
    wait: Duration,
    terminal: &mut std::fs::File,
) -> Outcome {
    let core = &device.core;
    let (account_name, approved_on) = until_offer(
        wait,
        || core.wait_link_offer(attempt_id),
        || core.wait_link_retry(attempt_id, Some(RETRY_PAUSE)),
    )
    .await?;
    device.print.print(&Out::Linking(Box::new(LinkLine::offered(
        account_name,
        approved_on.clone(),
    ))));
    let mut tries = 0;
    loop {
        // Typed by the person from the approving device, never taken from
        // the offer (K8, M7).
        let label = format!("Type the code shown on {approved_on}");
        let code = prompt::ask_on(terminal, &label, CODE_MAX)?;
        match core.confirm_link(attempt_id, &code).await {
            ConfirmLink::Linked { me } => return finished(device, me, Some(&approved_on)),
            ConfirmLink::ComparisonMismatch | ConfirmLink::Invalid => {
                tries += 1;
                if tries >= TRIES {
                    return Err(Out::error(
                        "mismatch",
                        format!(
                            "the code did not match three times; run {} again",
                            again(device)
                        ),
                    ));
                }
                eprintln!("That code does not match the one on {approved_on}; try again.");
            }
            ConfirmLink::Expired => return Err(expired()),
            ConfirmLink::Locked => return Err(locked()),
            ConfirmLink::AlreadyRegistered => {
                return Err(Out::error(
                    "exists",
                    "this directory already holds an account",
                ));
            }
            ConfirmLink::Busy => return Err(busy()),
            ConfirmLink::Unreachable => return Err(unreachable()),
            ConfirmLink::RateLimited => return Err(rate_limited()),
            ConfirmLink::Refused => return Err(refused()),
            ConfirmLink::Failed => return Err(failed("could not finish linking")),
        }
    }
}

/// The command that runs this link again here: a mirror's directory takes
/// only `--mirror` (M2), and a plain `flare link` there is refused.
fn again(device: &Device) -> &'static str {
    if mirror::marked(&device.dir) {
        "flare link --mirror"
    } else {
        "flare link"
    }
}

/// Prints the account a link made, and what to do next: a mirror's run,
/// or for an ordinary device `flare listen`.
fn finished(device: &Device, me: Me, approved_on: Option<&str>) -> Outcome {
    device
        .print
        .print(&Out::account(&AccountState::Ready { me }));
    let on = approved_on.unwrap_or("the device that approved this one");
    let run = if mirror::marked(&device.dir) {
        "Start the mirror with `flare mirror run`"
    } else {
        "Keep this device online with `flare listen`"
    };
    device.print.progress(&format!(
        "{run}: history only arrives while it runs. On {on}, open Devices and choose Send \
         history now, or wait 24 hours."
    ));
    Ok(())
}

/// Publishes a linked device whose publication did not complete, without
/// a new window; `Ok(None)` when this directory's account is not one.
pub async fn resume(device: &Device) -> Result<Option<Me>, Out> {
    match device.core.resume_link().await {
        None => Ok(None),
        Some(Publish::Ready { me }) => Ok(Some(me)),
        Some(Publish::Unreachable) => Err(unreachable()),
        Some(Publish::RateLimited) => Err(rate_limited()),
        Some(Publish::Busy) => Err(Out::error("busy", "the cell is busy; try again shortly")),
        Some(Publish::Refused) => Err(refused()),
        Some(Publish::Failed) => Err(failed("could not finish linking; try again")),
    }
}

fn exists() -> Out {
    Out::error(
        "exists",
        "this directory already holds an account; link needs an empty one",
    )
}

/// The cell refused this install for good: its directory keeps the device
/// it refused, so only a new directory can link again.
fn refused() -> Out {
    Out::error(
        "refused",
        "the cell refused this device; run flare link in a new, empty directory",
    )
}

/// A link that would change the role this directory was first linked with.
fn role(marked: bool) -> Out {
    let message = if marked {
        "this directory was linked as a mirror's; run flare link --mirror here, or link an \
         ordinary device in a new, empty directory"
    } else {
        "this directory was linked as an ordinary device and cannot become a mirror; link a \
         mirror in a new, empty directory"
    };
    Out::error("role", message)
}

/// Polls until the approving device's offer arrives, the window ends or
/// `wait` passes; transient failures pause and poll again.
async fn until_offer<P, PF, R, RF>(
    wait: Duration,
    mut poll: P,
    mut pause: R,
) -> Result<(String, String), Out>
where
    P: FnMut() -> PF,
    PF: Future<Output = LinkOffer>,
    R: FnMut() -> RF,
    RF: Future<Output = ()>,
{
    let offer = async {
        loop {
            match poll().await {
                LinkOffer::Offered {
                    account_name,
                    approved_on,
                    ..
                } => return Ok((account_name, approved_on)),
                // A pause after every answer, so the loop always yields to
                // the deadline even if a poll answers at once.
                LinkOffer::Waiting { .. } | LinkOffer::Unreachable | LinkOffer::RateLimited => {
                    pause().await
                }
                LinkOffer::Expired | LinkOffer::Idle => return Err(expired()),
                LinkOffer::ForeignServer => {
                    return Err(Out::error(
                        "foreign_server",
                        "the approving account lives on another cell; run flare link again \
                         with --url set to that cell",
                    ));
                }
                LinkOffer::Busy => return Err(busy()),
                LinkOffer::Failed => return Err(failed("could not read the offer; try again")),
            }
        }
    };
    tokio::time::timeout(wait, offer)
        .await
        .unwrap_or_else(|_| Err(expired()))
}

/// The link as a QR for a dark terminal: light modules on dark, two rows
/// per line, with the quiet zone a phone needs to find it.
fn terminal_qr(link: &str) -> Option<String> {
    let code = QrCode::new(link.as_bytes()).ok()?;
    Some(
        code.render::<Dense1x2>()
            .dark_color(Dense1x2::Light)
            .light_color(Dense1x2::Dark)
            .quiet_zone(true)
            .build(),
    )
}

fn expired() -> Out {
    Out::error(
        "expired",
        "the link was not approved in time; run flare link again",
    )
}

fn busy() -> Out {
    Out::error("busy", "a link is already in progress; try again shortly")
}

#[cfg(test)]
#[path = "link_tests.rs"]
mod tests;
