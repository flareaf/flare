//! What ends `flare mirror run` cleanly: SIGINT, SIGTERM or `--seconds`.
//! All three are armed before the run reads anything, so a stop that
//! arrives while it starts or reads the roster is still a clean stop that
//! writes its state (docs/guidelines/mirror.md M5, M6).

use std::time::Duration;

use tokio::time::Instant;

pub struct Stop {
    ends: Option<Instant>,
    #[cfg(unix)]
    interrupt: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    terminate: Option<tokio::signal::unix::Signal>,
}

impl Stop {
    /// Arms the signals and the deadline now.
    pub fn arm(seconds: Option<u64>) -> Self {
        #[cfg(unix)]
        let signal = |kind| tokio::signal::unix::signal(kind).ok();
        Self {
            ends: seconds.map(|seconds| Instant::now() + Duration::from_secs(seconds)),
            #[cfg(unix)]
            interrupt: signal(tokio::signal::unix::SignalKind::interrupt()),
            #[cfg(unix)]
            terminate: signal(tokio::signal::unix::SignalKind::terminate()),
        }
    }

    /// Resolves once the run should stop; it may be awaited again.
    pub async fn wait(&mut self) {
        let ends = self.ends;
        let ends = async move {
            match ends {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = ends => {}
            () = self.signalled() => {}
        }
    }

    #[cfg(unix)]
    async fn signalled(&mut self) {
        tokio::select! {
            () = recv(&mut self.interrupt) => {}
            () = recv(&mut self.terminate) => {}
        }
    }

    #[cfg(not(unix))]
    async fn signalled(&mut self) {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// The next delivery of a signal; never, when it could not be armed.
#[cfg(unix)]
async fn recv(signal: &mut Option<tokio::signal::unix::Signal>) {
    match signal {
        Some(signal) => {
            signal.recv().await;
        }
        None => std::future::pending().await,
    }
}
