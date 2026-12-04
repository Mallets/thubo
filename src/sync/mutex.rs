use std::{
    cell::UnsafeCell,
    collections::VecDeque,
    future::Future,
    ops::{Deref, DerefMut},
    pin::Pin,
    sync::{
        Mutex as StdMutex,
        atomic::{AtomicU8, Ordering},
    },
    task::{Context, Poll, Waker},
};

const UNLOCKED: u8 = 0;
const LOCKED: u8 = 1;
const CONTENDED: u8 = 2;

struct WaiterEntry {
    id: u64,
    waker: Waker,
}

struct WaiterQueue {
    next_id: u64,
    /// FIFO queue of waiting tasks not yet granted ownership.
    queue: VecDeque<WaiterEntry>,
    /// ID of the waiter that has been directly handed ownership, waiting to be polled.
    granted_id: Option<u64>,
}

/// A lightweight, strictly FIFO-fair, cancellation-safe async mutex optimized for
/// the uncontended fast path.
///
/// - **Uncontended fast path**: `try_lock()` and `Drop` perform a single
///   `compare_exchange` (`UNLOCKED <-> LOCKED`) with no `SeqCst` hardware fence
///   and without touching the waiter queue.
/// - **Contended slow path**: ownership is handed off directly to the head of a
///   FIFO waiter queue while keeping `state == CONTENDED`, preventing newcomers
///   from barging via `try_lock()` and waking only one waiter per unlock.
/// - **Cancellation safety**: dropping a `LockFuture` removes its entry from the
///   queue, or forwards ownership to the next waiter if already granted.
pub(crate) struct FastMutex<T> {
    state: AtomicU8,
    waiters: StdMutex<WaiterQueue>,
    value: UnsafeCell<T>,
}

// SAFETY: `FastMutex` enforces mutual exclusion on `value`, matching `std::sync::Mutex`.
unsafe impl<T: Send> Send for FastMutex<T> {}
unsafe impl<T: Send> Sync for FastMutex<T> {}

impl<T> FastMutex<T> {
    pub(crate) const fn new(value: T) -> Self {
        Self {
            state: AtomicU8::new(UNLOCKED),
            waiters: StdMutex::new(WaiterQueue {
                next_id: 0,
                queue: VecDeque::new(),
                granted_id: None,
            }),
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
    pub(crate) fn lock(&self) -> LockFuture<'_, T> {
        LockFuture {
            mutex: self,
            waiter_id: None,
        }
    }

    /// Hands ownership directly to the next FIFO waiter, or resets `state` to
    /// `UNLOCKED` if no waiters remain. Returns the `Waker` to wake outside the lock.
    fn handoff_locked(&self, q: &mut WaiterQueue) -> Option<Waker> {
        if let Some(head) = q.queue.pop_front() {
            // Keep `self.state == CONTENDED` so newcomers cannot barge via `try_lock()`.
            q.granted_id = Some(head.id);
            Some(head.waker)
        } else {
            q.granted_id = None;
            self.state.store(UNLOCKED, Ordering::Release);
            None
        }
    }

    #[cold]
    fn unlock_contended(&self) {
        let waker = {
            let mut q = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
            self.handoff_locked(&mut q)
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

pub(crate) struct LockFuture<'a, T> {
    mutex: &'a FastMutex<T>,
    waiter_id: Option<u64>,
}

impl<'a, T> Future for LockFuture<'a, T> {
    type Output = FastMutexGuard<'a, T>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Some(id) = self.waiter_id {
            let mut q = self.mutex.waiters.lock().unwrap_or_else(|e| e.into_inner());
            if q.granted_id == Some(id) {
                q.granted_id = None;
                self.waiter_id = None;
                // If no other waiters remain, downgrade to LOCKED so our upcoming drop
                // can take the lock-free fast path.
                if q.queue.is_empty() {
                    self.mutex.state.store(LOCKED, Ordering::Release);
                }
                return Poll::Ready(FastMutexGuard { mutex: self.mutex });
            }
            if let Some(entry) = q.queue.iter_mut().find(|e| e.id == id) {
                entry.waker.clone_from(cx.waker());
            }
            return Poll::Pending;
        }

        // First poll: try the uncontended fast path before taking the waiter lock.
        if let Some(guard) = self.mutex.try_lock() {
            return Poll::Ready(guard);
        }

        let mut q = self.mutex.waiters.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match self.mutex.state.load(Ordering::Acquire) {
                UNLOCKED => {
                    // Only acquire immediately if nobody else is queued or granted.
                    if q.queue.is_empty()
                        && q.granted_id.is_none()
                        && self
                            .mutex
                            .state
                            .compare_exchange(UNLOCKED, LOCKED, Ordering::Acquire, Ordering::Relaxed)
                            .is_ok()
                    {
                        return Poll::Ready(FastMutexGuard { mutex: self.mutex });
                    }
                }
                LOCKED => {
                    // Upgrade LOCKED -> CONTENDED so the holder enters `unlock_contended()`.
                    if self
                        .mutex
                        .state
                        .compare_exchange(LOCKED, CONTENDED, Ordering::Acquire, Ordering::Relaxed)
                        .is_err()
                    {
                        continue;
                    }
                    let id = q.next_id;
                    q.next_id = q.next_id.wrapping_add(1);
                    q.queue.push_back(WaiterEntry {
                        id,
                        waker: cx.waker().clone(),
                    });
                    self.waiter_id = Some(id);
                    return Poll::Pending;
                }
                CONTENDED => {
                    let id = q.next_id;
                    q.next_id = q.next_id.wrapping_add(1);
                    q.queue.push_back(WaiterEntry {
                        id,
                        waker: cx.waker().clone(),
                    });
                    self.waiter_id = Some(id);
                    return Poll::Pending;
                }
                _ => unreachable!(),
            }
        }
    }
}

impl<T> Drop for LockFuture<'_, T> {
    fn drop(&mut self) {
        let Some(id) = self.waiter_id.take() else {
            return;
        };
        let waker = {
            let mut q = self.mutex.waiters.lock().unwrap_or_else(|e| e.into_inner());
            if q.granted_id == Some(id) {
                // We were handed ownership and then cancelled before polling:
                // forward ownership to the next FIFO waiter (or unlock if empty).
                self.mutex.handoff_locked(&mut q)
            } else {
                q.queue.retain(|e| e.id != id);
                None
            }
        };
        if let Some(waker) = waker {
            waker.wake();
        }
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
    async fn fifo_ordering_and_no_barging() {
        let mutex = Arc::new(FastMutex::new(Vec::<usize>::new()));
        let guard = mutex.lock().await;

        let mut handles = Vec::new();
        for i in 0..8 {
            let m = mutex.clone();
            handles.push(tokio::spawn(async move {
                let mut g = m.lock().await;
                g.push(i);
            }));
            // Give each task a chance to enqueue in order.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Release lock: direct handoff must prevent `try_lock()` from barging past waiters.
        drop(guard);
        assert!(
            mutex.try_lock().is_none(),
            "try_lock() must not barge past queued waiters"
        );

        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(*mutex.lock().await, (0..8).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn cancellation_forwards_ownership() {
        let mutex = Arc::new(FastMutex::new(0usize));
        let guard = mutex.lock().await;

        let m1 = mutex.clone();
        let t1 = tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_millis(10), m1.lock()).await;
        });

        tokio::time::sleep(Duration::from_millis(2)).await;

        let m2 = mutex.clone();
        let t2 = tokio::spawn(async move {
            let mut g = m2.lock().await;
            *g += 1;
        });

        t1.await.unwrap();
        drop(guard);

        tokio::time::timeout(Duration::from_secs(1), t2)
            .await
            .expect("t2 must be woken despite t1 cancellation")
            .unwrap();
        assert_eq!(*mutex.lock().await, 1);
    }

    #[tokio::test]
    async fn granted_waiter_dropped_before_poll_forwards_ownership() {
        use std::{
            future::Future,
            task::{Context, Poll, Waker},
        };

        let mutex = FastMutex::new(0usize);
        let guard = mutex.lock().await;

        let mut f1 = Box::pin(mutex.lock());
        let mut f2 = Box::pin(mutex.lock());
        let mut cx = Context::from_waker(Waker::noop());

        // Enqueue f1 then f2.
        assert!(matches!(f1.as_mut().poll(&mut cx), Poll::Pending));
        assert!(matches!(f2.as_mut().poll(&mut cx), Poll::Pending));

        // Release guard -> ownership is handed directly to f1 (not yet polled).
        drop(guard);
        assert!(mutex.try_lock().is_none());

        // Drop f1 without polling it -> must forward ownership directly to f2.
        drop(f1);
        assert!(mutex.try_lock().is_none());

        // f2 must now immediately acquire the lock.
        let mut g2 = match f2.as_mut().poll(&mut cx) {
            Poll::Ready(g) => g,
            Poll::Pending => panic!("f2 should have been granted ownership after f1 was dropped"),
        };
        *g2 = 42;
        drop(g2);

        assert_eq!(*mutex.try_lock().unwrap(), 42);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_stress_mutual_exclusion() {
        const TASKS: usize = 8;
        const ITERS: usize = 5_000;
        let mutex = Arc::new(FastMutex::new(0usize));

        let mut handles = Vec::with_capacity(TASKS);
        for _ in 0..TASKS {
            let m = mutex.clone();
            handles.push(tokio::spawn(async move {
                for _ in 0..ITERS {
                    let mut g = m.lock().await;
                    *g += 1;
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(*mutex.lock().await, TASKS * ITERS);
    }
}
