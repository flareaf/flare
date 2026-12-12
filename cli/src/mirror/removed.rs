//! How `flare mirror run` ends once its device is removed from the account
//! (docs/guidelines/mirror.md M6): it writes `removed` and exits 3, keeping
//! its files. A supervisor that can skip one exit code (systemd's
//! `RestartPreventExitStatus=3`) leaves it stopped; one that restarts every
//! failure (launchd's `KeepAlive.SuccessfulExit=false`) is given exit 0
//! instead with `--removed-exit 0`. The status file says `removed` either
//! way, so `flare mirror status` still exits 3.

use clap::ValueEnum;

use super::MirrorState;
use crate::Outcome;
use crate::out::{MirrorLine, Out, Printer};

/// The exit code of a run that ends because its device was removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum RemovedExit {
    /// A failure a supervisor can recognise and leave stopped (systemd).
    #[value(name = "3")]
    Failure,
    /// A clean exit, for a supervisor that restarts every failure (launchd).
    #[value(name = "0")]
    Clean,
}

fn removed() -> Out {
    Out::Mirror(Box::new(MirrorLine::state(MirrorState::Removed.name())))
}

/// Ends a removed mirror with `exit` even when its last status write
/// failed; that failure is printed beside it.
pub(super) fn ended(written: Outcome, print: Printer, exit: RemovedExit) -> Outcome {
    if let Err(failure) = written {
        print.print(&failure);
    }
    match exit {
        RemovedExit::Failure => Err(removed()),
        RemovedExit::Clean => {
            print.print(&removed());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_removed_mirror_exits_3_when_its_last_write_fails() {
        let failed = Err(Out::error("failed", "cannot write mirror.status.json"));
        let ended = ended(failed, Printer { json: true }, RemovedExit::Failure);
        assert_eq!(ended.err().map(|out| out.exit_code()), Some(3));
    }

    #[test]
    fn a_clean_removed_exit_ends_without_failing_even_when_its_last_write_fails() {
        let failed = Err(Out::error("failed", "cannot write mirror.status.json"));
        assert!(ended(failed, Printer { json: true }, RemovedExit::Clean).is_ok());
    }

    #[test]
    fn a_removed_mirror_stopped_while_opening_stays_removed_and_unwritten()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("mirror.status.json");
        let mut status = super::super::Status::new(1, None);
        status.state = MirrorState::Removed;
        super::super::status::write_atomic(dir.path(), &status).map_err(|_| "write")?;
        let before = std::fs::read(&file)?;
        let print = Printer { json: true };
        let stopped = super::super::stopped_opening(dir.path(), print, RemovedExit::Failure);
        assert_eq!(stopped.err().map(|out| out.exit_code()), Some(3));
        assert!(super::super::stopped_opening(dir.path(), print, RemovedExit::Clean).is_ok());
        assert_eq!(std::fs::read(&file)?, before);
        Ok(())
    }

    #[test]
    fn a_mirror_stopped_while_opening_otherwise_stops_cleanly()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let print = Printer { json: true };
        assert!(super::super::stopped_opening(dir.path(), print, RemovedExit::Failure).is_ok());
        Ok(())
    }
}
