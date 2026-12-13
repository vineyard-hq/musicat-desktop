//! Bounded segment queue and forward-only continuous byte reader for VOD HLS decoding.

use std::collections::VecDeque;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::{Notify, watch};

/// Bounded async-to-sync handoff queue between a prefetch task and one [`SegmentReader`].
///
/// The producer awaits free capacity before fetching the next segment, capping in-flight
/// look-ahead strictly to `capacity`, and shares its active recovery deadline with the reader.
pub(crate) struct SegmentQueue {
    capacity: usize,
    patience: Duration,
    state: Mutex<QueueState>,
    data_ready: Condvar,
    space_ready: Notify,
    session_cancel: watch::Sender<bool>,
}

struct QueueState {
    ready: VecDeque<Bytes>,
    deadline: Option<Instant>,
    eof: bool,
    error: Option<String>,
    error_surfaced: bool,
    cancelled: bool,
}

impl SegmentQueue {
    /// Creates a queue holding at most `capacity` prefetched segments with fallback wait `patience`.
    pub(crate) fn new(capacity: usize, patience: Duration) -> Self {
        let capacity = capacity.max(1);
        let (session_cancel, _) = watch::channel(false);
        Self {
            capacity,
            patience,
            state: Mutex::new(QueueState {
                ready: VecDeque::with_capacity(capacity),
                deadline: None,
                eof: false,
                error: None,
                error_surfaced: false,
                cancelled: false,
            }),
            data_ready: Condvar::new(),
            space_ready: Notify::new(),
            session_cancel,
        }
    }

    /// Subscribes to cancellation of this individual playback/seek session.
    pub(crate) fn subscribe_cancel(&self) -> watch::Receiver<bool> {
        self.session_cancel.subscribe()
    }

    /// Publishes the active segment recovery deadline so a blocked reader waits on the same bound.
    pub(crate) fn set_deadline(&self, deadline: Option<Instant>) {
        let mut state = lock(&self.state);
        if state.cancelled || state.error.is_some() || state.eof {
            return;
        }
        state.deadline = deadline;
        drop(state);
        self.data_ready.notify_all();
    }

    /// Cancels this queue, immediately waking both the synchronous reader and async producer.
    pub(crate) fn cancel(&self) {
        {
            let mut state = lock(&self.state);
            state.cancelled = true;
            state.deadline = None;
            state.ready.clear();
        }
        self.session_cancel.send_replace(true);
        self.data_ready.notify_all();
        self.space_ready.notify_waiters();
    }

    /// Whether this queue has been cancelled.
    pub(crate) fn is_cancelled(&self) -> bool {
        lock(&self.state).cancelled
    }

    /// Waits asynchronously until the queue has room for another prefetched segment, returning
    /// `false` if either this session or the parent stream was cancelled.
    pub(crate) async fn wait_for_space(
        &self,
        stream_cancel: &mut watch::Receiver<bool>,
        session_cancel: &mut watch::Receiver<bool>,
    ) -> bool {
        loop {
            if *stream_cancel.borrow_and_update() || *session_cancel.borrow_and_update() {
                return false;
            }
            let notified = self.space_ready.notified();
            {
                let state = lock(&self.state);
                if state.cancelled || state.error.is_some() || state.eof {
                    return false;
                }
                if state.ready.len() < self.capacity {
                    return true;
                }
            }
            tokio::select! {
                biased;
                _ = stream_cancel.changed() => {
                    if *stream_cancel.borrow_and_update() {
                        return false;
                    }
                }
                _ = session_cancel.changed() => {
                    if *session_cancel.borrow_and_update() {
                        return false;
                    }
                }
                () = notified => {}
            }
        }
    }

    /// Pushes one prefetched segment onto the queue, returning `false` if closed or failed.
    pub(crate) fn push(&self, segment: Bytes) -> bool {
        let mut state = lock(&self.state);
        if state.cancelled || state.error.is_some() || state.eof {
            return false;
        }
        state.deadline = None;
        state.ready.push_back(segment);
        drop(state);
        self.data_ready.notify_all();
        true
    }

    /// Marks the end of the playlist after all segments have been pushed.
    pub(crate) fn finish_eof(&self) {
        let mut state = lock(&self.state);
        state.deadline = None;
        state.eof = true;
        drop(state);
        self.data_ready.notify_all();
    }

    /// Records a terminal fetch error once buffered segments have been drained.
    pub(crate) fn finish_error(&self, error: String) {
        let mut state = lock(&self.state);
        state.deadline = None;
        if state.error.is_none() {
            state.error = Some(error);
        }
        drop(state);
        self.data_ready.notify_all();
    }

    /// Terminal fetch or read error encountered by the reader, unless this session was cancelled.
    pub(crate) fn error(&self) -> Option<String> {
        let state = lock(&self.state);
        match state.cancelled || !state.error_surfaced {
            true => None,
            false => state.error.clone(),
        }
    }

    /// Blocks the decoder thread until the next segment arrives, the stream ends, or it cancels.
    fn pop(&self) -> io::Result<Option<Bytes>> {
        let mut state = lock(&self.state);
        let fallback_deadline = Instant::now() + self.patience;
        loop {
            if state.cancelled {
                // Interrupted makes read_exact retry forever on this retired queue.
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "hls stream cancelled",
                ));
            }
            if let Some(segment) = state.ready.pop_front() {
                drop(state);
                self.space_ready.notify_one();
                return Ok(Some(segment));
            }
            if let Some(error) = state.error.clone() {
                state.error_surfaced = true;
                return Err(io::Error::other(error));
            }
            if state.eof {
                return Ok(None);
            }
            let deadline = state.deadline.unwrap_or(fallback_deadline);
            let Some(remaining) = deadline
                .checked_duration_since(Instant::now())
                .filter(|remaining| !remaining.is_zero())
            else {
                let message = "timed out waiting for hls segment";
                state.deadline = None;
                state.error = Some(message.to_owned());
                state.error_surfaced = true;
                drop(state);
                self.session_cancel.send_replace(true);
                return Err(io::Error::new(io::ErrorKind::TimedOut, message));
            };
            let (guard, _) = self
                .data_ready
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
        }
    }
}

/// Forward-only byte stream feeding one continuous decoder from `[init?, first, queued...]`.
///
/// While probing and trimming a seek, reaching the end of `first` reports EOF so a short
/// segment cannot consume the next segment to satisfy its own duration. Once enabled,
/// subsequent reads seamlessly pull prefetched segments from `queue`.
pub(crate) struct SegmentReader {
    init: Option<Bytes>,
    first: Option<Bytes>,
    current: Option<Bytes>,
    offset: usize,
    position: u64,
    queue: Option<Arc<SegmentQueue>>,
    streaming: Arc<AtomicBool>,
}

impl SegmentReader {
    /// Creates a reader seeded with optional `init` bytes, the starting `first` segment, and
    /// an optional `queue` for the segments that follow.
    pub(crate) fn new(
        init: Option<Bytes>,
        first: Bytes,
        queue: Option<Arc<SegmentQueue>>,
    ) -> (Self, Arc<AtomicBool>) {
        let streaming = Arc::new(AtomicBool::new(false));
        let reader = Self {
            init,
            first: Some(first),
            current: None,
            offset: 0,
            position: 0,
            queue,
            streaming: streaming.clone(),
        };
        (reader, streaming)
    }

    fn next_chunk(&mut self) -> io::Result<Option<Bytes>> {
        if let Some(init) = self.init.take() {
            return Ok(Some(init));
        }
        if let Some(first) = self.first.take() {
            return Ok(Some(first));
        }
        if !self.streaming.load(Ordering::Acquire) {
            return Ok(None);
        }
        match &self.queue {
            Some(queue) => queue.pop(),
            None => Ok(None),
        }
    }
}

impl Read for SegmentReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if let Some(chunk) = &self.current {
                let remaining = &chunk[self.offset..];
                if !remaining.is_empty() {
                    let count = remaining.len().min(buf.len());
                    buf[..count].copy_from_slice(&remaining[..count]);
                    self.offset += count;
                    self.position += count as u64;
                    return Ok(count);
                }
            }
            match self.next_chunk()? {
                Some(chunk) => {
                    self.current = Some(chunk);
                    self.offset = 0;
                }
                None => {
                    self.current = None;
                    self.offset = 0;
                    return Ok(0);
                }
            }
        }
    }
}

impl Seek for SegmentReader {
    /// Supports position queries and forward skipping only; backward and end-relative seeks fail.
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
            SeekFrom::End(_) => None,
        };
        let Some(target) = target.filter(|&target| target >= self.position) else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "hls segment reader cannot seek backwards",
            ));
        };
        let mut scratch = [0u8; 4096];
        while self.position < target {
            let want = usize::try_from(target - self.position)
                .unwrap_or(scratch.len())
                .min(scratch.len());
            if self.read(&mut scratch[..want])? == 0 {
                break;
            }
        }
        Ok(self.position)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_PATIENCE: Duration = Duration::from_secs(5);

    #[test]
    fn stitches_init_first_and_queued_segments_in_order() {
        let queue = Arc::new(SegmentQueue::new(2, TEST_PATIENCE));
        let (mut reader, streaming) = SegmentReader::new(
            Some(Bytes::from_static(b"init:")),
            Bytes::from_static(b"seg0:"),
            Some(queue.clone()),
        );

        // Before streaming is enabled, reading stops cleanly after `first`.
        let mut head = [0u8; 16];
        let n1 = reader.read(&mut head).unwrap();
        let n2 = reader.read(&mut head[n1..]).unwrap();
        assert_eq!(&head[..n1 + n2], b"init:seg0:");
        assert_eq!(reader.read(&mut head).unwrap(), 0);

        streaming.store(true, Ordering::Release);
        assert!(queue.push(Bytes::from_static(b"seg1:")));
        assert!(queue.push(Bytes::from_static(b"seg2")));
        queue.finish_eof();

        let mut rest = String::new();
        reader.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "seg1:seg2");
        assert_eq!(reader.stream_position().unwrap(), 19);
    }

    #[test]
    fn cancel_unblocks_blocked_reader_immediately() {
        let queue = Arc::new(SegmentQueue::new(2, TEST_PATIENCE));
        let (mut reader, streaming) =
            SegmentReader::new(None, Bytes::from_static(b"a"), Some(queue.clone()));
        let mut one = [0u8; 1];
        assert_eq!(reader.read(&mut one).unwrap(), 1);
        streaming.store(true, Ordering::Release);

        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            queue.cancel();
        });

        let started = Instant::now();
        let err = reader.read_exact(&mut one).unwrap_err();
        handle.join().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn error_surfaces_once_popped_and_clears_on_cancel() {
        let queue = Arc::new(SegmentQueue::new(2, TEST_PATIENCE));
        let (mut reader, streaming) =
            SegmentReader::new(None, Bytes::from_static(b"a"), Some(queue.clone()));
        let mut buf = [0u8; 4];
        assert_eq!(reader.read(&mut buf).unwrap(), 1);
        streaming.store(true, Ordering::Release);

        assert!(queue.push(Bytes::from_static(b"bc")));
        queue.finish_error("502 bad gateway".to_owned());
        assert!(queue.error().is_none());

        assert_eq!(reader.read(&mut buf).unwrap(), 2);
        assert!(queue.error().is_none());

        let err = reader.read(&mut buf).unwrap_err();
        assert!(err.to_string().contains("502 bad gateway"));
        assert_eq!(queue.error().as_deref(), Some("502 bad gateway"));

        queue.cancel();
        assert!(queue.error().is_none());
    }

    #[test]
    fn shared_deadline_allows_late_delivery_and_bounds_stalls() {
        let queue = Arc::new(SegmentQueue::new(2, Duration::from_millis(40)));
        let (mut reader, streaming) =
            SegmentReader::new(None, Bytes::from_static(b"a"), Some(queue.clone()));
        let mut buf = [0u8; 4];
        assert_eq!(reader.read(&mut buf).unwrap(), 1);
        streaming.store(true, Ordering::Release);

        // Producer publishes a deadline beyond the fallback patience and delivers before it.
        queue.set_deadline(Some(Instant::now() + Duration::from_millis(250)));
        let producer = queue.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            assert!(producer.push(Bytes::from_static(b"bc")));
        });
        assert_eq!(reader.read(&mut buf).unwrap(), 2);
        assert_eq!(&buf[..2], b"bc");
        handle.join().unwrap();

        // Once the shared deadline elapses without delivery, pop times out and cancels producer.
        let cancel_rx = queue.subscribe_cancel();
        queue.set_deadline(Some(Instant::now() + Duration::from_millis(40)));
        let err = reader.read(&mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(queue.error().is_some());
        assert!(*cancel_rx.borrow());
    }

    #[test]
    fn rejects_late_push_after_timeout_while_draining_buffered_data_before_error() {
        // After a terminal reader timeout, late pushes are rejected and cannot mask the timeout.
        let queue = Arc::new(SegmentQueue::new(2, Duration::from_millis(20)));
        let (mut reader, streaming) =
            SegmentReader::new(None, Bytes::from_static(b"a"), Some(queue.clone()));
        let mut buf = [0u8; 4];
        assert_eq!(reader.read(&mut buf).unwrap(), 1);
        streaming.store(true, Ordering::Release);

        let err = reader.read(&mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        let timeout = queue.error();
        assert!(timeout.as_deref().is_some_and(|e| e.contains("timed out")));

        assert!(!queue.push(Bytes::from_static(b"late")));
        assert_eq!(queue.error(), timeout);
        assert!(reader.read(&mut buf).is_err());
        assert_eq!(queue.error(), timeout);

        // Segments buffered before a producer fetch error still drain, while later pushes fail.
        let buffered = Arc::new(SegmentQueue::new(2, TEST_PATIENCE));
        let (mut reader, streaming) =
            SegmentReader::new(None, Bytes::from_static(b"a"), Some(buffered.clone()));
        assert_eq!(reader.read(&mut buf).unwrap(), 1);
        streaming.store(true, Ordering::Release);

        assert!(buffered.push(Bytes::from_static(b"bc")));
        buffered.finish_error("502 bad gateway".to_owned());
        assert!(!buffered.push(Bytes::from_static(b"de")));

        assert_eq!(reader.read(&mut buf).unwrap(), 2);
        assert_eq!(&buf[..2], b"bc");
        assert!(buffered.error().is_none());

        let err = reader.read(&mut buf).unwrap_err();
        assert!(err.to_string().contains("502 bad gateway"));
        assert_eq!(buffered.error().as_deref(), Some("502 bad gateway"));
    }
}
