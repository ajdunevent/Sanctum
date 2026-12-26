//! Work that a restart would cut off, such as a device command or a
//! notification still being shown.

use std::cell::Cell;
use std::time::Duration;

const POLL: Duration = Duration::from_secs(1);

thread_local! {
    static RUNNING: Cell<usize> = const { Cell::new(0) };
}

/// The work lasts until this is dropped.
#[must_use]
pub struct Activity(());

pub fn begin() -> Activity {
    RUNNING.set(RUNNING.get() + 1);
    Activity(())
}

impl Drop for Activity {
    fn drop(&mut self) {
        RUNNING.set(RUNNING.get() - 1);
    }
}

pub fn is_idle() -> bool {
    RUNNING.get() == 0
}

/// Returns once nothing has run for `polls` seconds in a row.
pub async fn idle(polls: u32) {
    let mut quiet = 0;
    while quiet < polls {
        glib::timeout_future(POLL).await;
        quiet = if is_idle() { quiet + 1 } else { 0 };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_once_every_activity_ended() {
        assert!(is_idle());
        let first = begin();
        let second = begin();
        drop(first);
        assert!(!is_idle());
        drop(second);
        assert!(is_idle());
    }
}
