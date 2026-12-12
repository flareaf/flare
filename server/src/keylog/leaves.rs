//! The log's leaves for anyone (docs/guidelines/keys.md K5, K6): a page, the frontier before it and the settled head.
//!
//! A page answers from the settled head and never past it. It is charged
//! by the leaves it holds, so a monitor that asks for the tail pays one
//! token and a full page pays for what it reads; no page is cached.

use super::log::{settled, signed, texts};
use crate::api::delivery::key_log::LeavesPage;
use crate::auth::tokens::b64;
use crate::error::{ApiError, ApiResult};
use crate::refusal;
use crate::state::AppState;

/// The most leaves a page holds, and how many it holds when `count` is
/// absent.
pub const MAX_PAGE: u64 = 1024;
/// How many leaves one token pays for.
pub const LEAVES_PER_TOKEN: u64 = 64;

/// `count` as a page takes it.
fn page_size(count: Option<u64>) -> ApiResult<u64> {
    let count = count.unwrap_or(MAX_PAGE);
    if !(1..=MAX_PAGE).contains(&count) {
        return Err(ApiError::Unprocessable(refusal::PAGE_SIZE));
    }
    Ok(count)
}

/// The tokens the page from `start` costs: one per 64 leaves it will
/// hold, at least 1. A leaf that settles between this read and the page's
/// can add to the page at most what `count` allows.
pub async fn cost(app: &AppState, start: u64, count: Option<u64>) -> ApiResult<u32> {
    let count = page_size(count)?;
    let size = app.store.log_size(settled(app)).await?;
    let held = size
        .checked_sub(start)
        .ok_or(ApiError::Unprocessable(refusal::START_BEYOND_LOG))?
        .min(count);
    let tokens = held.div_ceil(LEAVES_PER_TOKEN).max(1);
    u32::try_from(tokens).map_err(|_| ApiError::Internal("page cost"))
}

/// The leaves from `start`, at most `count`, up to the settled head, with
/// the frontier of `start` and that head.
pub async fn page(app: &AppState, start: u64, count: Option<u64>) -> ApiResult<LeavesPage> {
    let count = page_size(count)?;
    let as_of = settled(app);
    let page = app.store.log_page(as_of, start, count).await?;
    let page = page.ok_or(ApiError::Unprocessable(refusal::START_BEYOND_LOG))?;
    Ok(LeavesPage {
        start,
        leaves: page.leaves.iter().map(|leaf| b64(leaf)).collect(),
        frontier: texts(&page.frontier),
        head: signed(app, page.size, &page.root, as_of, &[])?,
    })
}
