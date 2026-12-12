//! The client's progressive commitments against contracts/blob_stream.json
//! (docs/guidelines/envelopes.md E12): its group bounds, the nonce inside
//! group 0, each group's hash and the field it writes.

use flare_core::blob::crypto::Sealer;
use flare_core::blob::padme::sealed_len;
use flare_core::blob::segments::{Commitments, commitments, group_count, group_range};
use flare_core::codec::{b64url, sha256, unb64url};
use serde_json::Value;

pub fn check(contract: &Value) {
    let section = &contract["progressive_v1"];
    let cases = section["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 3);
    let key: [u8; 32] = (0..32).collect::<Vec<u8>>().try_into().unwrap();
    let nonce: [u8; 16] = (0xa0..=0xaf).collect::<Vec<u8>>().try_into().unwrap();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let n = case["plaintext_length"].as_u64().unwrap();
        let plain: Vec<u8> = (0..n).map(|i| (i % 251) as u8).collect();
        let mut sealer = Sealer::new(&key, nonce, n);
        let mut stream = Vec::new();
        for piece in plain.chunks(65_536) {
            stream.extend(sealer.push(piece));
        }
        stream.extend(sealer.finish().unwrap());
        let total = stream.len() as u64;
        assert_eq!(sealed_len(n), total, "{name}");
        assert_eq!(case["stream_length"].as_u64(), Some(total), "{name}");
        let groups = case["groups"].as_array().unwrap();
        assert_eq!(group_count(total), groups.len() as u64, "{name}");
        for (index, group) in groups.iter().enumerate() {
            let (start, end) = group_range(total, index as u64).unwrap();
            assert_eq!(group["start"].as_u64(), Some(start), "{name} {index}");
            assert_eq!(group["end"].as_u64(), Some(end), "{name} {index}");
            let bytes = &stream[start as usize..end as usize];
            assert_eq!(
                group["sha256"].as_str(),
                Some(b64url(&sha256(bytes)).as_str())
            );
        }
        // Group 0 begins with the stream nonce.
        assert_eq!(&stream[..16], nonce.as_slice(), "{name}");
        let field = case["progressive_v1"].as_str().unwrap();
        let made = commitments(&stream).unwrap();
        assert_eq!(made.encode(), field, "{name}");
        let read = Commitments::decode(field, total).unwrap();
        assert_eq!(
            read.as_bytes(),
            unb64url(field).unwrap().as_slice(),
            "{name}"
        );
    }
}
