//! Synchronization primitives that switch to `loom` under `--cfg thubo_loom`.

#[cfg(not(thubo_loom))]
pub(crate) use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering, fence},
};

#[cfg(thubo_loom)]
pub(crate) use loom::sync::{
    Arc,
    atomic::{AtomicU8, Ordering, fence},
};

#[cfg(not(thubo_loom))]
mod inner {
    use event_listener::{Event as EventLib, EventListener, IntoNotification};

    #[repr(transparent)]
    pub(crate) struct Event(EventLib);

    impl Event {
        #[inline]
        pub(crate) fn new() -> Self {
            Self(EventLib::new())
        }

        #[inline]
        pub(crate) fn listen(&self) -> EventListener {
            self.0.listen()
        }

        #[inline]
        pub(crate) fn notify_additional(&self, n: usize) {
            self.0.notify(n.additional());
        }

        #[inline]
        pub(crate) fn notify(&self, n: usize) {
            self.0.notify(n);
        }
    }
}

#[cfg(thubo_loom)]
mod inner {
    use std::{
        future::Future,
        pin::Pin,
        task::{Context, Poll, Waker},
    };

    use loom::sync::Mutex;

    /// Minimal Loom-backed stand-in for `event_listener::Event`.
    pub(crate) struct Event {
        state: Mutex<State>,
    }

    struct State {
        next_id: usize,
        waiters: Vec<(usize, bool, Option<Waker>)>,
    }

    impl Event {
        pub(crate) fn new() -> Self {
            Self {
                state: Mutex::new(State {
                    next_id: 0,
                    waiters: Vec::new(),
                }),
            }
        }

        pub(crate) fn listen(&self) -> Listener<'_> {
            let mut s = self.state.lock().unwrap();
            let id = s.next_id;
            s.next_id += 1;
            s.waiters.push((id, false, None));
            Listener { event: self, id }
        }

        pub(crate) fn notify_additional(&self, n: usize) {
            self.notify(n);
        }

        pub(crate) fn notify(&self, n: usize) {
            let mut to_wake = Vec::new();
            {
                let mut s = self.state.lock().unwrap();
                let mut rem = n;
                for (_, notified, waker) in s.waiters.iter_mut() {
                    if rem == 0 {
                        break;
                    }
                    if !*notified {
                        *notified = true;
                        rem -= 1;
                        if let Some(w) = waker.take() {
                            to_wake.push(w);
                        }
                    }
                }
            }
            for w in to_wake {
                w.wake();
            }
        }
    }

    pub(crate) struct Listener<'a> {
        event: &'a Event,
        id: usize,
    }

    impl Future for Listener<'_> {
        type Output = ();

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            let mut s = self.event.state.lock().unwrap();
            if let Some((_, notified, waker)) = s.waiters.iter_mut().find(|(id, _, _)| *id == self.id) {
                if *notified {
                    return Poll::Ready(());
                }
                *waker = Some(cx.waker().clone());
            }
            Poll::Pending
        }
    }

    impl Drop for Listener<'_> {
        fn drop(&mut self) {
            let mut s = self.event.state.lock().unwrap();
            if let Some(pos) = s.waiters.iter().position(|(id, _, _)| *id == self.id) {
                s.waiters.swap_remove(pos);
            }
        }
    }
}

pub(crate) use inner::Event;
