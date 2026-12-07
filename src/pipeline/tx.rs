use std::{
    cmp,
    ops::{Deref, DerefMut},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering},
    },
    time::Duration,
};

use async_mutex::{Mutex, MutexGuard};
use crossbeam_utils::CachePadded;
use ringbuffer_spsc::{RingBufferReader, RingBufferWriter, ringbuffer};
use thiserror::Error;

use super::LOCAL_EPOCH;
use crate::{
    buffers::{
        BoxBuf, Bytes,
        reader::Reader,
        writer::{BacktrackableWriter, DidntWrite, HasWriter, Writer},
    },
    codec::{LCodec, ThuboCodec, WCodec},
    protocol::{
        BatchSize, CongestionControl, FragmentHeader, FragmentKind, FrameHeader, Message, MessageBody, MessageHeader,
        Priority, QoS, SeqNum,
    },
    sync::{Notifier, Waiter, event},
};

// AtomicBackoff
struct AtomicBackoff(AtomicU64);

impl AtomicBackoff {
    const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    #[inline]
    fn clear(&self) {
        self.0.store(0, Ordering::Release);
    }

    /// Publishes a newly started pending batch with `Release` ordering.
    #[inline]
    fn set(&self, first_write_us: u64, bytes: BatchSize) {
        // Ensure the stored value is always non-zero while a batch is pending in `current`.
        let ts = first_write_us.max(1);
        self.0
            .store((ts << BatchSize::BITS) | (bytes as u64), Ordering::Release);
    }

    /// Updates the pending payload length on subsequent appends with `Relaxed` ordering:
    /// the consumer only reads the integer metadata and acquires the queue mutex before
    /// touching `current`.
    #[inline]
    fn update(&self, first_write_us: u64, bytes: BatchSize) {
        let ts = first_write_us.max(1);
        self.0
            .store((ts << BatchSize::BITS) | (bytes as u64), Ordering::Relaxed);
    }

    #[inline]
    fn is_pending(&self) -> bool {
        self.0.load(Ordering::Acquire) != 0
    }

    #[inline]
    fn load(&self) -> Option<(BatchSize, Duration)> {
        let value = self.0.load(Ordering::Acquire);
        if value == 0 {
            return None;
        }
        let bytes = value as BatchSize;
        let microseconds = value >> BatchSize::BITS;
        let first_write = Duration::from_micros(microseconds);
        Some((bytes, first_write))
    }
}

// Read-mostly global flags packed into `StageIn::state` (`AtomicU16`),
// kept on a separate cache line from `AtomicBackoff` so producer fast-path loads
// never collide with producer `backoff` stores or consumer `backoff` loads.
const STATE_CONGESTED: u16 = 1 << 0; // bits 0..3
const STATE_FLUSH: u16 = 1 << Priority::NUM; // bits 4..7
const STATE_DISABLED: u16 = STATE_FLUSH << Priority::NUM; // bit 8
const STATE_CLOSED: u16 = STATE_DISABLED << 1; // bit 9

#[inline]
const fn state_congested(p: Priority) -> u16 {
    STATE_CONGESTED << (p as u16)
}

#[inline]
const fn state_flush(p: Priority) -> u16 {
    STATE_FLUSH << (p as u16)
}

// WriteBatch
#[derive(Debug)]
pub(crate) struct WriteBatchHeap {
    pub(crate) frame: BoxBuf,
    pub(crate) fragment: Bytes,
    pub(crate) qos: QoS,
    pub(crate) drop: Option<Arc<AtomicBool>>,
}

#[derive(Debug)]
pub(crate) struct WriteBatch(Box<WriteBatchHeap>);

impl Deref for WriteBatch {
    type Target = WriteBatchHeap;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for WriteBatch {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl WriteBatch {
    const BATCH_LEN: usize = BatchSize::MAX.to_le_bytes().len();

    fn alloc(capacity: BatchSize) -> Self {
        let inner = WriteBatchHeap {
            frame: BoxBuf::with_capacity(Self::BATCH_LEN + capacity as usize),
            fragment: Bytes::new(),
            qos: QoS::DEFAULT,
            drop: None,
        };
        let mut s = WriteBatch(Box::new(inner));
        s.clear(); // Reserve space for frame length
        s
    }

    #[inline]
    pub(crate) fn frame_payload_len(&self) -> BatchSize {
        (self.frame.len() - Self::BATCH_LEN) as BatchSize
    }

    pub(crate) fn len(&self) -> BatchSize {
        let len = self.frame.len() - Self::BATCH_LEN + self.fragment.len();
        len as BatchSize
    }

    fn write_len(&mut self) {
        let len = self.len();
        let mut writer = self.frame.as_mut_slice().writer();
        writer.write_exact(&len.to_le_bytes()).unwrap();
    }

    fn clear(&mut self) {
        self.frame.clear();
        self.fragment.clear();
        self.drop = None;

        // Reserve space for frame length
        let mut writer = self.frame.writer();
        writer.write_exact(&(0 as BatchSize).to_le_bytes()).unwrap();
    }
}

/// Errors that can occur when sending a message through the transmission
/// pipeline.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum SendError {
    /// Message was dropped due to congestion control policy.
    ///
    /// This error occurs when:
    /// 1. The message uses [`CongestionControl::Drop`] mode (best-effort delivery)
    /// 2. The priority level for this message is currently congested
    ///
    /// When congestion is detected, messages configured with drop semantics are
    /// immediately discarded to prevent backpressure and maintain low latency.
    /// The sender marks the priority level as congested after this error
    /// occurs.
    ///
    /// Messages using [`CongestionControl::Block`] mode will never receive this
    /// error - they will wait for available capacity instead.
    #[error("Message was dropped due to congestion control policy")]
    Dropped,

    /// Timed out accessing the queue or waiting for an available batch to be refilled.
    ///
    /// This error indicates that the sender could not acquire a write batch
    /// within the configured timeout period. This typically means:
    /// - Another thread is sending a large message and keeping the lock on the queue
    /// - Network transmission is slower than message production rate: the refill stage is empty
    ///
    /// After this timeout, the priority level is marked as congested.
    /// Subsequent messages with [`CongestionControl::Drop`] will be
    /// immediately dropped without waiting for a batch.
    ///
    /// This is a backpressure signal indicating the application should reduce
    /// its send rate for this priority level.
    #[error("Timed out accessing the queue or waiting for an available batch")]
    Timeout,

    /// Message encoding failed during serialization.
    ///
    /// This error occurs when the codec fails to serialize a message into
    /// the batch buffer. This typically indicates a batch size too small.
    #[error("Message encoding failed during serialization")]
    EncodingFailed,

    /// The transmission pipeline has been closed.
    ///
    /// This error occurs when the receiving end of the pipeline (the consumer)
    /// has been dropped or explicitly closed, making it impossible to send
    /// further messages. Once closed, all subsequent send attempts will fail
    /// with this error.
    ///
    /// Common causes:
    /// - The network connection was closed
    /// - The receiver task was terminated
    /// - The pipeline is shutting down
    ///
    /// This is typically a terminal error - the pipeline cannot be reopened
    /// and a new connection must be established to continue sending messages.
    #[error("Pipeline closed - receiver has been dropped")]
    Closed,

    /// An internal error occurred during message processing.
    ///
    /// This error indicates a bug in the pipeline implementation and should
    /// not occur under normal circumstances. If you encounter this error,
    /// please report it as a bug.
    #[error("Message was dropped due to an internal error. This is a bug.")]
    Internal,
}

struct SeqNumPool {
    /// Sequence number generator for reliable (Block) messages.
    reliable: SeqNum,
    /// Sequence number generator for best-effort (Drop) messages.
    best_effort: SeqNum,
    /// Fragment ID generator for fragmenting oversized messages.
    frag_id: SeqNum,
}

impl SeqNumPool {
    fn new() -> Self {
        Self {
            reliable: SeqNum::new(0),
            best_effort: SeqNum::new(0),
            frag_id: SeqNum::new(0),
        }
    }
}

struct StageInPrio {
    // State
    seq_num: SeqNumPool,
    first_write_us: u64,
    // In-progress batch being filled before pushing to `ringbuf_inout_w`
    current: Option<WriteBatch>,
    // Out
    ringbuf_inout_w: RingBufferWriter<CachePadded<WriteBatch>>,
    // Refill (cold: only accessed on `push_slow` when acquiring a fresh batch;
    // boxed so `Mutex<StageInPrio>` fits within a single 128 B cache line)
    stage_refill: Box<StageRefill>,
}

impl StageInPrio {
    fn flush(&mut self, backoff: &AtomicBackoff) -> bool {
        if let Some(batch) = self.current.take() {
            let res = self.ringbuf_inout_w.push(CachePadded::new(batch));
            debug_assert!(res.is_none());
            backoff.clear();
            true
        } else {
            false
        }
    }

    /// Attempts to append `msg` to the currently pending non-empty batch if its
    /// congestion control matches.
    ///
    /// Returns:
    /// - `Some(true)` if the message was appended and the batch was committed (needs notify)
    /// - `Some(false)` if the message was appended and remains pending
    /// - `None` if no matching non-empty batch is pending or `msg` does not fit
    #[inline(always)]
    fn try_append(
        &mut self,
        msg: &Bytes,
        config: &PushConfig,
        backoff: &AtomicBackoff,
        flush: impl FnOnce() -> bool,
    ) -> Option<bool> {
        let first_write_us = self.first_write_us;
        let batch = self.current.as_mut()?;
        if batch.qos.congestion_control() != config.qos.congestion_control() {
            return None;
        }

        let codec = ThuboCodec::new();
        let mut writer = batch.frame.writer();
        let mark = writer.mark();
        if codec.write(&mut writer, msg).is_err() {
            writer.rewind(mark);
            return None;
        }

        if config.qos.express() || flush() {
            let batch = self.current.take().unwrap();
            let res = self.ringbuf_inout_w.push(CachePadded::new(batch));
            debug_assert!(res.is_none());
            backoff.clear();
            Some(true)
        } else {
            backoff.update(first_write_us, batch.frame_payload_len());
            Some(false)
        }
    }

    async fn push(
        &mut self,
        msg: &Bytes,
        config: &PushConfig,
        start: &mut Option<Duration>,
        backoff: &AtomicBackoff,
        notify: impl Fn() -> Result<(), SendError>,
        flush: impl Fn() -> bool,
    ) -> Result<bool, SendError> {
        // Extract QoS parameters from config
        let congestion_control = config.qos.congestion_control();
        let express = config.qos.express();

        // Drop flags for fragments
        let mut drop_flag: Option<Arc<AtomicBool>> = None;

        // === STEP 1: Append to existing frame (optimization) ===
        if let Some(committed) = self.try_append(msg, config, backoff, &flush) {
            if committed {
                notify()?;
            }
            return Ok(false);
        }

        // Flush any existing batch that was full or had different congestion control.
        if self.flush(backoff) {
            notify()?;
        }

        /// Macro to pull a fresh empty batch from the refill stage (waiting if empty).
        macro_rules! pull_fresh_batch {
            () => {
                loop {
                    if let Some(mut batch) = self.stage_refill.pull() {
                        batch.qos = config.qos;
                        batch.drop = drop_flag.clone();
                        break batch;
                    }

                    // No batch available, wait with timeout
                    let df = drop_flag.as_ref();

                    macro_rules! set_congested {
                        () => {{
                            df.inspect(|df| df.store(true, Ordering::Relaxed));
                        }};
                    }

                    // The push deadline is captured lazily: the fast path
                    // (batch available) never pays for a clock read.
                    let start = *start.get_or_insert_with(|| LOCAL_EPOCH.elapsed());
                    let timeout = LOCAL_EPOCH
                        .elapsed()
                        .checked_sub(start)
                        .and_then(|elapsed| config.timeout.checked_sub(elapsed))
                        .ok_or(SendError::Timeout)
                        .inspect_err(|_| set_congested!())?
                        .min(config.timeout_batch);
                    tokio::time::timeout(timeout, self.stage_refill.can_refill.wait())
                        .await
                        .map_err(|_| SendError::Timeout)
                        .inspect_err(|_| set_congested!())?
                        .map_err(|_| SendError::Dropped)
                        .inspect_err(|_| set_congested!())?;
                }
            };
        }

        macro_rules! commit_batch {
            ($batch:expr) => {{
                let res = self.ringbuf_inout_w.push(CachePadded::new($batch));
                debug_assert!(res.is_none());
                notify()?;
            }};
        }

        // Acquire a fresh serialization batch
        let mut batch = pull_fresh_batch!();

        // Initialize the codec for serialization
        let codec = ThuboCodec::new();

        // === STEP 2: Create new frame on fresh batch ===
        //
        // Select the appropriate sequence number generator based on congestion control.
        // Best-effort and reliable messages use independent sequence number counters to
        // avoid head-of-line blocking between different QoS levels.
        let seq_num_gen = match congestion_control {
            CongestionControl::Drop => &mut self.seq_num.best_effort,
            CongestionControl::Block => &mut self.seq_num.reliable,
        };

        // Generate the next sequence number and create frame header
        let seq_num = seq_num_gen.next();
        let mut thubo = Message::new(
            MessageHeader::new(config.qos, seq_num),
            MessageBody::Frame(FrameHeader::new()),
        );

        // Try to serialize frame header + message on the fresh batch
        {
            let mut writer = batch.frame.writer();
            let mark = writer.mark();
            let mut encode = || {
                codec.write(&mut writer, &thubo)?;
                codec.write(&mut writer, msg)?;
                seq_num_gen.set(thubo.header.seq_num);
                Ok::<(), DidntWrite>(())
            };
            match encode() {
                Ok(()) => {
                    if express || flush() {
                        commit_batch!(batch);
                        return Ok(false);
                    } else {
                        let first_write_us = LOCAL_EPOCH.elapsed().as_micros() as u64;
                        self.first_write_us = first_write_us;
                        backoff.set(first_write_us, batch.frame_payload_len());
                        self.current = Some(batch);
                        return Ok(true);
                    }
                }
                Err(_) => {
                    // Even a fresh batch can't hold this message - it must be fragmented
                    writer.rewind(mark);
                }
            }
        }

        // === STEP 3: Message fragmentation ===
        //
        // If we've reached this point, the message is too large to fit in a single batch
        // even when the batch is empty. We must fragment it across multiple batches.
        //
        // Fragmentation process:
        // 1. Generate a unique fragment ID to track all fragments of this message
        // 2. Create a First fragment with the total message length
        // 3. Stream message data into fragments, creating More fragments as needed
        // 4. Mark the final fragment as Last
        //
        // Each fragment is sent immediately to maintain ordering and avoid buffering
        // large messages in memory.
        {
            drop_flag = Some(Arc::new(AtomicBool::new(false)));
            batch.drop = drop_flag.clone();

            // Generate a unique fragment ID to track all fragments belonging to this message
            let frag_id = self.seq_num.frag_id.increment();

            // Create the First fragment header, which includes the total message length
            // so the receiver can pre-allocate the reassembly buffer
            thubo.body = MessageBody::Fragment(FragmentHeader::new(FragmentKind::First, frag_id));

            let mut reader = msg.reader();
            let encode_first = |batch: &mut WriteBatch, reader: &mut crate::buffers::BytesReader<'_>| {
                let mut writer: &mut BoxBuf = batch.frame.writer();
                codec
                    .write(&mut writer, &thubo)
                    .map_err(|_| SendError::EncodingFailed)?;
                codec
                    .write(&mut writer, msg.len())
                    .map_err(|_| SendError::EncodingFailed)?;
                reader
                    .read_chunks(writer.remaining(), |chunk| {
                        batch.fragment.push(chunk);
                    })
                    .map_err(|_| SendError::EncodingFailed)?;
                Ok::<(), SendError>(())
            };
            if let Err(e) = encode_first(&mut batch, &mut reader) {
                self.stage_refill.discard(batch);
                return Err(e);
            }

            // Commit the sequence number and send the first fragment immediately
            seq_num_gen.set(thubo.header.seq_num);
            commit_batch!(batch);

            // Generate sequence number for the next fragment
            thubo.header.seq_num = seq_num_gen.next();

            // Continue fragmenting until all message data has been sent
            while reader.can_read() {
                // Acquire a batch for this fragment
                batch = pull_fresh_batch!();

                let encode_next =
                    |batch: &mut WriteBatch, reader: &mut crate::buffers::BytesReader<'_>, thubo: &mut Message| {
                        let mut writer: &mut BoxBuf = batch.frame.writer();

                        // Start with a More fragment (may be upgraded to Last below)
                        thubo.body = MessageBody::Fragment(FragmentHeader::new(FragmentKind::More, frag_id));

                        // Determine if this will be the last fragment by comparing available space
                        // with remaining data
                        let header_len = codec.w_len(&*thubo);
                        let w_capacity = writer
                            .remaining()
                            .checked_sub(header_len)
                            .ok_or(SendError::EncodingFailed)?;
                        let r_capacity = reader.remaining();
                        if w_capacity >= r_capacity {
                            // All remaining data fits - this is the Last fragment
                            thubo.body = MessageBody::Fragment(FragmentHeader::new(FragmentKind::Last, frag_id));
                        }

                        // Write the fragment header (either More or Last)
                        codec
                            .write(&mut writer, &*thubo)
                            .map_err(|_| SendError::EncodingFailed)?;

                        // Stream message data into this fragment
                        reader
                            .read_chunks(r_capacity.min(w_capacity), |chunk| {
                                batch.fragment.push(chunk);
                            })
                            .map_err(|_| SendError::Internal)?;
                        Ok::<(), SendError>(())
                    };
                if let Err(e) = encode_next(&mut batch, &mut reader, &mut thubo) {
                    self.stage_refill.discard(batch);
                    return Err(e);
                }

                // Commit the sequence number
                seq_num_gen.set(thubo.header.seq_num);

                // Send this fragment immediately to maintain ordering
                commit_batch!(batch);

                // Generate sequence number for the next fragment (if any)
                thubo.header.seq_num = seq_num_gen.next();
            }

            Ok(false)
        }
    }
}

/// Configuration for sending messages through the pipeline.
#[derive(Clone, Copy)]
pub(crate) struct PushConfig {
    /// Quality of Service settings (priority, reliability, express mode).
    pub(crate) qos: QoS,
    /// Timeout for pushing a whole message.
    pub(crate) timeout: Duration,
    /// Timeout for acquiring a new batch.
    pub(crate) timeout_batch: Duration,
}

struct StageInPrioSlot {
    queue: Mutex<StageInPrio>,
    backoff: CachePadded<AtomicBackoff>,
}

struct StageIn {
    priorities: [CachePadded<StageInPrioSlot>; Priority::NUM],
    /// Read-mostly bitflags (`CONGESTED`, `FLUSH`, `DISABLED`, `CLOSED`), isolated on a
    /// dedicated cache line so fast-path loads stay clean `Shared` in L1 and never collide
    /// with `backoff` writes.
    state: CachePadded<AtomicU16>,
    can_pull: Notifier,
}

impl StageIn {
    #[inline]
    fn has_flag(&self, f: u16) -> bool {
        self.state.load(Ordering::Acquire) & f != 0
    }

    #[inline]
    fn take_flag(&self, f: u16) -> bool {
        self.has_flag(f) && (self.state.fetch_and(!f, Ordering::AcqRel) & f != 0)
    }

    #[inline]
    fn clear_flag(&self, f: u16) {
        if self.state.load(Ordering::Relaxed) & f != 0 {
            self.state.fetch_and(!f, Ordering::AcqRel);
        }
    }

    #[inline]
    fn set_flag(&self, f: u16) {
        self.state.fetch_or(f, Ordering::AcqRel);
    }

    #[inline]
    fn is_disabled(&self) -> bool {
        self.has_flag(STATE_DISABLED)
    }

    #[inline]
    fn is_closed(&self) -> bool {
        self.state.load(Ordering::Relaxed) & STATE_CLOSED != 0
    }

    #[cold]
    #[inline(never)]
    fn try_lock_spin(&self, p: Priority) -> Option<MutexGuard<'_, StageInPrio>> {
        const TRY_LOCK_SPINS: usize = 8;
        let queue = &self.priorities[p].queue;
        for _ in 0..TRY_LOCK_SPINS {
            std::hint::spin_loop();
            if let Some(guard) = queue.try_lock() {
                return Some(guard);
            }
        }
        None
    }

    /// Synchronous fast path for the overwhelmingly common case: queue is uncontended,
    /// a non-empty batch with matching congestion control is already pending, and `msg`
    /// fits in the remaining capacity. Avoids constructing or dropping any async future
    /// state machine or Tokio timer on the hot path.
    #[inline(always)]
    fn try_push_fast(&self, msg: &Bytes, config: &PushConfig) -> Option<Result<(), SendError>> {
        let p = config.qos.priority();
        let slot = &self.priorities[p];
        let mut queue = slot.queue.try_lock()?;
        let committed = queue.try_append(msg, config, &slot.backoff, || self.take_flag(state_flush(p)))?;
        drop(queue);

        if committed {
            if self.can_pull.notify().is_err() {
                return Some(Err(SendError::Closed));
            }
        } else if self.is_closed() {
            return Some(Err(SendError::Closed));
        }
        Some(Ok(()))
    }

    #[cold]
    #[inline(never)]
    async fn push_slow(&self, msg: &Bytes, config: &PushConfig) -> Result<(), SendError> {
        // Taken lazily inside `StageInPrio::push`; only waits pay for it.
        let mut start = None;
        let p = config.qos.priority();
        let slot = &self.priorities[p];

        // Lock the queue: try first with brief spin, then async lock with timeout
        let mut queue = match slot.queue.try_lock().or_else(|| self.try_lock_spin(p)) {
            Some(queue) => queue,
            None => tokio::time::timeout(config.timeout, slot.queue.lock())
                .await
                .map_err(|_| SendError::Timeout)?,
        };

        let notify = || {
            self.can_pull.notify().map_err(|_| SendError::Closed)?;
            Ok::<(), SendError>(())
        };
        let f = state_flush(p);
        let flush = || self.take_flag(f);

        let to_notify = queue
            .push(msg, config, &mut start, &slot.backoff, notify, flush)
            .await?;
        drop(queue);

        if to_notify {
            notify()?;
        } else if self.is_closed() {
            return Err(SendError::Closed);
        }

        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct PipelineTxIn {
    /// Array of input stages, one per priority level (mutex-protected for
    /// concurrent access).
    stage_in: Arc<StageIn>,
}

impl PipelineTxIn {
    #[inline]
    pub(crate) fn is_congested(&self, p: Priority) -> bool {
        self.stage_in.has_flag(state_congested(p))
    }

    /// Synchronous fast path for `push`: drops immediately if congested (Drop mode),
    /// otherwise tries `try_push_fast` without entering any nested async state machine.
    #[inline(always)]
    pub(crate) fn try_push(&self, msg: &Bytes, config: &PushConfig) -> Option<Result<(), SendError>> {
        let is_drop = config.qos.congestion_control() == CongestionControl::Drop;
        let p = config.qos.priority();
        if is_drop && self.stage_in.has_flag(state_congested(p)) {
            return Some(Err(SendError::Dropped));
        }
        self.stage_in.try_push_fast(msg, config)
    }

    #[cold]
    #[inline(never)]
    pub(crate) async fn push_slow(&self, msg: &Bytes, config: &PushConfig) -> Result<(), SendError> {
        let cf = state_congested(config.qos.priority());
        self.stage_in.push_slow(msg, config).await.inspect_err(|e| match e {
            SendError::EncodingFailed | SendError::Closed | SendError::Internal => {}
            SendError::Dropped | SendError::Timeout => {
                self.stage_in.set_flag(cf);
            }
        })
    }

    #[cfg(test)]
    #[inline]
    pub(crate) async fn push(&self, msg: &Bytes, config: &PushConfig) -> Result<(), SendError> {
        if let Some(res) = self.try_push(msg, config) {
            return res;
        }
        self.push_slow(msg, config).await
    }

    pub(crate) async fn disable(&self) {
        self.stage_in.set_flag(STATE_DISABLED);

        // Acquire all locks in order to avoid deadlocks
        // (same order as drain())
        let mut in_guards: Vec<MutexGuard<'_, StageInPrio>> = Vec::with_capacity(Priority::NUM);
        for slot in self.stage_in.priorities.iter() {
            let guard = slot.queue.lock().await;
            in_guards.push(guard);
        }

        // Wake up any blocked pullers by flushing all pending batches
        for ((p, ig), slot) in Priority::ALL
            .into_iter()
            .zip(in_guards.iter_mut())
            .zip(self.stage_in.priorities.iter())
        {
            if ig.flush(&slot.backoff) {
                self.stage_in.clear_flag(state_flush(p));
            }
        }
        let _ = self.stage_in.can_pull.notify();
    }
}

// --- Refill
struct StageRefill {
    /// Waiter for notifications when refilled buffers become available.
    can_refill: Waiter,
    /// Ring buffer reader for pulling recycled empty batches.
    ringbuf_outrefill_r: RingBufferReader<CachePadded<WriteBatch>>,
    /// Maximum number of buffers that can be allocated
    capacity: usize,
    /// Number of buffers allocated so far (up to capacity).
    allocated: usize,
    /// The batch size
    batch_size: BatchSize,
}

impl StageRefill {
    fn new(
        can_refill: Waiter,
        ringbuf_outrefill_r: RingBufferReader<CachePadded<WriteBatch>>,
        capacity: usize,
        batch_size: BatchSize,
    ) -> Self {
        Self {
            can_refill,
            ringbuf_outrefill_r,
            capacity,
            allocated: 0,
            batch_size,
        }
    }
    /// Attempts to pull an empty batch for serialization.
    ///
    /// First tries to pull a recycled buffer from the ring. If none are
    /// available and the allocation limit hasn't been reached, allocates a
    /// new buffer.
    ///
    /// # Returns
    ///
    /// - `Some(Batch)` - A recycled or newly allocated empty buffer
    /// - `None` - No buffers available and allocation limit reached
    fn pull(&mut self) -> Option<WriteBatch> {
        match self.ringbuf_outrefill_r.pull() {
            Some(p) => Some(CachePadded::into_inner(p)),
            None => (self.allocated < self.capacity).then(|| {
                self.allocated += 1;
                WriteBatch::alloc(self.batch_size)
            }),
        }
    }

    /// Releases an uncommitted batch without leaking capacity from `allocated`.
    fn discard(&mut self, _batch: WriteBatch) {
        self.allocated -= 1;
    }
}

// --- Out
struct StageOut {
    // Stage in
    ringbuf_inout_r: [RingBufferReader<CachePadded<WriteBatch>>; Priority::NUM],
    can_pull: Waiter,
    // Stage refill
    ringbuf_outrefill_w: [RingBufferWriter<CachePadded<WriteBatch>>; Priority::NUM],
    can_refill: [Notifier; Priority::NUM],
}

impl StageOut {
    fn refill(&mut self, mut batch: WriteBatch) {
        let priority = batch.qos.priority();
        batch.clear();
        let res = self.ringbuf_outrefill_w[priority].push(CachePadded::new(batch));
        debug_assert!(res.is_none());
        let _ = self.can_refill[priority].notify();
    }
}

pub(crate) struct PullConfig {
    pub(crate) max_batch_age: Duration,
}

pub(crate) struct PipelineTxOut {
    stage_in: Arc<StageIn>,
    stage_out: StageOut,
}

impl Drop for PipelineTxOut {
    fn drop(&mut self) {
        self.stage_in.set_flag(STATE_CLOSED);
    }
}

impl PipelineTxOut {
    pub(crate) async fn pull(&mut self, config: &PullConfig) -> Option<WriteBatch> {
        let mut backoff_num: [BatchSize; Priority::NUM] = [0; Priority::NUM];

        'outer: while !self.stage_in.is_disabled() {
            for p in Priority::ALL {
                if let Some(batch) = self.stage_out.ringbuf_inout_r[p].pull() {
                    let mut batch = CachePadded::into_inner(batch);
                    let is_congested = self.stage_in.take_flag(state_congested(batch.qos.priority()));

                    if (is_congested && batch.qos.congestion_control() == CongestionControl::Drop)
                        || batch.drop.as_ref().is_some_and(|df| df.load(Ordering::Relaxed))
                    {
                        backoff_num[p] = 0;
                        self.stage_out.refill(batch);
                        continue 'outer;
                    }

                    batch.write_len();
                    return Some(batch);
                }

                let slot = &self.stage_in.priorities[p];
                if let Some((old_len, _)) = slot.backoff.load() {
                    // Exponential pause without waking other Tokio workers via repeated yield_now()
                    for _ in 0..(1u32 << backoff_num[p].min(10)) {
                        std::hint::spin_loop();
                    }
                    tokio::task::yield_now().await;

                    backoff_num[p] = backoff_num[p].saturating_add(1);

                    let Some((len, first_write)) = slot.backoff.load() else {
                        // Batch was committed to `ringbuf_inout` while we backed off.
                        continue 'outer;
                    };

                    let (to_pull, expired) = match len.cmp(&old_len) {
                        cmp::Ordering::Less => {
                            // Previous batch was committed and a new one started.
                            continue 'outer;
                        }
                        cmp::Ordering::Equal => (true, false),
                        cmp::Ordering::Greater => {
                            let age = LOCAL_EPOCH.elapsed().saturating_sub(first_write);
                            let expired = age > config.max_batch_age;
                            (expired, expired)
                        }
                    };

                    if to_pull {
                        if let Some(mut guard) = slot.queue.try_lock() {
                            if guard.flush(&slot.backoff) {
                                self.stage_in.clear_flag(state_flush(p));
                            }
                        } else if expired {
                            // Producer holds the lock and batch exceeded max_batch_age:
                            // ask it to flush on its next append/unlock.
                            self.stage_in.set_flag(state_flush(p));
                        }
                    }

                    continue 'outer;
                }
            }

            // Reset backoff
            backoff_num = [0; Priority::NUM];

            // All priorities are empty, wait for notification
            let res = self.stage_out.can_pull.wait().await;
            if res.is_err() {
                break;
            }
            // Retry pulling
        }

        None
    }

    pub(crate) fn refill(&mut self, batch: WriteBatch) {
        self.stage_out.refill(batch);
    }

    /// Pulls a batch that is ready, without waiting. It stops at the first pending
    /// batch, leaving it to [`PipelineTxOut::pull`] so priority order is preserved.
    pub(crate) fn try_pull(&mut self) -> Option<WriteBatch> {
        'outer: while !self.stage_in.is_disabled() {
            for p in Priority::ALL {
                if let Some(batch) = self.stage_out.ringbuf_inout_r[p].pull() {
                    let mut batch = CachePadded::into_inner(batch);
                    let is_congested = self.stage_in.take_flag(state_congested(batch.qos.priority()));

                    if (is_congested && batch.qos.congestion_control() == CongestionControl::Drop)
                        || batch.drop.as_ref().is_some_and(|df| df.load(Ordering::Relaxed))
                    {
                        self.stage_out.refill(batch);
                        continue 'outer;
                    }

                    batch.write_len();
                    return Some(batch);
                }
                if self.stage_in.priorities[p].backoff.is_pending() {
                    return None;
                }
            }
            return None;
        }
        None
    }

    pub(crate) async fn drain(&mut self) -> Vec<WriteBatch> {
        let mut batches = vec![];

        // Acquire all locks in order to avoid deadlocks (same order as disable())
        let mut stage_in = Vec::with_capacity(Priority::NUM);
        for slot in self.stage_in.priorities.iter() {
            let guard = slot.queue.lock().await;
            stage_in.push(guard);
        }

        // Flush pending batches from each priority level
        for ((p, si), slot) in Priority::ALL
            .into_iter()
            .zip(stage_in.iter_mut())
            .zip(self.stage_in.priorities.iter())
        {
            if si.flush(&slot.backoff) {
                self.stage_in.clear_flag(state_flush(p));
            }
        }

        for p in Priority::ALL {
            while let Some(batch) = self.stage_out.ringbuf_inout_r[p].pull() {
                let mut batch = CachePadded::into_inner(batch);
                batch.write_len();
                batches.push(batch);
            }
        }

        batches
    }
}

// All
pub(crate) fn pipeline_tx(capacity: usize, batch_size: BatchSize) -> (PipelineTxIn, PipelineTxOut) {
    assert!(capacity > 0, "Capacity must be greater than 0");
    // Create event for signaling data availability to receiver
    let (can_pull_notifier, can_pull_waiter) = event::new();

    // Create events for signaling buffer space availability (one per priority level)
    let (can_refill_notifier0, can_refill_waiter0) = event::new();
    let (can_refill_notifier1, can_refill_waiter1) = event::new();
    let (can_refill_notifier2, can_refill_waiter2) = event::new();
    let (can_refill_notifier3, can_refill_waiter3) = event::new();

    // Create SPSC ring buffers for each priority level (0 = highest, 3 = lowest)
    let rb_capacity = capacity.next_power_of_two();
    let (stage_in_out_w0, stage_in_out_r0) = ringbuffer(rb_capacity);
    let (stage_in_out_w1, stage_in_out_r1) = ringbuffer(rb_capacity);
    let (stage_in_out_w2, stage_in_out_r2) = ringbuffer(rb_capacity);
    let (stage_in_out_w3, stage_in_out_r3) = ringbuffer(rb_capacity);

    let (stage_refill_in_w0, stage_refill_in_r0) = ringbuffer(rb_capacity);
    let (stage_refill_in_w1, stage_refill_in_r1) = ringbuffer(rb_capacity);
    let (stage_refill_in_w2, stage_refill_in_r2) = ringbuffer(rb_capacity);
    let (stage_refill_in_w3, stage_refill_in_r3) = ringbuffer(rb_capacity);

    let stage_in = StageIn {
        priorities: [
            CachePadded::new(StageInPrioSlot {
                queue: Mutex::new(StageInPrio {
                    seq_num: SeqNumPool::new(),
                    first_write_us: 0,
                    current: None,
                    ringbuf_inout_w: stage_in_out_w0,
                    stage_refill: Box::new(StageRefill::new(
                        can_refill_waiter0,
                        stage_refill_in_r0,
                        capacity,
                        batch_size,
                    )),
                }),
                backoff: CachePadded::new(AtomicBackoff::new()),
            }),
            CachePadded::new(StageInPrioSlot {
                queue: Mutex::new(StageInPrio {
                    seq_num: SeqNumPool::new(),
                    first_write_us: 0,
                    current: None,
                    ringbuf_inout_w: stage_in_out_w1,
                    stage_refill: Box::new(StageRefill::new(
                        can_refill_waiter1,
                        stage_refill_in_r1,
                        capacity,
                        batch_size,
                    )),
                }),
                backoff: CachePadded::new(AtomicBackoff::new()),
            }),
            CachePadded::new(StageInPrioSlot {
                queue: Mutex::new(StageInPrio {
                    seq_num: SeqNumPool::new(),
                    first_write_us: 0,
                    current: None,
                    ringbuf_inout_w: stage_in_out_w2,
                    stage_refill: Box::new(StageRefill::new(
                        can_refill_waiter2,
                        stage_refill_in_r2,
                        capacity,
                        batch_size,
                    )),
                }),
                backoff: CachePadded::new(AtomicBackoff::new()),
            }),
            CachePadded::new(StageInPrioSlot {
                queue: Mutex::new(StageInPrio {
                    seq_num: SeqNumPool::new(),
                    first_write_us: 0,
                    current: None,
                    ringbuf_inout_w: stage_in_out_w3,
                    stage_refill: Box::new(StageRefill::new(
                        can_refill_waiter3,
                        stage_refill_in_r3,
                        capacity,
                        batch_size,
                    )),
                }),
                backoff: CachePadded::new(AtomicBackoff::new()),
            }),
        ],
        state: CachePadded::new(AtomicU16::new(0)),
        can_pull: can_pull_notifier,
    };

    let ptxin = PipelineTxIn {
        stage_in: Arc::new(stage_in),
    };

    let ptxout = PipelineTxOut {
        stage_in: ptxin.stage_in.clone(),
        stage_out: StageOut {
            ringbuf_inout_r: [stage_in_out_r0, stage_in_out_r1, stage_in_out_r2, stage_in_out_r3],
            can_pull: can_pull_waiter,
            ringbuf_outrefill_w: [
                stage_refill_in_w0,
                stage_refill_in_w1,
                stage_refill_in_w2,
                stage_refill_in_w3,
            ],
            can_refill: [
                can_refill_notifier0,
                can_refill_notifier1,
                can_refill_notifier2,
                can_refill_notifier3,
            ],
        },
    };

    (ptxin, ptxout)
}

#[cfg(all(test, not(miri)))]
mod tests {
    use tokio::time::timeout;

    use super::*;
    use crate::{
        buffers::Bytes,
        protocol::{BatchSize, CongestionControl, Priority, QoS},
    };

    const TIMEOUT: Duration = Duration::from_secs(3);
    const BATCH_SIZE: BatchSize = 8192;
    const CAPACITY: usize = 4;

    fn create_test_message(payload_size: usize) -> Bytes {
        Bytes::from(vec![0u8; payload_size])
    }

    fn create_push_config(qos: QoS) -> PushConfig {
        PushConfig {
            qos,
            timeout: Duration::from_secs(1),
            timeout_batch: Duration::from_secs(1),
        }
    }

    fn create_pull_config() -> PullConfig {
        PullConfig {
            max_batch_age: Duration::from_secs(1),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_basic_push_pull() {
        let (tx_in, mut tx_out) = pipeline_tx(CAPACITY, BATCH_SIZE);
        let pull_config = create_pull_config();

        let qos = QoS::DEFAULT;
        let push_config = create_push_config(qos);
        let msg = create_test_message(100);

        // Push a message
        timeout(TIMEOUT, tx_in.push(&msg, &push_config)).await.unwrap().unwrap();

        // Pull the batch
        let batch = timeout(TIMEOUT, tx_out.pull(&pull_config)).await.unwrap().unwrap();

        // Batch should contain data
        assert!(batch.frame.len() > msg.len());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_priority_ordering() {
        let (tx_in, mut tx_out) = pipeline_tx(CAPACITY, BATCH_SIZE);
        let pull_config = create_pull_config();

        // Push messages with different priorities
        let msg = create_test_message(100);
        for p in Priority::ALL.iter().rev() {
            let qos = QoS::DEFAULT.with_priority(*p);
            let push_config = create_push_config(qos);
            timeout(TIMEOUT, tx_in.push(&msg, &push_config)).await.unwrap().unwrap();
        }

        // Pull batches - should come out in priority order (High, Medium, Low, Background)
        for p in Priority::ALL {
            let batch = timeout(TIMEOUT, tx_out.pull(&pull_config)).await.unwrap().unwrap();
            assert_eq!(batch.qos.priority(), p);
            tx_out.refill(batch);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_congestion_drop_refill() {
        let (tx_in, _tx_out) = pipeline_tx(1, BATCH_SIZE); // Very small capacity

        let msg = create_test_message(2000);

        // Fill the pipeline with Block messages to cause congestion
        let qos_block = QoS::DEFAULT.with_congestion_control(CongestionControl::Block);
        let push_config_block = create_push_config(qos_block);

        // Push messages to fill capacity
        for _ in 0..3 {
            timeout(TIMEOUT, tx_in.push(&msg, &push_config_block))
                .await
                .unwrap()
                .unwrap();
        }

        // Try to push a Drop message - should be dropped immediately
        let qos_drop = QoS::DEFAULT.with_congestion_control(CongestionControl::Drop);
        let push_config_drop = create_push_config(qos_drop);

        // Only one batch available (Block) and no refill
        let err = timeout(TIMEOUT, tx_in.push(&msg, &push_config_drop))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(err, SendError::Timeout);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_congestion_drop_full() {
        let (tx_in, _tx_out) = pipeline_tx(1, BATCH_SIZE); // Very small capacity

        let msg = create_test_message(2000);

        // Try to push a Drop message - should be dropped immediately
        let qos_drop = QoS::DEFAULT.with_congestion_control(CongestionControl::Drop);
        let push_config_drop = create_push_config(qos_drop);

        // Push messages to fill capacity
        for _ in 0..4 {
            timeout(TIMEOUT, tx_in.push(&msg, &push_config_drop))
                .await
                .unwrap()
                .unwrap();
        }

        // Only one batch available (Block) and no refill
        let err = timeout(TIMEOUT, tx_in.push(&msg, &push_config_drop))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(err, SendError::Timeout);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_congestion_drop_fragment() {
        let (tx_in, mut tx_out) = pipeline_tx(2, BATCH_SIZE); // Very small capacity        

        // Try to push a Drop message - should be dropped immediately
        let qos_drop = QoS::DEFAULT.with_congestion_control(CongestionControl::Drop);
        let push_config_drop = create_push_config(qos_drop);

        // Push messages to fill capacity
        let msg = create_test_message(2 * BATCH_SIZE as usize);
        let err = timeout(TIMEOUT, tx_in.push(&msg, &push_config_drop))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(err, SendError::Timeout);

        let pull_config = create_pull_config();
        timeout(TIMEOUT, tx_out.pull(&pull_config)).await.unwrap_err();

        // Only one batch available (Block) and no refill
        let msg = create_test_message(BATCH_SIZE as usize / 2);
        timeout(TIMEOUT, tx_in.push(&msg, &push_config_drop))
            .await
            .unwrap()
            .unwrap();
        let b = timeout(TIMEOUT, tx_out.pull(&pull_config)).await.unwrap().unwrap();
        assert!(b.len() as usize > msg.len());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_express_mode() {
        let (tx_in, mut tx_out) = pipeline_tx(CAPACITY, BATCH_SIZE);
        let pull_config = create_pull_config();

        // Push an express message (should flush immediately)
        let qos = QoS::DEFAULT
            .with_congestion_control(CongestionControl::Block)
            .with_express(true); // express = true
        let push_config = create_push_config(qos);
        let msg = create_test_message(100);

        for _ in 0..CAPACITY {
            timeout(TIMEOUT, tx_in.push(&msg, &push_config)).await.unwrap().unwrap();
        }
        let err = timeout(TIMEOUT, tx_in.push(&msg, &push_config))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(err, SendError::Timeout);

        // Should be able to pull immediately
        for _ in 0..CAPACITY {
            let batch = timeout(TIMEOUT, tx_out.pull(&pull_config)).await.unwrap().unwrap();
            assert!(batch.qos.express());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_pipeline_closed() {
        let (tx_in, tx_out) = pipeline_tx(CAPACITY, BATCH_SIZE);

        // Drop the output side to close the pipeline
        drop(tx_out);

        let qos = QoS::DEFAULT;
        let push_config = create_push_config(qos);
        let msg = create_test_message(100);

        // First push might succeed (batch available)
        let _ = timeout(TIMEOUT, tx_in.push(&msg, &push_config)).await.unwrap();

        // Subsequent pushes should fail with Closed error
        let result = tx_in.push(&msg, &push_config).await;
        assert_eq!(result, Err(SendError::Closed));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_disable_pipeline() {
        let (tx_in, mut tx_out) = pipeline_tx(CAPACITY, BATCH_SIZE);

        // Disable the pipeline
        timeout(TIMEOUT, tx_in.disable()).await.unwrap();

        // Pull should return None (pipeline disabled)
        let pull_config = create_pull_config();
        let result = timeout(TIMEOUT, tx_out.pull(&pull_config)).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_drain_pipeline() {
        let (tx_in, mut tx_out) = pipeline_tx(CAPACITY, BATCH_SIZE);

        // Push several messages
        let qos = QoS::DEFAULT;
        let push_config = create_push_config(qos);
        let msg = create_test_message(100);
        for _ in 0..3 {
            timeout(TIMEOUT, tx_in.push(&msg, &push_config)).await.unwrap().unwrap();
        }

        // Drain the pipeline
        let batches = timeout(TIMEOUT, tx_out.drain()).await.unwrap();

        // Should have drained all batches
        assert!(!batches.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_encoding_failed_does_not_leak_batches() {
        // Batch size 2 is too small to hold a fragment header (triggers EncodingFailed in Step 3).
        let (tx_in, _tx_out) = pipeline_tx(2, 2);
        let push_config = create_push_config(QoS::DEFAULT);
        let msg = create_test_message(100);

        // Repeat more times than `capacity`: must keep returning EncodingFailed, never Timeout.
        for _ in 0..8 {
            let err = timeout(TIMEOUT, tx_in.push(&msg, &push_config))
                .await
                .unwrap()
                .unwrap_err();
            assert_eq!(err, SendError::EncodingFailed);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_disable_wakes_parked_pull() {
        let (tx_in, mut tx_out) = pipeline_tx(CAPACITY, BATCH_SIZE);
        let pull_config = create_pull_config();

        let pull_handle = tokio::spawn(async move { tx_out.pull(&pull_config).await });
        tokio::time::sleep(Duration::from_millis(20)).await;

        tx_in.disable().await;

        let res = timeout(TIMEOUT, pull_handle).await.unwrap().unwrap();
        assert!(res.is_none());
    }

    #[test]
    #[should_panic(expected = "Capacity must be greater than 0")]
    fn test_zero_capacity_panics() {
        let _ = pipeline_tx(0, BATCH_SIZE);
    }

    #[test]
    fn test_stage_in_prio_cache_line_layout() {
        // Keep `Mutex<StageInPrio>` within one 128 B cache line so `CachePadded<StageInPrioSlot>`
        // stays 256 B (1 line for `queue`, 1 line for `backoff`, power-of-two array stride).
        assert!(std::mem::size_of::<Mutex<StageInPrio>>() <= 128);
        assert!(std::mem::size_of::<CachePadded<StageInPrioSlot>>() <= 256);
    }

    #[tokio::test]
    async fn test_current_thread_single_message_pull() {
        let (tx_in, mut tx_out) = pipeline_tx(CAPACITY, BATCH_SIZE);
        let push_config = create_push_config(QoS::DEFAULT);
        let pull_config = create_pull_config();
        let msg = create_test_message(64);

        timeout(TIMEOUT, tx_in.push(&msg, &push_config)).await.unwrap().unwrap();
        let batch = timeout(TIMEOUT, tx_out.pull(&pull_config)).await.unwrap().unwrap();
        assert!(batch.frame.len() > msg.len());
        tx_out.refill(batch);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_max_batch_age_flush_not_sticky() {
        let (tx_in, mut tx_out) = pipeline_tx(CAPACITY, BATCH_SIZE);
        let push_config = create_push_config(QoS::DEFAULT);
        let pull_config = PullConfig {
            max_batch_age: Duration::from_micros(1),
        };
        let msg = create_test_message(64);

        // Push a message and let its age exceed max_batch_age, then pull (forces flush).
        timeout(TIMEOUT, tx_in.push(&msg, &push_config)).await.unwrap().unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
        let batch = timeout(TIMEOUT, tx_out.pull(&pull_config)).await.unwrap().unwrap();
        tx_out.refill(batch);

        // The flush flag must not remain sticky: pushing 2 messages must stay pending
        // in `current` (not immediately committed to `ringbuf_inout_r`).
        timeout(TIMEOUT, tx_in.push(&msg, &push_config)).await.unwrap().unwrap();
        timeout(TIMEOUT, tx_in.push(&msg, &push_config)).await.unwrap().unwrap();
        assert!(tx_out.try_pull().is_none());

        let batches = timeout(TIMEOUT, tx_out.drain()).await.unwrap();
        assert_eq!(batches.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_multi_producer_contention() {
        const PRODUCERS: usize = 4;
        const MSGS_PER_PRODUCER: usize = 500;
        let (tx_in, mut tx_out) = pipeline_tx(CAPACITY, BATCH_SIZE);
        let pull_config = PullConfig {
            max_batch_age: Duration::from_micros(10),
        };

        let consumer = tokio::spawn(async move {
            let mut total_bytes = 0usize;
            while let Some(batch) = tx_out.pull(&pull_config).await {
                total_bytes += batch.frame_payload_len() as usize;
                tx_out.refill(batch);
            }
            for batch in tx_out.drain().await {
                total_bytes += batch.frame_payload_len() as usize;
            }
            total_bytes
        });

        let mut handles = Vec::with_capacity(PRODUCERS);
        for _ in 0..PRODUCERS {
            let tx = tx_in.clone();
            handles.push(tokio::spawn(async move {
                let push_config = create_push_config(QoS::DEFAULT);
                let msg = create_test_message(32);
                for _ in 0..MSGS_PER_PRODUCER {
                    tx.push(&msg, &push_config).await.unwrap();
                }
            }));
        }

        for h in handles {
            timeout(TIMEOUT, h).await.unwrap().unwrap();
        }
        tx_in.disable().await;

        let total_bytes = timeout(TIMEOUT, consumer).await.unwrap().unwrap();
        assert!(total_bytes >= PRODUCERS * MSGS_PER_PRODUCER * 32);
    }
}
