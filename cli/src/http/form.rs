//! Strict OAuth query and form fields (RFC 6749 §3; OAuth 2.1 PKCE;
//! docs/guidelines/app.md F4).

use std::collections::BTreeMap;

pub(super) fn parse(input: &[u8]) -> Option<BTreeMap<String, String>> {
    if input.is_empty() || input.len() > 32 * 1024 {
        return None;
    }
    let mut fields = BTreeMap::new();
    for part in input.split(|&byte| byte == b'&') {
        let split = part.iter().position(|&byte| byte == b'=')?;
        let key = decode(&part[..split])?;
        if key.is_empty()
            || fields.len() >= 24
            || fields.insert(key, decode(&part[split + 1..])?).is_some()
        {
            return None;
        }
    }
    Some(fields)
}

fn decode(input: &[u8]) -> Option<String> {
    let mut clear = Vec::with_capacity(input.len());
    let mut bytes = input.iter().copied();
    while let Some(byte) = bytes.next() {
        clear.push(match byte {
            b'+' => b' ',
            b'%' => (hex(bytes.next()?)? << 4) | hex(bytes.next()?)?,
            other => other,
        });
    }
    String::from_utf8(clear).ok()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth_inputs_have_one_utf8_value_per_decoded_key() {
        assert_eq!(
            parse(b"state=hello+world%2B%F0%9F%8C%B1")
                .and_then(|map| map.get("state").cloned())
                .as_deref(),
            Some("hello world+🌱")
        );
        for bad in [
            "state=ok&%73tate=second",
            "state=%F0",
            "state=%",
            "state=%GG",
            "state=ok&",
            "=x",
            "state",
        ] {
            assert!(parse(bad.as_bytes()).is_none(), "{bad}");
        }
    }
}
