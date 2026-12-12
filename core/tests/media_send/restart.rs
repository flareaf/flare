//! Attachment recovery through actual reservation, HEAD and PATCH traffic
//! (docs/guidelines/delivery.md D12–D13; envelopes.md E2).

use flare_core::blob::padme::sealed_len;

use super::fixture::{
    FILE_BYTES, HEAD, HeldPiece, MIB, PATCH, Pair, START, lost_piece, payload, progress,
};

#[tokio::test]
async fn upload_resumes_after_restart() {
    let pair = Pair::on(true).await;
    let (core, events) = pair.sender.open();
    let bytes = payload(2 * MIB + 7);
    let total = sealed_len(bytes.len() as u64);
    let transfer = pair.stage(&core, &bytes).await;
    let queued = pair
        .queue(&core, std::slice::from_ref(&transfer), "Resume")
        .await;
    let held = HeldPiece::after(&pair.proxy, 1);
    let runner = core.clone();
    let run = tokio::spawn(async move { runner.run().await });
    held.arrived().await;
    assert_eq!(
        progress(&events, &transfer),
        [(0, total), (MIB as u64, total)]
    );

    // Stop the process-equivalent sender before the second answer exists.
    // The proxy still gives those bytes to the cell, but never returns its ACK.
    run.abort();
    assert!(run.await.unwrap_err().is_cancelled());
    drop(core);
    held.release();
    lost_piece(&pair).await;

    let before = pair.upload_trace();
    let patches: Vec<_> = before.iter().filter_map(|row| row.upload_offset).collect();
    assert_eq!(patches, [0, MIB as u64]);
    assert_eq!(
        before
            .iter()
            .filter(|row| row.request.starts_with(START))
            .count(),
        1
    );
    assert!(before.last().unwrap().lost);

    let restarted = pair.sender.start();
    pair.received(&queued.id).await;
    pair.sent(&restarted.core, &queued.id).await;
    let trace = pair.upload_trace();
    let after = &trace[before.len()..];
    assert_eq!(
        after.len(),
        2,
        "resume must not reserve or upload any prefix twice"
    );
    assert!(after[0].request.starts_with(HEAD));
    assert!(after[1].request.starts_with(PATCH));
    assert_eq!(after[1].upload_offset, Some(2 * MIB as u64));
    assert_eq!(
        progress(&restarted.events, &transfer),
        [(2 * MIB as u64, total), (total, total)]
    );
}

#[tokio::test]
async fn first_upload_after_restart_starts_fresh() {
    let pair = Pair::on(true).await;
    let (core, _) = pair.sender.open(); // No runner may start a reservation.
    let transfer = pair.stage(&core, &payload(FILE_BYTES)).await;
    let queued = pair.queue(&core, &[transfer], "Start after restart").await;
    assert!(pair.upload_trace().is_empty());
    drop(core);

    let restarted = pair.sender.start();
    pair.received(&queued.id).await;
    pair.sent(&restarted.core, &queued.id).await;
    let trace = pair.upload_trace();
    assert!(trace.first().unwrap().request.starts_with(START));
    assert_eq!(
        trace
            .iter()
            .filter(|row| row.request.starts_with(START))
            .count(),
        1
    );
    assert_eq!(
        trace
            .iter()
            .filter_map(|row| row.upload_offset)
            .collect::<Vec<_>>(),
        [0]
    );
}
