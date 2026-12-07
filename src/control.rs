//! Requests that reach the listen loop from outside its thread, such as from
//! a signal: stop, and write a stats line now. A request sets a flag and
//! interrupts the loop's wait; the loop looks at the flags between turns.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// The flags, and how to interrupt the loop that reads them.
#[derive(Default)]
pub struct Control {
    stop: AtomicBool,
    report: AtomicBool,
    wake: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl Control {
    /// No request made, and no loop to interrupt yet.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            stop: AtomicBool::new(false),
            report: AtomicBool::new(false),
            wake: OnceLock::new(),
        }
    }

    /// Tells how to interrupt the loop's wait; called by the loop before its
    /// first turn. Only the first call counts. It interrupts that first wait
    /// once, so that a request made before this call is acted on at once
    /// rather than when the loop next has work.
    pub fn wake_with(&self, wake: impl Fn() + Send + Sync + 'static) {
        let _ = self.wake.set(Box::new(wake));
        if let Some(wake) = self.wake.get() {
            wake();
        }
    }

    /// Asks the loop to end.
    pub fn stop(&self) {
        self.request(&self.stop);
    }

    /// Asks the loop to write a stats line now.
    pub fn report(&self) {
        self.request(&self.report);
    }

    /// Returns whether the loop has been asked to end.
    pub fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Returns whether a stats line has been asked for since the last call.
    pub fn take_report(&self) -> bool {
        self.report.swap(false, Ordering::AcqRel)
    }

    fn request(&self, flag: &AtomicBool) {
        flag.store(true, Ordering::Release);
        if let Some(wake) = self.wake.get() {
            wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    use super::*;

    #[test]
    fn requests_set_flags_and_wake_the_loop() {
        let control = Control::new();
        control.report();
        assert!(control.take_report());
        assert!(!control.take_report());
        assert!(!control.stopping());

        let wakes = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&wakes);
        control.wake_with(move || {
            counted.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(wakes.load(Ordering::Relaxed), 1, "for requests made so far");
        control.wake_with(|| panic!("only the first way to wake counts"));
        control.report();
        control.stop();
        assert_eq!(wakes.load(Ordering::Relaxed), 4);
        assert!(control.take_report());
        assert!(control.stopping());
        assert!(control.stopping(), "stopping is for good");
    }
}
