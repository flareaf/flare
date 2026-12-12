//! The exact home's cached offer, held for one local display operation
//! (docs/guidelines/release.md R9; docs/guidelines/app.md F3). Every
//! replacement of the cached answer (a `server_info` read, a backup
//! refresh, the fresh check before a preview request) keeps it under the
//! same lock (`keep_cell`), so none can land between this check and the
//! operation that relies on it. Nothing is fetched.

use crate::engine::Core;
use crate::net::CellAddr;
use crate::outcome::ServerInfo;

impl Core {
    /// Runs `display` with `home`'s cached answer held unchanged: the
    /// session's own cell, or an unreached answer for any other. The caller
    /// holds the session first and never awaits inside `display`.
    pub(crate) fn with_home_offer<T>(
        &self,
        home: &CellAddr,
        display: impl FnOnce(&ServerInfo) -> T,
    ) -> T {
        let cache = self.inner.cell.lock().ok();
        let info = cache
            .as_ref()
            .filter(|cache| cache.address == *home)
            .map_or_else(
                || ServerInfo::Unreached {
                    server: self.inner.settings.server.clone(),
                    cell: home.host.clone(),
                },
                |cache| cache.answer(),
            );
        let done = display(&info);
        drop(cache);
        done
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::time::Duration;

    use crate::engine::{Core, Settings};
    use crate::net::CellAddr;
    use crate::outcome::ServerInfo;
    use crate::secrets::MemorySecrets;

    /// An answer told apart by `media`, which no build masks.
    fn offer(media: bool) -> ServerInfo {
        ServerInfo::Known {
            server: "cell.test".into(),
            cell: "cell.test".into(),
            media,
            calls: false,
            agents: false,
            link_previews: false,
            max_attachment_bytes: None,
        }
    }

    /// A replacement of the cached offer waits for a display operation
    /// that holds it, and another cell's answer is never the home's.
    #[test]
    fn a_held_offer_cannot_change_under_a_display() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let home = CellAddr::https("cell.test");
        let core = Core::new(
            Settings {
                data_dir: dir.path().to_owned(),
                cell: home.clone(),
                server: "cell.test".into(),
            },
            Arc::new(MemorySecrets::default()),
            Box::new(|_| {}),
        );
        core.keep_cell(&home, offer(true));
        let other = CellAddr::https("other.test");
        assert!(matches!(
            core.with_home_offer(&other, Clone::clone),
            ServerInfo::Unreached { .. }
        ));
        let (done, replaced) = mpsc::channel();
        let held = core.with_home_offer(&home, |info| {
            let writer = core.clone();
            let home = home.clone();
            std::thread::spawn(move || {
                writer.keep_cell(&home, offer(false));
                let _ = done.send(());
            });
            // The withdrawal cannot land while the operation runs.
            assert!(replaced.recv_timeout(Duration::from_millis(100)).is_err());
            info.clone()
        });
        assert_eq!(held, offer(true));
        replaced.recv_timeout(Duration::from_secs(5))?;
        assert_eq!(core.with_home_offer(&home, Clone::clone), offer(false));
        Ok(())
    }
}
