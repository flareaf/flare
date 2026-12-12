//! Roll back tentative MLS state when a delivery step fails (E2; D2).

use crate::session::{Failure, Session};

/// A staged operation can fail after writing OpenMLS's in-memory store.
/// Discard its writes before releasing the session lock on that error.
pub(crate) fn stage<T>(
    session: &mut Session,
    work: impl FnOnce(&mut Session) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let result = work(session);
    if result.is_err() {
        session.mls.rollback()?;
    }
    result
}
