//! Blob size buckets: contracts/blob_stream.json and docs/guidelines/delivery.md D11, D13.

pub(crate) const STREAM_NONCE: usize = 16;
pub(crate) const LENGTH: usize = 8;
pub(crate) const CHUNK: usize = 65_536;
pub(crate) const TAG: usize = 16;
pub(crate) const SEALED_CHUNK: usize = CHUNK + TAG;

/// The same Padmé rounding as the cell's upload-length check.
pub fn padme(length: u64) -> u64 {
    if length < 2 {
        return length;
    }
    let e = 63 - length.leading_zeros();
    let s = 32 - e.leading_zeros();
    let mask = (1u64 << (e - s)) - 1;
    length.saturating_add(mask) & !mask
}

/// Total stream bytes, or zero if the padded size does not fit in `u64`.
pub fn sealed_len(plain_len: u64) -> u64 {
    let Some(payload) = plain_len.checked_add(LENGTH as u64) else {
        return 0;
    };
    let overhead = STREAM_NONCE as u64 + payload.div_ceil(CHUNK as u64) * TAG as u64;
    let Some(minimum) = payload.checked_add(overhead) else {
        return 0;
    };
    let mut length = padme(minimum);
    if length < minimum {
        return 0;
    }
    // A non-full final chunk must have at least one byte besides its tag.
    while (1..=TAG as u64).contains(&((length - STREAM_NONCE as u64) % SEALED_CHUNK as u64)) {
        let bumped = padme(length + 1);
        if bumped <= length {
            return 0;
        }
        length = bumped;
    }
    length
}

pub(crate) fn chunks(sealed_len: u64) -> u64 {
    (sealed_len - STREAM_NONCE as u64).div_ceil(SEALED_CHUNK as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padme_matches_cell() {
        for (length, padded) in [
            (1, 1),
            (9, 10),
            (100, 104),
            (1_000, 1_024),
            (65_577, 67_584),
            (1_000_000, 1_015_808),
            (104_857_600, 104_857_600),
        ] {
            assert_eq!(padme(length), padded, "{length}");
        }
    }

    #[test]
    fn sealed_lengths_match_contract() {
        for (plain, sealed) in [
            (0, 40),
            (100, 144),
            (65_536, 67_584),
            (100_000, 100_352),
            (150_000, 151_552),
        ] {
            assert_eq!(sealed_len(plain), sealed, "{plain}");
        }
        // The first rounding would leave a final chunk containing only its tag.
        assert_eq!(sealed_len(8_190 * 65_536 - 8), 528 * 1_048_576);
        assert_eq!(sealed_len(u64::MAX), 0);
    }
}
