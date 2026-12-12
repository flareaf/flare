//! A PDF a host sends carries the pages its own core counted, read by path
//! before sealing; a protected or unreadable one is sent with none, never
//! refused, never decrypted (ARCHITECTURE.md §6; envelopes.md E2, E10).

use super::{Rig, file, sent_id};
use crate::agents::host::{HostFileInput, HostSource};
use crate::outcome::Roles;
use crate::support::eventually;

#[tokio::test]
async fn a_pdf_sent_by_path_carries_the_pages_core_counted() {
    let rig = Rig::start(
        Roles {
            send_files: true,
            ..Roles::default()
        },
        false,
    )
    .await;
    let (_, chat, sponsor_chat) = rig.private.clone();
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        (crate::support::pdf::pages(30), Some(30_i64)),
        (crate::support::pdf::encrypted(3), None),
        (b"%PDF-1.7\nnot really".to_vec(), None),
    ];
    for (index, (bytes, pages)) in cases.into_iter().enumerate() {
        let path = dir.path().join(format!("{index}.pdf"));
        std::fs::write(&path, &bytes).unwrap();
        let input = HostFileInput {
            source: HostSource::File(std::fs::File::open(&path).unwrap(), bytes.len() as u64),
            name: format!("report-{index}.pdf"),
            media_type: "application/pdf".into(),
            ..file(b"")
        };
        let message_id = sent_id(rig.host.host_file_send(&chat, input).await);
        let counted = eventually("the sponsor stores the PDF", || async {
            rig.sponsor.core.drain().await.ok()?;
            rig.sponsor
                .core
                .with_session(|s| {
                    Ok(s.store
                        .conn()
                        .query_row(
                            "SELECT page_count FROM attachments WHERE chat_id = ?1 AND message_id = ?2",
                            [sponsor_chat.as_str(), message_id.as_str()],
                            |row| row.get::<_, Option<i64>>(0),
                        )
                        .ok())
                })
                .await
                .unwrap()
        })
        .await;
        assert_eq!(counted, pages, "case {index}");
    }
}
