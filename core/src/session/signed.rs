//! Signed, streamed reads by the device (docs/guidelines/keys.md K1;
//! docs/guidelines/delivery.md D12–D13): the mailbox, a blob's range, and
//! the receipt read whose caller decides, with each nonce in hand, whether
//! the send still may go.

use super::{Failure, Net, NetError, Signer};

type Headers<'a> = &'a [(&'static str, String)];

impl Net {
    /// A signed, streamed read, possibly with a blob's requested byte range.
    pub async fn signed_get(
        &self,
        path: &str,
        headers: Headers<'_>,
    ) -> Result<reqwest::Response, Failure> {
        self.signed_get_checked(path, headers, || async { true })
            .await?
            .ok_or(Failure::State)
    }

    /// As `signed_get`, asking `proceed` just before each send, with its
    /// nonce in hand (a 401's retry included); `None` once it declines.
    pub(crate) async fn signed_get_checked<F: Future<Output = bool>>(
        &self,
        path: &str,
        headers: Headers<'_>,
        proceed: impl FnMut() -> F,
    ) -> Result<Option<reqwest::Response>, Failure> {
        if self.access_lost() {
            return Err(NetError::AccessPaused.into());
        }
        let id = self.device_id().ok_or(Failure::State)?;
        let signer = Signer {
            key: &self.device,
            keyid: &id,
        };
        let read = self
            .client
            .signed_get_checked(&signer, path, headers, proceed);
        Ok(self.while_active(read).await?)
    }
}
