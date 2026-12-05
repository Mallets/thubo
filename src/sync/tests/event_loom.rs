use loom::{
    future::block_on,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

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

#[test]
fn loom_store_buffering_pre_notified() {
    loom::model(|| {
        let (notifier, waiter) = event::new();
        let data = Arc::new(AtomicUsize::new(0));

        // Pre-set OK (steady-state high throughput where flag is already OK).
        notifier.notify().unwrap();

        let data_p = data.clone();
        let t = thread::spawn(move || {
            data_p.store(1, Ordering::Release);
            notifier.notify().unwrap();
            notifier
        });

        block_on(async {
            while data.load(Ordering::Acquire) == 0 {
                waiter.wait().await.unwrap();
            }
        });

        drop(t.join().unwrap());
    });
}

#[test]
fn loom_store_buffering_unset() {
    loom::model(|| {
        let (notifier, waiter) = event::new();
        let data = Arc::new(AtomicUsize::new(0));

        let data_p = data.clone();
        let t = thread::spawn(move || {
            data_p.store(1, Ordering::Release);
            notifier.notify().unwrap();
            notifier
        });

        block_on(async {
            while data.load(Ordering::Acquire) == 0 {
                waiter.wait().await.unwrap();
            }
        });

        drop(t.join().unwrap());
    });
}

#[test]
fn loom_two_notifiers_store_buffering() {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(2);
    builder.check(|| {
        let (notifier, waiter) = event::new();
        let notifier = Arc::new(notifier);
        let d1 = Arc::new(AtomicUsize::new(0));
        let d2 = Arc::new(AtomicUsize::new(0));

        let n1 = notifier.clone();
        let d1_p = d1.clone();
        let t1 = thread::spawn(move || {
            d1_p.store(1, Ordering::Release);
            n1.notify().unwrap();
        });

        let n2 = notifier.clone();
        let d2_p = d2.clone();
        let t2 = thread::spawn(move || {
            d2_p.store(1, Ordering::Release);
            n2.notify().unwrap();
        });

        block_on(async {
            while d1.load(Ordering::Acquire) == 0 || d2.load(Ordering::Acquire) == 0 {
                waiter.wait().await.unwrap();
            }
        });

        t1.join().unwrap();
        t2.join().unwrap();
        drop(notifier);
    });
}
