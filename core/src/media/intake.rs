//! Stream attachment intake to ciphertext staging (docs/guidelines/envelopes.md E2,
//! docs/guidelines/delivery.md D11–D13; contracts/blob_stream.json).

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use hash::Hasher;
use zeroize::Zeroizing;

use super::strip::{Format, StripError, Stripper};
use super::{MAX_SEALED, MediaMeta};
use crate::blob::crypto::{Sealed, Sealer};
use crate::blob::padme::sealed_len;
use crate::codec::{new_id, random};

mod hash;
mod pdf;
pub(crate) use pdf::Described;

const MAX_CHUNK: usize = 1024 * 1024;
const MAX_INTAKES: usize = super::MAX_FILES * 3;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum IntakeError {
    TooLarge,
    Unknown,
    Offset { expected: u64 },
    Short,
    Unreadable,
    Failed,
}

#[derive(Default)]
pub(crate) struct Intakes(Mutex<HashMap<String, Intake>>);

struct Intake {
    chat_id: String,
    meta: MediaMeta,
    draft: bool,
    state: State,
    described: Described,
}

enum State {
    Pending(Box<Pending>),
    Ready {
        staged: Staged,
        sealed: Sealed,
        progressive: Option<Box<[u8]>>,
    },
}

#[derive(Clone, Copy)]
enum Input {
    Draft { strip: bool },
    Forwarded,
}

struct Pending {
    file: File,
    staged: Staged,
    sealer: Sealer,
    hasher: Hasher,
    stripper: Option<Stripper>,
    key: Zeroizing<[u8; 32]>,
    received: u64,
    sealed_len: u64,
}

/// Owns deletion until the attachment rows that refer to this file commit.
/// Keep this guard armed across the save and call `commit` only on success.
pub(crate) struct Staged {
    path: PathBuf,
    armed: bool,
}

impl Staged {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn commit(mut self) {
        self.armed = false;
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub(crate) struct Completed {
    pub(crate) transfer_id: String,
    pub(crate) sealed: Sealed,
    pub(crate) meta: MediaMeta,
    pub(crate) staged: Staged,
    pub(crate) described: Described,
    /// Group commitments over exactly `staged`'s ciphertext (E12).
    pub(crate) progressive: Option<Box<[u8]>>,
}

impl Intakes {
    /// `dir` is the account's staging directory; `meta` has been sanitized by Core.
    pub(crate) fn begin(
        &self,
        dir: &Path,
        chat_id: &str,
        meta: MediaMeta,
        strip: bool,
    ) -> Result<String, IntakeError> {
        self.begin_input(dir, chat_id, meta, Input::Draft { strip })
    }

    /// Trusted forwarding owns its staged copies separately from webview drafts.
    pub(crate) fn begin_copy(
        &self,
        dir: &Path,
        chat_id: &str,
        meta: MediaMeta,
    ) -> Result<String, IntakeError> {
        self.begin_input(dir, chat_id, meta, Input::Forwarded)
    }

    fn begin_input(
        &self,
        dir: &Path,
        chat_id: &str,
        meta: MediaMeta,
        input: Input,
    ) -> Result<String, IntakeError> {
        let length = sealed_len(meta.size);
        if length == 0 || length > MAX_SEALED {
            return Err(IntakeError::TooLarge);
        }
        let mut held = self.0.lock().map_err(|_| IntakeError::Failed)?;
        let draft = matches!(input, Input::Draft { .. });
        if draft
            && held
                .values()
                .filter(|entry| entry.draft)
                .nth(MAX_INTAKES - 1)
                .is_some()
        {
            return Err(IntakeError::Failed);
        }
        let transfer_id = new_id();
        if held.contains_key(&transfer_id) {
            return Err(IntakeError::Failed);
        }
        let path = dir.join(format!("{transfer_id}.sealed"));
        let format = if matches!(input, Input::Draft { strip: true }) {
            Format::for_type(&meta.media_type)
        } else {
            Format::None
        };
        let stripper = match format {
            Format::None => None,
            other => Some(Stripper::new(other)),
        };
        let key = Zeroizing::new(random());
        let sealer = Sealer::new(&key, random(), meta.size);
        fs::create_dir_all(dir).map_err(|_| IntakeError::Failed)?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;

            options.mode(0o600);
        }
        let file = options.open(&path).map_err(|_| IntakeError::Failed)?;
        let hasher = Hasher::new(&meta.media_type, length);
        held.insert(
            transfer_id.clone(),
            Intake {
                chat_id: chat_id.to_owned(),
                meta,
                draft,
                state: State::Pending(Box::new(Pending {
                    file,
                    staged: Staged { path, armed: true },
                    sealer,
                    hasher,
                    stripper,
                    key,
                    received: 0,
                    sealed_len: length,
                })),
                described: Described::default(),
            },
        );
        Ok(transfer_id)
    }

    pub(crate) fn put_chunk(
        &self,
        transfer_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, IntakeError> {
        let mut held = self.0.lock().map_err(|_| IntakeError::Failed)?;
        let intake = held.get_mut(transfer_id).ok_or(IntakeError::Unknown)?;
        let State::Pending(pending) = &mut intake.state else {
            return Err(IntakeError::Unknown);
        };
        if offset != pending.received {
            return Err(IntakeError::Offset {
                expected: pending.received,
            });
        }
        let result = pending.push(intake.meta.size, bytes);
        if result.is_err() {
            held.remove(transfer_id);
        }
        result
    }

    pub(crate) fn finish(&self, transfer_id: &str) -> Result<(), IntakeError> {
        let mut held = self.0.lock().map_err(|_| IntakeError::Failed)?;
        let intake = held.get(transfer_id).ok_or(IntakeError::Unknown)?;
        let State::Pending(pending) = &intake.state else {
            return Ok(());
        };
        if pending.received != intake.meta.size {
            return Err(IntakeError::Short);
        }
        let (
            id,
            Intake {
                chat_id,
                meta,
                draft,
                state,
                described,
            },
        ) = held.remove_entry(transfer_id).ok_or(IntakeError::Unknown)?;
        let State::Pending(pending) = state else {
            return Err(IntakeError::Unknown);
        };
        let state = pending.finish(meta.size)?;
        held.insert(
            id,
            Intake {
                chat_id,
                meta,
                draft,
                state,
                described,
            },
        );
        Ok(())
    }

    /// Atomically take the requested completed files for this chat, in input order.
    pub(crate) fn take(
        &self,
        chat_id: &str,
        transfer_ids: &[String],
    ) -> Result<Vec<Completed>, IntakeError> {
        let mut held = self.0.lock().map_err(|_| IntakeError::Failed)?;
        let mut seen = HashSet::with_capacity(transfer_ids.len());
        for id in transfer_ids {
            if !seen.insert(id)
                || !matches!(held.get(id), Some(intake)
                    if intake.chat_id == chat_id && matches!(&intake.state, State::Ready { .. })
                        && !intake.described.inspecting)
            {
                return Err(IntakeError::Unknown);
            }
        }
        transfer_ids
            .iter()
            .map(|id| match held.remove_entry(id) {
                Some((
                    transfer_id,
                    Intake {
                        meta,
                        state:
                            State::Ready {
                                staged,
                                sealed,
                                progressive,
                            },
                        described,
                        ..
                    },
                )) => Ok(Completed {
                    transfer_id,
                    sealed,
                    meta,
                    staged,
                    described,
                    progressive,
                }),
                _ => Err(IntakeError::Unknown),
            })
            .collect()
    }

    pub(crate) fn cancel(&self, transfer_id: &str) -> Result<(), IntakeError> {
        self.0
            .lock()
            .map_err(|_| IntakeError::Failed)?
            .remove(transfer_id)
            .map(drop)
            .ok_or(IntakeError::Unknown)
    }

    pub(crate) fn clear(&self) -> Result<(), IntakeError> {
        self.0.lock().map_err(|_| IntakeError::Failed)?.clear();
        Ok(())
    }

    /// Hold intake creation and removal still while sweeping. Serialize the sweep
    /// with `take` through the durable session lock; taken files are not listed here.
    pub(crate) fn with_staged_paths(
        &self,
        sweep: impl FnOnce(&HashSet<&Path>),
    ) -> Result<(), IntakeError> {
        let held = self.0.lock().map_err(|_| IntakeError::Failed)?;
        let paths = held
            .values()
            .map(|intake| match &intake.state {
                State::Pending(pending) => pending.staged.path(),
                State::Ready { staged, .. } => staged.path(),
            })
            .collect();
        sweep(&paths);
        Ok(())
    }
}

impl Pending {
    fn push(&mut self, size: u64, bytes: &[u8]) -> Result<u64, IntakeError> {
        if bytes.len() > MAX_CHUNK || bytes.len() as u64 > size - self.received {
            return Err(IntakeError::Failed);
        }
        if let Some(stripper) = &mut self.stripper {
            let mut plain = Zeroizing::new(bytes.to_vec());
            let (sealer, file, hasher) = (&mut self.sealer, &mut self.file, &mut self.hasher);
            stripper
                .feed(&mut plain, |piece| {
                    hasher
                        .write(file, &sealer.push(piece))
                        .map_err(|_| StripError::Write)
                })
                .map_err(|error| match error {
                    StripError::Malformed => IntakeError::Unreadable,
                    StripError::Write => IntakeError::Failed,
                })?;
        } else {
            let ciphertext = self.sealer.push(bytes);
            self.hasher.write(&mut self.file, &ciphertext)?;
        }
        self.received += bytes.len() as u64;
        Ok(self.received)
    }

    fn finish(self, plain_len: u64) -> Result<State, IntakeError> {
        let Self {
            mut file,
            staged,
            sealer,
            mut hasher,
            stripper,
            key,
            sealed_len,
            ..
        } = self;
        let sealed = (|| -> Result<_, IntakeError> {
            if let Some(stripper) = stripper {
                stripper.finish().map_err(|_| IntakeError::Unreadable)?;
            }
            let tail = sealer.finish().map_err(|_| IntakeError::Failed)?;
            hasher.write(&mut file, &tail)?;
            file.sync_all().map_err(|_| IntakeError::Failed)?;
            #[cfg(unix)]
            if let Some(dir) = staged.path().parent() {
                File::open(dir)
                    .and_then(|dir| dir.sync_all())
                    .map_err(|_| IntakeError::Failed)?;
            }
            Ok(hasher.seal(*key, plain_len, sealed_len))
        })();
        drop(file);
        let (sealed, progressive) = sealed?;
        Ok(State::Ready {
            staged,
            sealed,
            progressive,
        })
    }
}
