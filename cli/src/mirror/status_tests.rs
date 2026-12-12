//! The status file's verdicts, its key set, its states, contact and the
//! first-seen baseline, the directory's mode and its mark
//! (docs/guidelines/mirror.md M2–M5).

use super::*;

const NOW: u64 = 100 * DAY;
const MINUTE: Duration = Duration::from_secs(60);

fn written(updated_at: u64, last_contact_at: Option<u64>) -> Status {
    Status {
        updated_at,
        last_contact_at,
        ..Status::new(NOW - 40 * DAY, None)
    }
}

#[test]
fn a_recent_write_after_recent_contact_is_fresh() {
    let status = written(NOW - 30, Some(NOW - 30));
    assert_eq!(staleness(NOW, &status, MINUTE), Verdict::Fresh);
}

#[test]
fn a_file_not_rewritten_for_three_intervals_is_stale() {
    let status = written(NOW - 181, Some(NOW - 181));
    assert_eq!(staleness(NOW, &status, MINUTE), Verdict::Stale);
}

#[test]
fn a_cleanly_stopped_mirror_is_not_reported_fresh() {
    let status = Status {
        state: MirrorState::Stopping,
        ..written(NOW - 10, Some(NOW - 10))
    };
    assert_eq!(staleness(NOW, &status, MINUTE), Verdict::Stopped);
}

#[test]
fn a_removed_mirror_is_removed_even_when_fresh_or_cut_off() {
    for last_contact_at in [Some(NOW - 10), Some(NOW - 31 * DAY)] {
        let status = Status {
            state: MirrorState::Removed,
            ..written(NOW - 10, last_contact_at)
        };
        assert_eq!(staleness(NOW, &status, MINUTE), Verdict::Removed);
    }
}

#[test]
fn contact_over_thirty_days_ago_is_a_gap() {
    let status = written(NOW - 31 * DAY, Some(NOW - 31 * DAY));
    assert_eq!(staleness(NOW, &status, MINUTE), Verdict::Gap);
    assert_eq!(status.gap_days(NOW), Some(31));
}

#[test]
fn a_running_mirror_that_stayed_offline_is_a_gap() {
    let status = written(NOW - 10, Some(NOW - 31 * DAY));
    assert_eq!(staleness(NOW, &status, MINUTE), Verdict::Gap);
}

#[test]
fn a_mirror_that_never_reached_its_cell_is_measured_from_its_first_run() {
    assert_eq!(
        staleness(NOW, &written(NOW - 10, None), MINUTE),
        Verdict::Gap
    );
    let started = Status::new(NOW - 10, None);
    assert_eq!(staleness(NOW, &started, MINUTE), Verdict::Fresh);
}

#[test]
fn a_restart_keeps_the_first_seen_baseline_and_the_last_contact() {
    let never = Status::new(NOW - 31 * DAY, None);
    let restarted = Status::new(NOW, Some(&never));
    assert_eq!(
        (restarted.started_at, restarted.since),
        (NOW, NOW - 31 * DAY)
    );
    assert_eq!(staleness(NOW, &restarted, MINUTE), Verdict::Gap);

    let reached = Status {
        last_contact_at: Some(NOW - DAY),
        ..never
    };
    let restarted = Status::new(NOW, Some(&reached));
    assert_eq!(restarted.last_contact_at, Some(NOW - DAY));
    assert_eq!(staleness(NOW, &restarted, MINUTE), Verdict::Fresh);
}

#[test]
fn contact_advances_only_online_and_after_the_gap_is_judged() {
    let mut status = written(NOW - 10, Some(NOW - 31 * DAY));
    // Connecting or offline: the process writes, the cell is not reached.
    assert_eq!(status.tick(NOW), Some(31));
    assert_eq!(status.last_contact_at, Some(NOW - 31 * DAY));
    // Online again: the days away are still reported once, then contact
    // moves on.
    status.connected = true;
    assert_eq!(status.tick(NOW + 1), Some(31));
    assert_eq!(status.last_contact_at, Some(NOW + 1));
    assert_eq!(status.tick(NOW + 2), None);
}

#[test]
fn the_file_holds_exactly_the_allowed_keys() {
    let json = serde_json::to_value(Status::new(NOW, None)).unwrap_or_default();
    let mut keys: Vec<&str> = json
        .as_object()
        .map(|object| object.keys().map(String::as_str).collect())
        .unwrap_or_default();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "chats",
            "connected",
            "devices",
            "last_contact_at",
            "last_event_at",
            "last_message_at",
            "since",
            "started_at",
            "state",
            "updated_at",
            "version",
        ]
    );
}

#[cfg(unix)]
#[test]
fn the_file_is_written_owner_only_and_read_back() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    assert_eq!(read(dir.path()).ok(), Some(None));
    let status = written(NOW - 30, Some(NOW - 60));
    write_atomic(dir.path(), &status).map_err(|_| "write")?;
    write_atomic(dir.path(), &status).map_err(|_| "rewrite")?;
    let mode = std::fs::metadata(dir.path().join(FILE))?
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(read(dir.path()).ok(), Some(Some(status)));
    Ok(())
}

#[test]
fn a_state_outside_the_four_is_refused() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let mut json = serde_json::to_value(Status::new(NOW, None))?;
    json["state"] = "online".into();
    std::fs::write(dir.path().join(FILE), serde_json::to_vec(&json)?)?;
    assert!(matches!(read(dir.path()), Ok(Some(status)) if status.state == MirrorState::Online));
    json["state"] = "Your friend says hello".into();
    std::fs::write(dir.path().join(FILE), serde_json::to_vec(&json)?)?;
    assert!(matches!(
        read(dir.path()),
        Err(Out::Error {
            code: "invalid",
            ..
        })
    ));
    Ok(())
}

#[test]
fn a_directory_is_marked_only_by_its_mark() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    assert!(!marked(dir.path()));
    mark(dir.path()).map_err(|_| "mark")?;
    mark(dir.path()).map_err(|_| "mark again")?;
    assert!(marked(dir.path()));
    let other = tempfile::tempdir()?;
    write_atomic(other.path(), &Status::new(NOW, None)).map_err(|_| "write")?;
    assert!(!marked(other.path()), "a status file alone is not a mirror");
    Ok(())
}

#[cfg(unix)]
#[test]
fn an_open_directory_is_exposed_and_an_owner_only_one_is_not()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))?;
    assert_eq!(exposed(dir.path()).ok(), Some(true));
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
    assert_eq!(exposed(dir.path()).ok(), Some(false));
    // One flare is about to make is made owner-only, so it is not.
    assert_eq!(exposed(&dir.path().join("new")).ok(), Some(false));
    Ok(())
}
