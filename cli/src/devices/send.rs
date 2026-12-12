//! `flare devices send-history`: send history to a newly linked device now,
//! retrying while it is not yet admitted and waiting while the export runs,
//! up to `--wait`. A deadline that passes before core answers is reported
//! as unconfirmed unless an export was already seen running
//! (ARCHITECTURE.md D12; docs/guidelines/mirror.md M2).

use std::time::Duration;

use flare_core::outcome::SendHistory;
use tokio::time::{Instant, sleep_until, timeout_at};

use super::{PAUSE, next_change, online, refuse_this};
use crate::out::{DevicesLine, Out};
use crate::{Device, Outcome};

pub(super) async fn send_history(device: &mut Device, id: &str, wait: Duration) -> Outcome {
    refuse_this(device, id, "send history to").await?;
    device.run();
    let started = Instant::now();
    let deadline = started + wait;
    let mut running = false;
    loop {
        // Bounded too: an unfinished export keeps going in core's worker.
        let Ok(result) = timeout_at(deadline, device.core.send_history(id)).await else {
            return Err(unanswered(running, online(device)));
        };
        running |= result == SendHistory::Pending;
        match history_next(result, started.elapsed(), wait, online(device)) {
            Next::Done(status) => {
                device
                    .print
                    .print(&Out::Devices(Box::new(DevicesLine::history(
                        status,
                        Some(id.to_owned()),
                        None,
                        None,
                    ))));
                return Ok(());
            }
            Next::Fail(out) => return Err(out),
            Next::AfterEvent => next_change(device, deadline).await,
            Next::AfterPause => sleep_until((Instant::now() + PAUSE).min(deadline)).await,
        }
    }
}

/// What `send-history` does after one answer from core.
#[derive(Debug)]
pub(super) enum Next {
    Done(&'static str),
    Fail(Out),
    /// An export is running: call again after the next event or 5 s.
    AfterEvent,
    /// Not admitted yet: call again in 5 s.
    AfterPause,
}

pub(super) fn history_next(
    result: SendHistory,
    elapsed: Duration,
    wait: Duration,
    online: &str,
) -> Next {
    let more = elapsed + PAUSE <= wait;
    match result {
        SendHistory::Sent => Next::Done("sent"),
        SendHistory::AlreadySent => Next::Done("already_sent"),
        SendHistory::Failed => Next::Fail(Out::error(
            "history_failed",
            "the history export failed; try again",
        )),
        SendHistory::Pending if more => Next::AfterEvent,
        SendHistory::Pending => Next::Fail(pending(online)),
        SendHistory::NotAllowed if more => Next::AfterPause,
        SendHistory::NotAllowed => Next::Fail(Out::error(
            "not_allowed",
            format!(
                "this device has not seen that device added to your chats; run {online} and \
                 try again"
            ),
        )),
    }
}

/// The deadline passed before core answered (it may still have been
/// reading the devices from the cell): only an export already seen running
/// is still pending; otherwise nothing confirms one began.
pub(super) fn unanswered(running: bool, online: &str) -> Out {
    if running {
        return pending(online);
    }
    Out::error(
        "history_unconfirmed",
        "the cell did not answer in time, so the history export may not have started; try \
         again",
    )
}

fn pending(online: &str) -> Out {
    Out::error(
        "history_pending",
        format!("the history export is still running; it finishes while {online} runs"),
    )
}
