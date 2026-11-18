//! Bounded, non-seekable byte streams for low-latency libmpv playback.

use crate::{Error, mpv::check};
use libmpv2::Mpv;
use libmpv2_sys as ffi;
use std::{
    collections::VecDeque,
    ffi::{c_char, c_void},
    panic::{AssertUnwindSafe, catch_unwind},
    slice,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

const DEFAULT_MAX_BYTES: usize = 8 * 1024 * 1024;
const DEFAULT_MAX_CHUNKS: usize = 120;

/// Raw elementary-stream format passed to FFmpeg's low-latency demuxer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveFormat {
    H264,
    Hevc,
    Av1,
}

impl LiveFormat {
    pub(crate) const fn lavf_name(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
            Self::Av1 => "av1",
        }
    }
}

/// Result of adding one complete encoded access unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushResult {
    Queued,
    /// The bounded queue overflowed and discarded undecodable inter-frames.
    /// The producer must request and submit a keyframe before normal flow resumes.
    AwaitingKeyframe,
    Closed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LiveSnapshot {
    pub queued_bytes: usize,
    pub queued_chunks: usize,
    pub dropped_chunks: u64,
    pub awaiting_keyframe: bool,
    pub closed: bool,
}

struct State {
    chunks: VecDeque<Vec<u8>>,
    bytes: usize,
    generation: u64,
    dropped_chunks: u64,
    awaiting_keyframe: bool,
    closed: bool,
}

pub(crate) struct StreamShared {
    state: Mutex<State>,
    changed: Condvar,
    max_bytes: usize,
    max_chunks: usize,
}

/// Producer handle for a libmpv custom stream.
pub struct LiveStream {
    pub(crate) shared: Arc<StreamShared>,
}

impl LiveStream {
    pub(crate) fn bounded(max_bytes: usize, max_chunks: usize) -> Self {
        Self {
            shared: Arc::new(StreamShared {
                state: Mutex::new(State {
                    chunks: VecDeque::new(),
                    bytes: 0,
                    generation: 1,
                    dropped_chunks: 0,
                    awaiting_keyframe: true,
                    closed: false,
                }),
                changed: Condvar::new(),
                max_bytes,
                max_chunks,
            }),
        }
    }

    pub(crate) fn new() -> Self {
        Self::bounded(DEFAULT_MAX_BYTES, DEFAULT_MAX_CHUNKS)
    }

    /// Queue one complete encoded access unit without blocking the network thread.
    pub fn push(&self, bytes: impl Into<Vec<u8>>, keyframe: bool) -> PushResult {
        let bytes = bytes.into();
        if bytes.is_empty() {
            return PushResult::Queued;
        }
        let mut state = self.shared.state.lock().unwrap();
        if state.closed {
            return PushResult::Closed;
        }
        if bytes.len() > self.shared.max_bytes {
            state.dropped_chunks = state
                .dropped_chunks
                .saturating_add(state.chunks.len() as u64 + 1);
            state.chunks.clear();
            state.bytes = 0;
            state.awaiting_keyframe = true;
            return PushResult::AwaitingKeyframe;
        }
        if state.awaiting_keyframe && !keyframe {
            state.dropped_chunks = state.dropped_chunks.saturating_add(1);
            return PushResult::AwaitingKeyframe;
        }

        let over_capacity = state.bytes.saturating_add(bytes.len()) > self.shared.max_bytes
            || state.chunks.len() >= self.shared.max_chunks;
        if over_capacity {
            state.dropped_chunks = state
                .dropped_chunks
                .saturating_add(state.chunks.len() as u64);
            state.chunks.clear();
            state.bytes = 0;
            state.awaiting_keyframe = true;
            if !keyframe {
                state.dropped_chunks = state.dropped_chunks.saturating_add(1);
                return PushResult::AwaitingKeyframe;
            }
        }

        state.awaiting_keyframe = false;
        state.bytes += bytes.len();
        state.chunks.push_back(bytes);
        drop(state);
        self.shared.changed.notify_one();
        PushResult::Queued
    }

    /// End the current demuxer instance and require a keyframe for the next one.
    pub fn reset(&self) {
        let mut state = self.shared.state.lock().unwrap();
        state.generation = state.generation.wrapping_add(1);
        state.dropped_chunks = state
            .dropped_chunks
            .saturating_add(state.chunks.len() as u64);
        state.chunks.clear();
        state.bytes = 0;
        state.awaiting_keyframe = true;
        drop(state);
        self.shared.changed.notify_all();
    }

    pub fn close(&self) {
        close_shared(&self.shared);
    }

    pub fn snapshot(&self) -> LiveSnapshot {
        let state = self.shared.state.lock().unwrap();
        LiveSnapshot {
            queued_bytes: state.bytes,
            queued_chunks: state.chunks.len(),
            dropped_chunks: state.dropped_chunks,
            awaiting_keyframe: state.awaiting_keyframe,
            closed: state.closed,
        }
    }
}

fn close_shared(shared: &StreamShared) {
    let mut state = shared.state.lock().unwrap();
    state.closed = true;
    state.generation = state.generation.wrapping_add(1);
    state.chunks.clear();
    state.bytes = 0;
    drop(state);
    shared.changed.notify_all();
}

struct Reader {
    stream: Arc<StreamShared>,
    generation: u64,
    current: Vec<u8>,
    offset: usize,
    cancelled: AtomicBool,
}

impl Reader {
    fn new(stream: Arc<StreamShared>) -> Self {
        let generation = stream.state.lock().unwrap().generation;
        Self {
            stream,
            generation,
            current: Vec::new(),
            offset: 0,
            cancelled: AtomicBool::new(false),
        }
    }

    fn read(&mut self, output: &mut [u8]) -> usize {
        if output.is_empty() {
            return 0;
        }
        loop {
            if self.offset < self.current.len() {
                let count = output.len().min(self.current.len() - self.offset);
                output[..count].copy_from_slice(&self.current[self.offset..self.offset + count]);
                self.offset += count;
                if self.offset == self.current.len() {
                    self.current.clear();
                    self.offset = 0;
                }
                return count;
            }

            let mut state = self.stream.state.lock().unwrap();
            while state.chunks.is_empty()
                && !state.closed
                && state.generation == self.generation
                && !self.cancelled.load(Ordering::Acquire)
            {
                state = self.stream.changed.wait(state).unwrap();
            }
            if state.closed
                || state.generation != self.generation
                || self.cancelled.load(Ordering::Acquire)
            {
                return 0;
            }
            if let Some(chunk) = state.chunks.pop_front() {
                state.bytes -= chunk.len();
                self.current = chunk;
            }
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.stream.changed.notify_all();
    }
}

#[derive(Default)]
struct RegistryState {
    current: Option<Arc<StreamShared>>,
}

pub(crate) struct LiveRegistration {
    state: Box<Mutex<RegistryState>>,
}

impl LiveRegistration {
    pub(crate) fn register(mpv: &Mpv) -> Result<Self, Error> {
        let state = Box::new(Mutex::new(RegistryState::default()));
        let protocol = c"plico-live";
        check(unsafe {
            ffi::mpv_stream_cb_add_ro(
                mpv.ctx.as_ptr(),
                protocol.as_ptr(),
                (&*state as *const Mutex<RegistryState>).cast_mut().cast(),
                Some(open_stream),
            )
        })?;
        Ok(Self { state })
    }

    pub(crate) fn select(&self, stream: Arc<StreamShared>) {
        let previous = self.state.lock().unwrap().current.replace(stream);
        if let Some(previous) = previous {
            close_shared(&previous);
        }
    }

    pub(crate) fn clear(&self) {
        if let Some(previous) = self.state.lock().unwrap().current.take() {
            close_shared(&previous);
        }
    }
}

impl Drop for LiveRegistration {
    fn drop(&mut self) {
        self.clear();
    }
}

unsafe extern "C" fn open_stream(
    user_data: *mut c_void,
    _uri: *mut c_char,
    info: *mut ffi::mpv_stream_cb_info,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let registry = unsafe { &*user_data.cast::<Mutex<RegistryState>>() };
        let Some(stream) = registry.lock().unwrap().current.clone() else {
            return ffi::mpv_error_MPV_ERROR_LOADING_FAILED;
        };
        let reader = Box::new(Reader::new(stream));
        unsafe {
            (*info).cookie = Box::into_raw(reader).cast();
            (*info).read_fn = Some(read_stream);
            (*info).seek_fn = None;
            (*info).size_fn = None;
            (*info).close_fn = Some(close_stream);
            (*info).cancel_fn = Some(cancel_stream);
        }
        0
    }))
    .unwrap_or(ffi::mpv_error_MPV_ERROR_LOADING_FAILED)
}

unsafe extern "C" fn read_stream(cookie: *mut c_void, buffer: *mut c_char, length: u64) -> i64 {
    catch_unwind(AssertUnwindSafe(|| {
        let Ok(length) = usize::try_from(length) else {
            return -1;
        };
        let reader = unsafe { &mut *cookie.cast::<Reader>() };
        let output = unsafe { slice::from_raw_parts_mut(buffer.cast::<u8>(), length) };
        i64::try_from(reader.read(output)).unwrap_or(-1)
    }))
    .unwrap_or(-1)
}

unsafe extern "C" fn cancel_stream(cookie: *mut c_void) {
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        (&*cookie.cast::<Reader>()).cancel();
    }));
}

unsafe extern "C" fn close_stream(cookie: *mut c_void) {
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        drop(Box::from_raw(cookie.cast::<Reader>()));
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_at_a_keyframe_and_preserves_byte_order_across_short_reads() {
        let stream = LiveStream::bounded(64, 4);
        assert_eq!(stream.push(vec![9, 9], false), PushResult::AwaitingKeyframe);
        assert_eq!(stream.push(vec![1, 2, 3], true), PushResult::Queued);
        assert_eq!(stream.push(vec![4, 5], false), PushResult::Queued);
        let mut reader = Reader::new(stream.shared.clone());
        let mut first = [0; 2];
        let mut second = [0; 3];
        assert_eq!(reader.read(&mut first), 2);
        assert_eq!(reader.read(&mut second), 1);
        assert_eq!(first, [1, 2]);
        assert_eq!(second[0], 3);
        assert_eq!(reader.read(&mut second), 2);
        assert_eq!(&second[..2], &[4, 5]);
    }

    #[test]
    fn overflow_discards_the_broken_gop_until_a_keyframe() {
        let stream = LiveStream::bounded(8, 2);
        assert_eq!(stream.push(vec![1, 2, 3], true), PushResult::Queued);
        assert_eq!(stream.push(vec![4, 5, 6], false), PushResult::Queued);
        assert_eq!(
            stream.push(vec![7, 8, 9], false),
            PushResult::AwaitingKeyframe
        );
        let snapshot = stream.snapshot();
        assert_eq!(snapshot.queued_chunks, 0);
        assert_eq!(snapshot.dropped_chunks, 3);
        assert!(snapshot.awaiting_keyframe);
        assert_eq!(stream.push(vec![10], false), PushResult::AwaitingKeyframe);
        assert_eq!(stream.push(vec![11, 12], true), PushResult::Queued);
        assert!(!stream.snapshot().awaiting_keyframe);
    }

    #[test]
    fn reset_wakes_the_old_reader_with_eof_and_rearms_keyframe_gate() {
        let stream = LiveStream::bounded(64, 4);
        assert_eq!(stream.push(vec![1], true), PushResult::Queued);
        let mut reader = Reader::new(stream.shared.clone());
        let mut byte = [0];
        assert_eq!(reader.read(&mut byte), 1);
        stream.reset();
        assert_eq!(reader.read(&mut byte), 0);
        assert_eq!(stream.push(vec![2], false), PushResult::AwaitingKeyframe);
        assert_eq!(stream.push(vec![3], true), PushResult::Queued);
    }
}
