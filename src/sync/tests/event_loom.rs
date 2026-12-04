use loom::{future::block_on, thread};

use crate::sync::event;

#[test]
fn loom_notify_wait_concurrent() {
    loom::model(|| {
        let (notifier, waiter) = event::new();

        let t = thread::spawn(move || {
            notifier.notify().unwrap();
            notifier
        });

        block_on(waiter.wait()).unwrap();
        drop(t.join().unwrap());
    });
}

#[test]
fn loom_notify_twice_wait_concurrent() {
    loom::model(|| {
        let (notifier, waiter) = event::new();

        let t = thread::spawn(move || {
            notifier.notify().unwrap();
            notifier.notify().unwrap();
            notifier
        });

        block_on(waiter.wait()).unwrap();
        drop(t.join().unwrap());
    });
}

#[test]
fn loom_drop_notifier_wakes_waiter() {
    loom::model(|| {
        let (notifier, waiter) = event::new();

        let t = thread::spawn(move || {
            drop(notifier);
        });

        let res = block_on(waiter.wait());
        assert!(res.is_err());
        t.join().unwrap();
    });
}

#[test]
fn loom_drop_waiter_concurrent_with_notify() {
    loom::model(|| {
        let (notifier, waiter) = event::new();

        let t = thread::spawn(move || {
            drop(waiter);
        });

        // Either succeeds before drop or observes NotifyError after drop; must not panic/hang.
        let _ = notifier.notify();
        t.join().unwrap();
    });
}

#[test]
fn loom_notify_then_drop_notifier() {
    loom::model(|| {
        let (notifier, waiter) = event::new();

        let t = thread::spawn(move || {
            notifier.notify().unwrap();
            drop(notifier);
        });

        // Waiter must terminate cleanly with either Ok(()) or Err(WaitError), never hang.
        let _ = block_on(waiter.wait());
        t.join().unwrap();
    });
}
