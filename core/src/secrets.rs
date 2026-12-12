//! Where the account's secrets live: the OS keychain, behind a trait the
//! host implements (ARCHITECTURE.md C1, C3; docs/guidelines/envelopes.md E2,
//! E3; docs/guidelines/app.md F2, F3).

/// Why the keychain could not answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretError {
    /// The keychain exists but will not answer now (a phone before its first
    /// unlock). Inaccessible is not absent: nothing may be created over it.
    Locked,
    /// Any other failure. Also never read as absent.
    Unavailable,
}

/// The OS keychain as core sees it. Each call is synchronous and may block
/// briefly; core calls it off the async runtime's worker threads.
pub trait SecretStore: Send + Sync + 'static {
    /// `Ok(None)` only when a lookup succeeded and found nothing.
    fn get(&self, name: &str) -> Result<Option<Vec<u8>>, SecretError>;
    /// Writes `value` under `name`, replacing what was there.
    fn put(&self, name: &str, value: &[u8]) -> Result<(), SecretError>;
    /// Removes `name`. A name that is absent is not an error.
    fn delete(&self, name: &str) -> Result<(), SecretError>;
}

/// A keychain held in memory, for tests and for hosts that have none. It
/// keeps nothing past the process.
#[derive(Default)]
pub struct MemorySecrets {
    items: std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>,
}

impl SecretStore for MemorySecrets {
    fn get(&self, name: &str) -> Result<Option<Vec<u8>>, SecretError> {
        let items = self.items.lock().map_err(|_| SecretError::Unavailable)?;
        Ok(items.get(name).cloned())
    }

    fn put(&self, name: &str, value: &[u8]) -> Result<(), SecretError> {
        let mut items = self.items.lock().map_err(|_| SecretError::Unavailable)?;
        items.insert(name.to_owned(), value.to_vec());
        Ok(())
    }

    fn delete(&self, name: &str) -> Result<(), SecretError> {
        let mut items = self.items.lock().map_err(|_| SecretError::Unavailable)?;
        items.remove(name);
        Ok(())
    }
}
