//! Native drain and answer ownership (docs/app-push.md; docs/guidelines/envelopes.md E2, E3).

use std::io::{self, Write};
use std::path::Path;
use std::ptr::{null_mut, slice_from_raw_parts_mut};
use std::slice;
use std::time::{Duration, Instant};

use flare_core::notify::drain_headless;
use flare_core::vault::valid_encoded_len;

const MAX_PATH_BYTES: usize = 4096;
const MAX_DRAIN_MS: u32 = 25_000;
const MAX_ANSWER_BYTES: usize = 256 * 1024;

#[repr(C)]
pub struct FlareDrainAnswer {
    bytes: *mut u8,
    len: usize,
}

impl FlareDrainAnswer {
    const EMPTY: Self = Self {
        bytes: null_mut(),
        len: 0,
    };
}

/// Drain with a bounded UTF-8 directory path and the v1 account item. Return an
/// owned JSON buffer or the empty answer. The deadline is cooperative: an
/// ongoing synchronous store operation cannot be preempted by this function.
///
/// # Safety
/// When both pointers are non-null and the lengths and deadline are within
/// range, each pointer must address that many immutable, initialized bytes
/// in one allocation for this call.
/// The pointers are not retained. A nonempty answer belongs to the caller.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn flare_drain(
    dir: *const u8,
    dir_len: usize,
    vault: *const u8,
    vault_len: usize,
    within_ms: u32,
) -> FlareDrainAnswer {
    let started = Instant::now();
    if dir.is_null()
        || !(1..=MAX_PATH_BYTES).contains(&dir_len)
        || vault.is_null()
        || !valid_encoded_len(vault_len)
        || !(1..=MAX_DRAIN_MS).contains(&within_ms)
    {
        return FlareDrainAnswer::EMPTY;
    }
    // SAFETY: the caller guarantees a readable buffer of this bounded length.
    let Ok(dir) = str::from_utf8(unsafe { slice::from_raw_parts(dir, dir_len) }) else {
        return FlareDrainAnswer::EMPTY;
    };
    let path = Path::new(dir);
    if !path.is_absolute() || dir.as_bytes().contains(&0) {
        return FlareDrainAnswer::EMPTY;
    }
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return FlareDrainAnswer::EMPTY;
    };
    let within = Duration::from_millis(u64::from(within_ms)).saturating_sub(started.elapsed());
    if within.is_zero() {
        return FlareDrainAnswer::EMPTY;
    }
    // SAFETY: the caller guarantees a readable fixed-size vault buffer. Core
    // wraps the owned copy in Zeroizing before giving back its future.
    let vault = unsafe { slice::from_raw_parts(vault, vault_len) };
    let drained = runtime.block_on(drain_headless(path.into(), vault.to_vec(), within));
    // An outstanding blocking OS operation after a core timeout must not hold
    // the caller waiting in Runtime::drop. It still owns its own resources.
    runtime.shutdown_background();

    let mut json = AnswerBytes(Vec::new());
    if serde_json::to_writer(&mut json, &drained).is_err() {
        return FlareDrainAnswer::EMPTY;
    }
    let mut boxed = json.0.into_boxed_slice();
    let len = boxed.len();
    let bytes = boxed.as_mut_ptr();
    std::mem::forget(boxed);
    FlareDrainAnswer { bytes, len }
}

/// Release an owned answer. The empty answer is safe to pass here.
///
/// # Safety
/// Pass the exact pointer and length returned by `flare_drain`, at most once,
/// and only after all borrows of its bytes have ended.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn flare_free(answer: FlareDrainAnswer) {
    if !answer.bytes.is_null() {
        // SAFETY: the caller returns the unchanged allocation and length once.
        drop(unsafe { Box::from_raw(slice_from_raw_parts_mut(answer.bytes, answer.len)) });
    }
}

struct AnswerBytes(Vec<u8>);

impl Write for AnswerBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let required = self.0.len().saturating_add(bytes.len());
        if required > MAX_ANSWER_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if required > self.0.capacity() {
            let capacity = (self.0.capacity() * 2)
                .max(1024)
                .max(required)
                .min(MAX_ANSWER_BYTES);
            self.0
                .try_reserve_exact(capacity - self.0.len())
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_buffer_shapes_and_deadlines_are_refused_before_dereference() {
        let path = b"/tmp";
        let vault = [0; 97];
        let absent = std::ptr::null();
        let dangling = std::ptr::dangling::<u8>();
        for (dir, dir_len, key, key_len, ms) in [
            (absent, path.len(), vault.as_ptr(), vault.len(), 1),
            (path.as_ptr(), path.len(), absent, vault.len(), 1),
            (dangling, usize::MAX, vault.as_ptr(), vault.len(), 1),
            (path.as_ptr(), path.len(), dangling, usize::MAX, 1),
            (dangling, path.len(), dangling, vault.len(), 0),
            (
                dangling,
                path.len(),
                dangling,
                vault.len(),
                MAX_DRAIN_MS + 1,
            ),
            (b"/\xff".as_ptr(), 2, vault.as_ptr(), vault.len(), 1),
            (
                c"/".as_ptr().cast::<u8>(),
                2,
                vault.as_ptr(),
                vault.len(),
                1,
            ),
        ] {
            // SAFETY: cases reaching a read supply real buffers for that read.
            let answer = unsafe { flare_drain(dir, dir_len, key, key_len, ms) };
            assert!(answer.bytes.is_null());
            assert_eq!(answer.len, 0);
            // SAFETY: returns ownership of the answer unchanged.
            unsafe { flare_free(answer) };
        }
    }

    #[test]
    fn unprovisioned_directory_returns_owned_no_account_json()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let path = root.path().to_str().ok_or("expected a UTF-8 temp path")?;
        // Synthetic vaults, not secret-store reads. Every encoding is
        // accepted even when the foreground app has not migrated yet.
        for (version, len) in [(1, 97), (2, 129), (4, 97)] {
            let mut vault = vec![0; len];
            vault[0] = version;
            // SAFETY: both buffers live for the call with the stated lengths.
            let answer = unsafe {
                flare_drain(
                    path.as_ptr(),
                    path.len(),
                    vault.as_ptr(),
                    vault.len(),
                    5_000,
                )
            };
            assert!(!answer.bytes.is_null());
            // SAFETY: the answer owns its bytes through the read and is freed once.
            let read = serde_json::from_slice::<serde_json::Value>(unsafe {
                slice::from_raw_parts(answer.bytes, answer.len)
            });
            unsafe { flare_free(answer) };
            assert_eq!(read?, serde_json::json!({ "status": "no_account" }));
            assert!(!root.path().join("flare.db").exists());
        }
        Ok(())
    }

    #[test]
    fn answer_limit_refuses_an_overflow_without_appending_partial_bytes() -> io::Result<()> {
        let mut out = AnswerBytes(vec![0; MAX_ANSWER_BYTES - 1]);
        assert_eq!(
            out.write(&[1, 2]).err().map(|err| err.kind()),
            Some(io::ErrorKind::InvalidData)
        );
        out.write_all(&[3])?;
        assert_eq!(out.0.last(), Some(&3));
        Ok(())
    }
}
