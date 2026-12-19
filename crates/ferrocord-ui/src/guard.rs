//! Keeps our panics out of the app. Every hook body runs through [`guarded`];
//! after the first panic the overlay switches itself off and the hooks only
//! forward to the app's own code.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::log::log;

static BROKEN: AtomicBool = AtomicBool::new(false);

/// Whether a hook body has panicked. From then on nothing of ours runs.
pub fn broken() -> bool {
    BROKEN.load(Ordering::Relaxed)
}

/// Runs `f`, catching a panic so it can't unwind into the app. Returns `None`
/// if it panicked, or if an earlier call did and `f` wasn't run.
pub fn guarded<T>(what: &str, f: impl FnOnce() -> T) -> Option<T> {
    if broken() {
        return None;
    }
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(value) => Some(value),
        Err(_) => {
            BROKEN.store(true, Ordering::Relaxed);
            log!("{what} panicked; the overlay is off until the app restarts");
            None
        }
    }
}
