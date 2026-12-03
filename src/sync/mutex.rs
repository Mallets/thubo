use std::{
    cell::UnsafeCell,
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicU8, Ordering},
};

use event_listener::Event;

const UNLOCKED: u8 = 0;
const LOCKED: u8 = 1;
const CONTENDED: u8 = 2;

/// A lightweight async mutex optimized for the uncontended fast path.
///
/// Unlike `async_mutex::Mutex`, uncontended unlock performs a single
/// `compare_exchange(LOCKED, UNLOCKED, Release, Relaxed)` without a `SeqCst`
/// hardware fence or touching the `event_listener` state.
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
            // Mark contended so the current holder wakes us on unlock.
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
        self.event.notify(1);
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
