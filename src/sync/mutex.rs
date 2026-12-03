use std::{
    cell::UnsafeCell,
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicU8, Ordering},
};

use event_listener::Event;

const UNLOCKED: u8 = 0;
const LOCKED: u8 = 1;
const CONTENDED: u8 = 2;

/// A lightweight, cancellation-safe async mutex optimized for the uncontended fast path.
///
/// Uncontended unlock performs a single `compare_exchange(LOCKED, UNLOCKED, Release, Relaxed)`
/// without a `SeqCst` hardware fence or touching `event_listener` state.
pub(crate) struct FastMutex<T> {
    state: AtomicU8,
    event: Event,
    value: UnsafeCell<T>,
}

// SAFETY: `FastMutex` enforces mutual exclusion on `value`, matching `std::sync::Mutex`.
unsafe impl<T: Send> Send for FastMutex<T> {}
unsafe impl<T: Send> Sync for FastMutex<T> {}

impl<T> FastMutex<T> {
    pub(crate) const fn new(value: T) -> Self {
        Self {
            state: AtomicU8::new(UNLOCKED),
            event: Event::new(),
            value: UnsafeCell::new(value),
        }
    }

    #[inline(always)]
    pub(crate) fn try_lock(&self) -> Option<FastMutexGuard<'_, T>> {
        if self
            .state
            .compare_exchange(UNLOCKED, LOCKED, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            Some(FastMutexGuard { mutex: self })
        } else {
            None
        }
    }

    #[cold]
    pub(crate) async fn lock(&self) -> FastMutexGuard<'_, T> {
        loop {
            if let Some(guard) = self.try_lock() {
                return guard;
            }
            let listener = self.event.listen();
            // Mark contended so the current holder wakes waiters on unlock.
            match self
                .state
                .compare_exchange(LOCKED, CONTENDED, Ordering::Acquire, Ordering::Acquire)
            {
                Ok(_) | Err(CONTENDED) => {
                    listener.await;
                }
                Err(UNLOCKED) => {
                    // Holder released right before we marked contended; acquire with
                    // CONTENDED in case other waiters are also queued.
                    if self
                        .state
                        .compare_exchange(UNLOCKED, CONTENDED, Ordering::Acquire, Ordering::Relaxed)
                        .is_ok()
                    {
                        return FastMutexGuard { mutex: self };
                    }
                }
                _ => unreachable!(),
            }
        }
    }

    #[cold]
    fn unlock_contended(&self) {
        self.state.store(UNLOCKED, Ordering::Release);
        // Wake all listeners so cancelling/dropping a woken waiter can never lose a wakeup.
        self.event.notify(usize::MAX);
    }
}

pub(crate) struct FastMutexGuard<'a, T> {
    mutex: &'a FastMutex<T>,
}

impl<T> Deref for FastMutexGuard<'_, T> {
    type Target = T;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        // SAFETY: Holding the guard guarantees exclusive access.
        unsafe { &*self.mutex.value.get() }
    }
}

impl<T> DerefMut for FastMutexGuard<'_, T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: Holding the guard guarantees exclusive access.
        unsafe { &mut *self.mutex.value.get() }
    }
}

impl<T> Drop for FastMutexGuard<'_, T> {
    #[inline(always)]
    fn drop(&mut self) {
        if self
            .mutex
            .state
            .compare_exchange(LOCKED, UNLOCKED, Ordering::Release, Ordering::Relaxed)
            .is_err()
        {
            self.mutex.unlock_contended();
        }
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use std::{sync::Arc, time::Duration};

    use super::FastMutex;

    #[tokio::test]
    async fn cancellation_does_not_lose_wakeup() {
        let mutex = Arc::new(FastMutex::new(0usize));
        let guard = mutex.lock().await;

        let m1 = mutex.clone();
        let t1 = tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_millis(10), m1.lock()).await;
        });

        let m2 = mutex.clone();
        let t2 = tokio::spawn(async move {
            let mut g = m2.lock().await;
            *g += 1;
        });

        // Wait until t1 has timed out and been cancelled while t2 is still waiting.
        t1.await.unwrap();
        drop(guard);

        tokio::time::timeout(Duration::from_secs(1), t2)
            .await
            .expect("t2 must be woken despite t1 cancellation")
            .unwrap();
        assert_eq!(*mutex.lock().await, 1);
    }
}
