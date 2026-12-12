//! Authenticated payload rejection cases (contracts/blob_stream.json;
//! docs/guidelines/envelopes.md E1).

use super::*;

#[test]
fn blob_streams_reject_invalid_authenticated_payloads() -> Result<(), BlobError> {
    let key = [9; 32];
    // One byte of body: either too short for the declared length or nonzero padding.
    for (case, (length, body, last)) in [(2_u64, 0, true), (0, 1, true), (1, 7, false)]
        .into_iter()
        .enumerate()
    {
        let nonce = [case as u8; STREAM_NONCE];
        let mut payload = [0; LENGTH + 1];
        payload[..LENGTH].copy_from_slice(&length.to_be_bytes());
        payload[LENGTH] = body;
        let tag = cipher(&key, &nonce)
            .encrypt_in_place_detached(&chunk_nonce(0, last), b"", &mut payload)
            .map_err(|_| BlobError::Tampered)?;
        let mut stream = nonce.to_vec();
        stream.extend_from_slice(&payload);
        stream.extend_from_slice(&tag);
        assert_eq!(open_bytes(&stream, &key), Err(BlobError::Tampered));
    }
    Ok(())
}
