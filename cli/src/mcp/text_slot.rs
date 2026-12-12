//! The one attachment text a host keeps for paging: in memory only, for
//! five minutes from when it was read and never longer, evicted by a timer
//! at that deadline, and dropped at once when an authorization check fails.
//! Beside it, the offsets each attachment's windows reported, which are
//! sizes rather than text, so a harness resumes only where it was told it
//! could (ARCHITECTURE.md §6; docs/guidelines/agents.md A4, A12).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use flare_core::agents::host::HostAttachmentText;
use tokio::time::{Instant, sleep_until};

/// An attachment's text is kept for paging at most this long.
const TEXT_KEPT: Duration = Duration::from_secs(5 * 60);
/// Issued offsets are remembered for this many attachments, the least
/// recently issued forgotten first.
const KEEP_KEYS: usize = 64;
/// And this many offsets for each, the oldest forgotten first: a returned
/// `next_offset` works until 4,096 newer ones of the same attachment, or
/// 64 other attachments read since, were issued.
const KEEP_OFFSETS: usize = 4096;

/// Which attachment: conversation, message and index.
pub(super) type TextKey = (String, String, u32);

struct Kept<T> {
    key: TextKey,
    read: Arc<T>,
    until: Instant,
    generation: u64,
}

/// Generic only so its timing can be tested without a core text.
pub(super) struct TextSlots<T = HostAttachmentText> {
    kept: Arc<Mutex<Option<Kept<T>>>>,
    generation: Mutex<u64>,
    issued: Mutex<VecDeque<(TextKey, VecDeque<usize>)>>,
    /// [`TEXT_KEPT`]; shorter only in tests.
    kept_for: Duration,
}

impl<T> Default for TextSlots<T> {
    fn default() -> Self {
        Self {
            kept: Arc::default(),
            generation: Mutex::default(),
            issued: Mutex::default(),
            kept_for: TEXT_KEPT,
        }
    }
}

impl<T: Send + Sync + 'static> TextSlots<T> {
    /// The text kept for `key`, if it is still within its deadline.
    pub(super) fn get(&self, key: &TextKey) -> Option<Arc<T>> {
        let mut kept = self.kept.lock().ok()?;
        if kept
            .as_ref()
            .is_some_and(|slot| Instant::now() >= slot.until)
        {
            *kept = None;
        }
        kept.as_ref()
            .filter(|slot| slot.key == *key)
            .map(|slot| Arc::clone(&slot.read))
    }

    /// Keeps a freshly read text in place of any other, until a deadline
    /// fixed now; a timer evicts it then.
    pub(super) fn keep(&self, key: TextKey, read: Arc<T>) {
        let Ok(mut counter) = self.generation.lock() else {
            return;
        };
        *counter += 1;
        let generation = *counter;
        drop(counter);
        let until = Instant::now() + self.kept_for;
        if let Ok(mut kept) = self.kept.lock() {
            *kept = Some(Kept {
                key,
                read,
                until,
                generation,
            });
        }
        let kept = Arc::downgrade(&self.kept);
        tokio::spawn(async move {
            sleep_until(until).await;
            if let Some(kept) = kept.upgrade()
                && let Ok(mut kept) = kept.lock()
                && kept
                    .as_ref()
                    .is_some_and(|slot| slot.generation == generation)
            {
                *kept = None;
            }
        });
    }

    pub(super) fn forget(&self) {
        if let Ok(mut kept) = self.kept.lock() {
            *kept = None;
        }
    }

    /// Whether a window of `key` reported `offset` as where the next starts.
    pub(super) fn issued(&self, key: &TextKey, offset: usize) -> bool {
        self.issued.lock().is_ok_and(|issued| {
            issued
                .iter()
                .any(|(known, offsets)| known == key && offsets.contains(&offset))
        })
    }

    /// Remembers that a window of `key` reported `offset`.
    pub(super) fn issue(&self, key: &TextKey, offset: usize) {
        let Ok(mut issued) = self.issued.lock() else {
            return;
        };
        let entry = match issued.iter().position(|(known, _)| known == key) {
            Some(at) => issued.remove(at),
            None => None,
        };
        let (key, mut offsets) = entry.unwrap_or_else(|| (key.clone(), VecDeque::new()));
        if let Some(at) = offsets.iter().position(|known| *known == offset) {
            offsets.remove(at);
        } else if offsets.len() == KEEP_OFFSETS {
            offsets.pop_front();
        }
        offsets.push_back(offset);
        issued.push_back((key, offsets));
        if issued.len() > KEEP_KEYS {
            issued.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn key(message: &str) -> TextKey {
        ("chat".into(), message.into(), 0)
    }

    #[tokio::test]
    async fn kept_text_leaves_at_its_deadline_whatever_the_hits() {
        let slots = TextSlots::<String> {
            kept_for: Duration::from_millis(300),
            ..TextSlots::default()
        };
        slots.keep(key("a"), Arc::new("text".into()));
        tokio::time::sleep(Duration::from_millis(200)).await;
        // A hit before the deadline does not move it.
        assert!(slots.get(&key("a")).is_some());
        tokio::time::sleep(Duration::from_millis(200)).await;
        // The timer evicted it, before any lookup.
        assert!(slots.kept.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn only_reported_offsets_are_issued_and_forgetting_drops_the_text() {
        let slots = TextSlots::<String>::default();
        slots.keep(key("a"), Arc::new("text".into()));
        slots.issue(&key("a"), 4096);
        assert!(slots.issued(&key("a"), 4096));
        assert!(!slots.issued(&key("a"), 1));
        assert!(!slots.issued(&key("b"), 4096));
        slots.forget();
        assert!(slots.get(&key("a")).is_none());
        // Offsets are sizes, not text: they outlive the text.
        assert!(slots.issued(&key("a"), 4096));
    }

    #[test]
    fn the_latest_offset_works_at_capacity() {
        let slots = TextSlots::<String>::default();
        for offset in 1..=KEEP_OFFSETS + 10 {
            slots.issue(&key("a"), offset);
        }
        assert!(slots.issued(&key("a"), KEEP_OFFSETS + 10));
        assert!(slots.issued(&key("a"), 11));
        assert!(!slots.issued(&key("a"), 10), "the oldest went first");
        // Reissuing an older continuation refreshes its place, not its
        // cardinality. New windows must evict the next-oldest instead.
        slots.issue(&key("a"), 11);
        slots.issue(&key("a"), KEEP_OFFSETS + 11);
        assert!(slots.issued(&key("a"), 11));
        assert!(!slots.issued(&key("a"), 12));
        slots.issue(&key("a"), 13);
        slots.issue(&key("a"), KEEP_OFFSETS + 12);
        assert!(slots.issued(&key("a"), 13));
        assert!(!slots.issued(&key("a"), 14));
        for message in 0..KEEP_KEYS {
            slots.issue(&key(&format!("m{message}")), 1);
        }
        assert!(!slots.issued(&key("a"), KEEP_OFFSETS + 10));
        assert!(slots.issued(&key("m0"), 1));
    }
}
