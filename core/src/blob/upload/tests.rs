//! Retry policy for resumable uploads (docs/guidelines/delivery.md D12).

use super::*;

#[test]
fn kept_progress_refusals_resume() {
    let refusal = |status, code: &str, retry_after| NetError::Refused {
        status,
        code: Some(code.to_owned()),
        retry_after,
    };
    for (status, code) in [
        (408, "piece_too_slow"),
        (422, "piece_ended_early"),
        (503, "server_stopping"),
    ] {
        assert_eq!(piece_refusal(&refusal(status, code, None)), Piece::Resume);
    }
    assert_eq!(
        piece_refusal(&refusal(422, "upload_offset_missing", None)),
        Piece::Failed
    );
    assert_eq!(
        piece_refusal(&refusal(409, "offset_mismatch", None)),
        Piece::Reread
    );
    assert_eq!(
        piece_refusal(&refusal(429, "rate_limited", Some(2))),
        Piece::Wait(2)
    );
    assert_eq!(
        piece_refusal(&refusal(429, "rate_limited", None)),
        Piece::Wait(1)
    );
}
