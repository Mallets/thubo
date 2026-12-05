use std::fmt;

use super::loom::{Arc, AtomicU8, Event as EventLib, Ordering, fence};

// Error types
const WAIT_ERR_STR: &str = "No notifier available";

/// Error returned when a wait operation fails because all notifiers have been dropped.
pub struct WaitError;

impl fmt::Display for WaitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl fmt::Debug for WaitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(WAIT_ERR_STR)
    }
}

impl std::error::Error for WaitError {}

const NOTIFY_ERR_STR: &str = "No waiter available";

/// Error returned when a notify operation fails because all waiters have been dropped.
pub struct NotifyError;

impl fmt::Display for NotifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl fmt::Debug for NotifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(NOTIFY_ERR_STR)
    }
}

impl std::error::Error for NotifyError {}

/// Internal shared state for the event notification mechanism.
struct EventInner {
    /// The underlying event listener for async notifications.
    event: EventLib,
    /// Atomic flag tracking event state (unset, ok, or error).
    flag: AtomicU8,
}

/// Event flag is unset (no notification pending).
const UNSET: u8 = 0;
/// Event flag is set (notification available).
const OK: u8 = 1 << 0;
/// Event flag indicates error (all notifiers/waiters dropped).
const ERR: u8 = 1 << 1;

/// Result of checking the event flag state.
#[repr(u8)]
enum EventCheck {
    /// No notification is pending.
    Unset = UNSET,
    /// A notification is available.
    Ok = OK,
    /// The event is in error state.
    Err = ERR,
}

/// Result of setting the event flag.
#[repr(u8)]
enum EventSet {
    /// Flag transitioned from UNSET to OK (waiters may need waking).
    NewlySet,
    /// Flag was already OK (no need to wake waiters again).
    AlreadySet,
    /// The event is in error state.
    Err,
}

impl EventInner {
    /// Checks and atomically clears the OK flag, returning the event state.
    #[inline]
    fn check(&self) -> EventCheck {
        // Read-only fast path: avoid an atomic RMW when already UNSET (e.g., on the
        // second check after `event.listen()`).
        let f = self.flag.load(Ordering::Acquire);
        if f == UNSET {
            return EventCheck::Unset;
        }
        if f & ERR != 0 {
            return EventCheck::Err;
        }

        let f = self.flag.fetch_and(!OK, Ordering::AcqRel);
        // Pairs with the SeqCst fence in `set()` so that if `set()` observed `OK`
        // before this `fetch_and` cleared it, the caller's subsequent re-check of
        // external state (e.g. ringbuffer `idx_w`) is guaranteed to see the notifier's
        // prior writes.
        fence(Ordering::SeqCst);
        if f & ERR != 0 {
            return EventCheck::Err;
        }
        if f == OK {
            return EventCheck::Ok;
        }
        EventCheck::Unset
    }

    /// Atomically sets the OK flag, returning whether the operation succeeded.
    #[inline]
    fn set(&self) -> EventSet {
        // Read-only fast path: when `OK` is already set (steady-state high throughput
        // where the waiter is active and not parked), avoid an atomic RMW so `flag`
        // remains Shared in L1 across all cores.
        //
        // The SeqCst fence pairs with `fetch_and(!OK, SeqCst)` in `check()` so a prior
        // data write by the notifier cannot be reordered past this load (preventing
        // Store-Buffering lost wakeups).
        fence(Ordering::SeqCst);
        let f = self.flag.load(Ordering::Relaxed);
        if f == OK {
            return EventSet::AlreadySet;
        }
        if f & ERR != 0 {
            return EventSet::Err;
        }

        let f = self.flag.fetch_or(OK, Ordering::AcqRel);
        if f & ERR != 0 {
            return EventSet::Err;
        }
        if f == OK {
            return EventSet::AlreadySet;
        }
        EventSet::NewlySet
    }

    /// Marks the event as errored (all notifiers or waiters dropped).
    fn err(&self) {
        self.flag.fetch_or(ERR, Ordering::AcqRel);
        self.event.notify(1);
    }
}

pub(crate) fn new() -> (Notifier, Waiter) {
    let inner = Arc::new(EventInner {
        event: EventLib::new(),
        flag: AtomicU8::new(UNSET),
    });
    (Notifier(inner.clone()), Waiter(inner))
}

#[repr(transparent)]
pub(crate) struct Notifier(Arc<EventInner>);

impl Notifier {
    #[inline]
    pub(crate) fn notify(&self) -> Result<(), NotifyError> {
        // Set the flag.
        match self.0.set() {
            EventSet::NewlySet => {
                // Use a fenced notification so the flag store and listener check
                // cannot be reordered (preventing Store-Buffering lost wakeups).
                self.0.event.notify_additional(1);
                Ok(())
            }
            EventSet::AlreadySet => Ok(()),
            EventSet::Err => Err(NotifyError),
        }
    }
}

impl Drop for Notifier {
    fn drop(&mut self) {
        self.0.err();
    }
}

#[repr(transparent)]
pub struct Waiter(Arc<EventInner>);

impl Waiter {
    #[inline]
    pub(crate) async fn wait(&self) -> Result<(), WaitError> {
        // Wait until the flag is set.
        loop {
            // Check the flag.
            match self.0.check() {
                EventCheck::Ok => return Ok(()),
                EventCheck::Unset => {}
                EventCheck::Err => return Err(WaitError),
            }

            // Actually wait for notification
            let listener = self.0.event.listen();

            match self.0.check() {
                EventCheck::Ok => return Ok(()),
                EventCheck::Unset => {}
                EventCheck::Err => return Err(WaitError),
            }

            listener.await;
        }
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        // The last Waiter has been dropped, close the event
        self.0.err();
    }
}

#[cfg(all(test, not(thubo_loom)))]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn test_basic_notify_wait() {
        // Notifier fires from a separate thread after a short delay; waiter blocks until woken.
        // The notifier is returned from the thread and dropped only after block_on completes,
        // preventing Notifier::drop from overwriting the OK flag with ERR before the waiter
        // can consume it.
        let (notifier, waiter) = new();

        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            notifier.notify().unwrap();
            notifier
        });

        pollster::block_on(waiter.wait()).unwrap();
        drop(t.join().unwrap()); // notifier dropped here, after wait() has already returned Ok
    }

    #[test]
    fn test_notify_before_wait() {
        // Flag is already set before wait() is called, so it returns on the first check.
        let (notifier, waiter) = new();

        notifier.notify().unwrap();

        pollster::block_on(waiter.wait()).unwrap();
    }

    #[test]
    fn test_drop_all_notifiers() {
        // Dropping the notifier sets the ERR flag; waiter should receive an error.
        let (notifier, waiter) = new();

        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            drop(notifier);
        });

        let result = pollster::block_on(waiter.wait());
        assert!(result.is_err());
        t.join().unwrap();
    }

    #[test]
    fn test_drop_all_waiters() {
        // Dropping the waiter causes notifier to return an error — fully synchronous.
        let (notifier, waiter) = new();

        drop(waiter);

        let result = notifier.notify();
        assert!(result.is_err());
    }

    #[test]
    fn test_notification_preserved() {
        // Notification is stored in the atomic flag; wait() returns immediately even
        // if polled long after notify() was called.
        let (notifier, waiter) = new();

        notifier.notify().unwrap();

        pollster::block_on(waiter.wait()).unwrap();
    }
}
