//! Whether mining is paused: set through the API (`PATCH /api/v0/miner`, via
//! the scheduler) or by a board's own control, such as the Avalon Mini 3's
//! touch pad. One flag, so both see the same state and either can resume.
//!
//! Boards that can switch their hashboards off (the Avalon Mini 3) do so while
//! it is set. The scheduler does not yet stop handing out work, so other boards
//! keep hashing.

use std::sync::atomic::{AtomicBool, Ordering};

static PAUSED: AtomicBool = AtomicBool::new(false);

/// Whether mining is paused.
pub fn is_paused() -> bool {
    PAUSED.load(Ordering::SeqCst)
}

/// Pause (`true`) or resume (`false`) mining.
pub fn set_paused(paused: bool) {
    PAUSED.store(paused, Ordering::SeqCst);
}
