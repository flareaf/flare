//! `flare link`'s wait and QR (docs/guidelines/keys.md K8).

use super::*;

#[tokio::test]
async fn a_wait_of_zero_ends_at_once_with_expired() {
    let ended = until_offer(
        Duration::ZERO,
        || async {
            LinkOffer::Waiting {
                attempt_id: "a".into(),
                expires_at: 0,
            }
        },
        || tokio::time::sleep(Duration::from_secs(60)),
    )
    .await;
    assert!(matches!(
        ended,
        Err(Out::Error {
            code: "expired",
            ..
        })
    ));
}

#[tokio::test]
async fn a_foreign_server_says_to_choose_the_cell() {
    let ended = until_offer(
        Duration::from_secs(5),
        || async { LinkOffer::ForeignServer },
        || async {},
    )
    .await;
    assert!(
        matches!(ended, Err(Out::Error { code: "foreign_server", detail }) if detail.contains("--url"))
    );
}

#[test]
fn link_qr_for_a_fixed_link_matches_its_fixture() {
    let qr = terminal_qr("flare").unwrap_or_default();
    assert_eq!(qr, FIXTURE);
}

const FIXTURE: &str = "\
█████████████████████████████\n\
█████████████████████████████\n\
████ ▄▄▄▄▄ ████ ▀█ ▄▄▄▄▄ ████\n\
████ █   █ ██▀▀█▄█ █   █ ████\n\
████ █▄▄▄█ █▀  ▀ █ █▄▄▄█ ████\n\
████▄▄▄▄▄▄▄█▄▀▄▀ █▄▄▄▄▄▄▄████\n\
████▄█▀▄▀ ▄▀   ██▄▀▄██▀▀▀████\n\
████ █▀█  ▄ ▄▀█▀▄▄███▀▄▀▄████\n\
████▄██▄█▄▄█▀▀ ▀▄█▄▀ ▀█▄ ████\n\
████ ▄▄▄▄▄ █▀▄▄▀▀ █ ▀█▄▄█████\n\
████ █   █ █▀▀▄ ██▄ ▄▄█▀ ████\n\
████ █▄▄▄█ ██ ▀█▄▀▀█ ███▄████\n\
████▄▄▄▄▄▄▄█▄▄█▄▄██▄▄▄█▄█████\n\
█████████████████████████████\n\
▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀";
