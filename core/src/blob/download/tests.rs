//! A sealed stream opens only to its exact advertised length (docs/guidelines/delivery.md D11; docs/guidelines/envelopes.md E1).

use super::*;

#[test]
fn a_padded_stream_must_open_to_the_exact_advertised_length() -> Result<(), BlobError> {
    let (sealed, bytes) = crypto::seal_with(&[7; 32], b"abc")?;
    let mut blob = BlobRef {
        blob_id: "test".to_owned(),
        key: sealed.key,
        digest: None,
        plain_len: 3,
    };
    assert_eq!(open_memory(&blob, &bytes)?, b"abc");
    blob.plain_len = 4;
    assert_eq!(padme::sealed_len(blob.plain_len), sealed.sealed_len);
    assert_eq!(open_memory(&blob, &bytes), Err(BlobError::Tampered));
    Ok(())
}
