//! Validate the bounded canvas JPEG and scrub metadata in place (E2, F2).

/// Canvas photos are 8-bit Huffman JPEGs. Bound their decoded dimensions,
/// require a complete image with no trailing payload, and discard all APP
/// and COM bytes rather than trusting metadata from either IPC or a peer.
pub(super) fn normalize(bytes: &mut [u8]) -> bool {
    if !bytes.starts_with(&[0xff, 0xd8]) {
        return false;
    }
    let mut at = 2;
    let mut components = 0;
    let mut quantized = false;
    let mut huffman = false;
    let mut scanned = false;
    let mut entropy = false;
    while at < bytes.len() {
        if entropy {
            let Some(marker) = bytes[at..].iter().position(|&byte| byte == 0xff) else {
                return false;
            };
            at += marker;
        }
        if bytes.get(at) != Some(&0xff) {
            return false;
        }
        at += 1;
        while bytes.get(at) == Some(&0xff) {
            at += 1;
        }
        let Some(&code) = bytes.get(at) else {
            return false;
        };
        let marker = at;
        at += 1;
        match code {
            0xd9 => return scanned && at == bytes.len(),
            0x00 | 0xd0..=0xd7 if entropy => continue,
            _ => entropy = false,
        }
        let Some(header) = bytes[at..].first_chunk::<2>() else {
            return false;
        };
        let len = usize::from(u16::from_be_bytes(*header));
        let Some(end) = at
            .checked_add(len)
            .filter(|&end| len >= 2 && end <= bytes.len())
        else {
            return false;
        };
        let payload = &mut bytes[at + 2..end];
        match code {
            0xc0 | 0xc2 if components == 0 => {
                let Some((&[8, y_hi, y_lo, x_hi, x_lo, n], rest)) =
                    payload.split_first_chunk::<6>()
                else {
                    return false;
                };
                let side = u16::from_be_bytes([y_hi, y_lo]);
                if !(1..=512).contains(&side)
                    || side != u16::from_be_bytes([x_hi, x_lo])
                    || !matches!(n, 1 | 3)
                    || rest.len() != usize::from(n) * 3
                {
                    return false;
                }
                components = n;
            }
            0xdb if payload.len() >= 65 => quantized = true,
            0xc4 if payload.len() >= 17 => huffman = true,
            0xdd if payload.len() == 2 => {}
            0xda if quantized && huffman && components != 0 => {
                let Some(&n) = payload.first() else {
                    return false;
                };
                if n == 0 || n > components || payload.len() != usize::from(n) * 2 + 4 {
                    return false;
                }
                scanned = true;
                entropy = true;
            }
            0xe0..=0xef | 0xfe => {
                payload.fill(0);
                bytes[marker] = 0xfe;
            }
            _ => return false,
        }
        at = end;
    }
    false
}

#[cfg(test)]
pub(super) mod tests;
