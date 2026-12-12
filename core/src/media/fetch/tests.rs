//! A host's saves: calls for one attachment take turns at its resumable
//! part, and an idle part goes within the hour unless a download holds it
//! (docs/guidelines/delivery.md D12, D13; envelopes.md E2).

use std::error::Error;
use std::fs::{File, FileTimes};

use super::*;

fn idle(path: &Path, for_secs: u64) -> Result<(), Box<dyn Error>> {
    std::fs::write(path, b"ciphertext")?;
    let at = SystemTime::now()
        .checked_sub(Duration::from_secs(for_secs))
        .ok_or("a past time")?;
    File::options()
        .write(true)
        .open(path)?
        .set_times(FileTimes::new().set_modified(at))?;
    Ok(())
}

fn active(path: &Path) -> Result<bool, Box<dyn Error>> {
    Ok(ACTIVE.lock().map_err(|_| "the registry")?.contains(path))
}

#[tokio::test]
async fn saves_of_one_attachment_take_turns_and_leave_nothing_behind() -> Result<(), Box<dyn Error>>
{
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("one.sealed");
    let other = dir.path().join("other.sealed");
    let first = Turn::take(&path).await.map_err(|_| "a turn")?;
    let waiting = tokio::spawn({
        let path = path.clone();
        async move { Turn::take(&path).await.is_ok() }
    });
    // Another attachment never waits for this one.
    drop(Turn::take(&other).await.map_err(|_| "its own turn")?);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiting.is_finished());
    drop(first);
    assert!(waiting.await?);
    assert!(!active(&path)? && !active(&other)?);
    Ok(())
}

#[tokio::test]
async fn an_idle_part_goes_within_the_hour_unless_a_download_holds_it() -> Result<(), Box<dyn Error>>
{
    let dir = tempfile::tempdir()?;
    let at = |name: &str| dir.path().join(name);
    idle(&at("idle.sealed.part"), 2 * 3_600)?;
    idle(&at("fresh.sealed.part"), 60)?;
    idle(&at("held.sealed.part"), 2 * 3_600)?;
    idle(&at("crashed.sealed"), 2 * 3_600)?;
    let turn = Turn::take(&at("held.sealed")).await.map_err(|_| "a turn")?;
    sweep(dir.path());
    assert!(!at("idle.sealed.part").exists());
    assert!(!at("crashed.sealed").exists());
    assert!(at("fresh.sealed.part").exists());
    assert!(at("held.sealed.part").exists());
    drop(turn);
    sweep(dir.path());
    assert!(!at("held.sealed.part").exists());
    assert!(at("fresh.sealed.part").exists());
    Ok(())
}

#[tokio::test]
async fn a_cancelled_wait_leaves_its_part_to_the_sweep() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let whole = dir.path().join("left.sealed");
    let part = dir.path().join("left.sealed.part");
    idle(&part, 2 * 3_600)?;
    let holder = Turn::take(&whole).await.map_err(|_| "a turn")?;
    // A second save waits, then its caller goes away mid-wait.
    let waiting = tokio::spawn({
        let whole = whole.clone();
        async move { Turn::take(&whole).await.is_ok() }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    waiting.abort();
    let _ = waiting.await;
    sweep(dir.path());
    assert!(part.exists(), "the holder's part is kept");
    drop(holder);
    assert!(!active(&whole)?, "nobody holds it once both are gone");
    sweep(dir.path());
    assert!(!part.exists());
    // Claimed again before the sweep looks, it is kept.
    idle(&part, 2 * 3_600)?;
    let again = Turn::take(&whole).await.map_err(|_| "a turn")?;
    sweep(dir.path());
    assert!(part.exists());
    drop(again);
    Ok(())
}
