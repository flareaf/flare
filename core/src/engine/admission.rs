//! The own-device admission sweep's cursor and the wait a cell asked for,
//! kept on the engine so the sweep never holds the session while it waits
//! (ARCHITECTURE.md D5; docs/guidelines/delivery.md D2).

use std::time::Duration;

use tokio::time::Instant;

use crate::outcome::GroupChange;
use crate::session::Failure;

/// Serialize the claim sweep and its Retry-After without holding the session.
#[derive(Default)]
pub(crate) struct OwnAdmission {
    pub cursor: Option<(String, GroupChange)>,
    retry: Option<AdmissionRetry>,
}

struct AdmissionRetry {
    started: Instant,
    delay: Duration,
    report: GroupChange,
}

pub(crate) enum AdmissionStep {
    Report(GroupChange),
    Deferred { wait: Duration, report: GroupChange },
}

impl OwnAdmission {
    pub(crate) fn waiting(&self) -> Option<(Duration, GroupChange)> {
        let retry = self.retry.as_ref()?;
        let wait = retry.delay.saturating_sub(retry.started.elapsed());
        (!wait.is_zero()).then(|| (wait, retry.report.clone()))
    }

    pub(crate) fn defer(&mut self, failure: &Failure) -> Option<(Duration, GroupChange)> {
        let Failure::Net(error) = failure else {
            return None;
        };
        let report = match error {
            crate::net::NetError::Unreachable => GroupChange::Unreachable,
            _ if error.status() == Some(429) => GroupChange::RateLimited,
            _ if error.status() == Some(503) => GroupChange::Failed,
            _ => return None,
        };
        let wait = Duration::from_secs(error.retry_after().unwrap_or(2).max(1));
        self.retry = Some(AdmissionRetry {
            started: Instant::now(),
            delay: wait,
            report: report.clone(),
        });
        Some((wait, report))
    }
}
