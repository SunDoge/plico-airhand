//! Seekable in-memory media for libmpv's stream_cb API. The callback context
//! is an opaque session ID, so callbacks racing teardown never dereference
//! the player. Each open stream holds its own immutable bytes and cursor.
use crate::Error;
use libmpv2::Mpv;
use libmpv2_sys as ffi;
use std::{
    collections::HashMap,
    ffi::{CStr, c_char, c_void},
    ptr,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

pub(super) enum Input {
    Location(String),
    Bytes(Arc<[u8]>),
}
impl Input {
    pub(super) fn bytes(bytes: impl Into<Arc<[u8]>>) -> Result<Self, Error> {
        let bytes = bytes.into();
        if bytes.is_empty() {
            return Err(Error::EmptyInput);
        }
        Ok(Self::Bytes(bytes))
    }
}
struct Entry {
    url: String,
    bytes: Arc<[u8]>,
}
static INPUTS: LazyLock<Mutex<HashMap<usize, Entry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT: AtomicUsize = AtomicUsize::new(1);
#[derive(Default)]
pub(super) struct MemoryInput {
    session: Option<usize>,
    version: u64,
}
impl MemoryInput {
    pub(super) fn resolve(&mut self, mpv: &Mpv, input: Input) -> Result<String, libmpv2::Error> {
        let bytes = match input {
            Input::Location(url) => {
                self.clear();
                return Ok(url);
            }
            Input::Bytes(bytes) => bytes,
        };
        let session = if let Some(id) = self.session {
            id
        } else {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            // mpv stores the integer token verbatim. Never a pointer to Rust state.
            let status = unsafe {
                ffi::mpv_stream_cb_add_ro(
                    mpv.ctx.as_ptr(),
                    c"plico-media".as_ptr(),
                    ptr::without_provenance_mut(id),
                    Some(open),
                )
            };
            if status < 0 {
                return Err(libmpv2::Error::Raw(status));
            }
            self.session = Some(id);
            id
        };
        self.version += 1;
        let url = format!("plico-media://{}", self.version);
        INPUTS.lock().unwrap_or_else(|e| e.into_inner()).insert(
            session,
            Entry {
                url: url.clone(),
                bytes,
            },
        );
        Ok(url)
    }
    fn clear(&self) {
        if let Some(id) = self.session {
            INPUTS.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        }
    }
}
impl Drop for MemoryInput {
    fn drop(&mut self) {
        self.clear();
    }
}

struct Stream {
    bytes: Arc<[u8]>,
    offset: Mutex<usize>,
}
unsafe extern "C" fn open(
    context: *mut c_void,
    url: *mut c_char,
    info: *mut ffi::mpv_stream_cb_info,
) -> i32 {
    // mpv supplies a NUL-terminated URI and writable info for this callback.
    let uri = unsafe { CStr::from_ptr(url) }.to_bytes();
    let bytes = INPUTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&context.addr())
        .filter(|entry| entry.url.as_bytes() == uri)
        .map(|entry| entry.bytes.clone());
    let Some(bytes) = bytes else {
        return ffi::mpv_error_MPV_ERROR_LOADING_FAILED;
    };
    let stream = Box::new(Stream {
        bytes,
        offset: Mutex::new(0),
    });
    unsafe {
        info.write(ffi::mpv_stream_cb_info {
            cookie: Box::into_raw(stream).cast(),
            read_fn: Some(read),
            seek_fn: Some(seek),
            size_fn: Some(size),
            close_fn: Some(close),
            cancel_fn: None,
        });
    }
    0
}

// Each open cookie lives until mpv invokes close; reads and seeks share its cursor.
unsafe extern "C" fn read(cookie: *mut c_void, output: *mut c_char, requested: u64) -> i64 {
    let stream = unsafe { &*cookie.cast::<Stream>() };
    let mut offset = stream.offset.lock().unwrap_or_else(|e| e.into_inner());
    let remaining = &stream.bytes[*offset..];
    let count = remaining
        .len()
        .min(usize::try_from(requested).unwrap_or(usize::MAX));
    if count > 0 {
        // Only the returned prefix is initialized. Never read mpv's output buffer.
        unsafe {
            ptr::copy_nonoverlapping(remaining.as_ptr(), output.cast(), count);
        }
        *offset += count;
    }
    count as i64
}
unsafe extern "C" fn seek(cookie: *mut c_void, at: i64) -> i64 {
    let stream = unsafe { &*cookie.cast::<Stream>() };
    match usize::try_from(at) {
        Ok(offset) if offset <= stream.bytes.len() => {
            *stream.offset.lock().unwrap_or_else(|e| e.into_inner()) = offset;
            at
        }
        _ => -1,
    }
}
unsafe extern "C" fn size(cookie: *mut c_void) -> i64 {
    let stream = unsafe { &*cookie.cast::<Stream>() };
    stream.bytes.len() as i64
}
unsafe extern "C" fn close(cookie: *mut c_void) {
    drop(unsafe { Box::from_raw(cookie.cast::<Stream>()) });
}
