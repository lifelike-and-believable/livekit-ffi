//! Video ABI types, argument validation and the capture hand-off slot, shared by both
//! backends so the stub validates exactly what the LiveKit backend does.
// The stub backend uses only part of this (no publishing, no worker).
#![cfg_attr(not(feature = "with_livekit"), allow(dead_code))]

use std::ffi::CStr;
use std::os::raw::{c_char, c_int};
use std::collections::HashMap;
use std::os::raw::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};

/// ABI version: (major << 16) | minor. Must match LK_ABI_VERSION_* in livekit_ffi.h.
pub const LK_ABI_VERSION_MAJOR: u32 = 1;
pub const LK_ABI_VERSION_MINOR: u32 = 1;
pub const LK_ABI_VERSION: u32 = (LK_ABI_VERSION_MAJOR << 16) | LK_ABI_VERSION_MINOR;

// Video error codes (6xx), documented in livekit_ffi.h.
pub const VIDEO_ERR_INVALID: i32 = 601;
pub const VIDEO_ERR_CODEC: i32 = 602;
pub const VIDEO_ERR_NOT_CONNECTED: i32 = 603;
pub const VIDEO_ERR_PUBLISH: i32 = 604;
pub const VIDEO_ERR_CLOSED: i32 = 605;
pub const VIDEO_ERR_IN_CALLBACK: i32 = 606;
pub const VIDEO_ERR_TOO_LATE: i32 = 607;
pub const VIDEO_ERR_INACTIVE: i32 = 608;

/// Largest accepted frame side. Keeps every stride * height product within u32, which
/// libyuv's wrappers in libwebrtc compute in u32.
pub const MAX_VIDEO_DIMENSION: u32 = 16_384;

pub const DEFAULT_VIDEO_TRACK_NAME: &str = "ue-video-track";

// Enum values as the header defines them. The C structs carry them as plain ints so an
// out-of-range value from the host is an error, not undefined behaviour.
pub const LK_VIDEO_CODEC_VP8: c_int = 1;
pub const LK_VIDEO_CODEC_VP9: c_int = 2;
pub const LK_VIDEO_CODEC_AV1: c_int = 3;
pub const LK_VIDEO_CODEC_H264: c_int = 4;

pub const LK_VIDEO_SOURCE_CAMERA: c_int = 0;
pub const LK_VIDEO_SOURCE_SCREEN: c_int = 1;

#[repr(C)]
pub struct LkVideoTrackConfig {
    pub struct_size: u32,
    pub track_name: *const c_char,
    pub width: u32,
    pub height: u32,
    pub max_fps: f64,
    pub max_bitrate_bps: u64,
    pub codec: c_int,
    pub simulcast: c_int,
    pub source: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LkI420Planes {
    pub struct_size: u32,
    pub width: u32,
    pub height: u32,
    pub y: *const u8,
    pub u: *const u8,
    pub v: *const u8,
    pub stride_y: u32,
    pub stride_u: u32,
    pub stride_v: u32,
}

#[repr(C)]
pub struct LkVideoFrameI420 {
    pub struct_size: u32,
    pub width: u32,
    pub height: u32,
    pub y: *const u8,
    pub u: *const u8,
    pub v: *const u8,
    pub stride_y: u32,
    pub stride_u: u32,
    pub stride_v: u32,
    pub timestamp_us: i64,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq)]
pub struct LkVideoStats {
    pub struct_size: u32,
    pub frames_captured: u64,
    pub frames_dropped: u64,
    pub encoder_stats_valid: c_int,
    pub codec: c_int,
    pub frames_encoded: u64,
    pub key_frames_encoded: u64,
    pub frames_sent: u64,
    pub target_bitrate_bps: f64,
    pub encode_width: u32,
    pub encode_height: u32,
    pub encode_fps: f64,
    pub quality_limitation: c_int,
}

pub type LkVideoFrameCallback =
    extern "C" fn(user: *mut std::os::raw::c_void, participant: *const c_char, track: *const c_char, frame: *const LkVideoFrameI420);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodecKind {
    Vp8,
    Vp9,
    Av1,
    H264,
}

impl VideoCodecKind {
    pub fn abi(self) -> c_int {
        match self {
            VideoCodecKind::Vp8 => LK_VIDEO_CODEC_VP8,
            VideoCodecKind::Vp9 => LK_VIDEO_CODEC_VP9,
            VideoCodecKind::Av1 => LK_VIDEO_CODEC_AV1,
            VideoCodecKind::H264 => LK_VIDEO_CODEC_H264,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoSourceKind {
    Camera,
    Screen,
}

/// A validated LkVideoTrackConfig. 0 in max_fps / max_bitrate_bps means "SDK default".
#[derive(Debug, Clone, PartialEq)]
pub struct VideoTrackParams {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub max_fps: f64,
    pub max_bitrate_bps: u64,
    pub codec: VideoCodecKind,
    pub simulcast: bool,
    pub source: VideoSourceKind,
}

pub type VideoError = (i32, String);

fn invalid(msg: impl Into<String>) -> VideoError {
    (VIDEO_ERR_INVALID, msg.into())
}

fn check_dimensions(width: u32, height: u32) -> Result<(), VideoError> {
    if width == 0 || height == 0 {
        return Err(invalid(format!("video dimensions must be non-zero (got {width}x{height})")));
    }
    if width > MAX_VIDEO_DIMENSION || height > MAX_VIDEO_DIMENSION {
        return Err(invalid(format!(
            "video dimensions {width}x{height} exceed {MAX_VIDEO_DIMENSION}"
        )));
    }
    Ok(())
}

/// Reads struct_size before anything else so a smaller (older or wrong) struct is never
/// read past its end. Larger sizes are accepted: fields this build does not know are ignored.
///
/// # Safety
/// `cfg` is NULL or points to at least `struct_size` readable bytes.
pub unsafe fn validate_video_config(cfg: *const LkVideoTrackConfig) -> Result<VideoTrackParams, VideoError> {
    if cfg.is_null() {
        return Err(invalid("config null"));
    }
    let size = std::ptr::read_unaligned(cfg as *const u32) as usize;
    if size < std::mem::size_of::<LkVideoTrackConfig>() {
        return Err(invalid(format!(
            "config struct_size {} is smaller than sizeof(LkVideoTrackConfig) = {}",
            size,
            std::mem::size_of::<LkVideoTrackConfig>()
        )));
    }
    let cfg = &*cfg;
    check_dimensions(cfg.width, cfg.height)?;
    if !cfg.max_fps.is_finite() || cfg.max_fps < 0.0 {
        return Err(invalid(format!("max_fps must be finite and >= 0 (got {})", cfg.max_fps)));
    }
    let codec = match cfg.codec {
        LK_VIDEO_CODEC_VP8 => VideoCodecKind::Vp8,
        LK_VIDEO_CODEC_VP9 => VideoCodecKind::Vp9,
        LK_VIDEO_CODEC_AV1 => VideoCodecKind::Av1,
        LK_VIDEO_CODEC_H264 if host_encoder_registered(LK_VIDEO_CODEC_H264) => VideoCodecKind::H264,
        LK_VIDEO_CODEC_H264 => {
            return Err((
                VIDEO_ERR_CODEC,
                "H.264 needs a host encoder (lk_register_video_encoder): libwebrtc's own H.264 is compiled out".into(),
            ))
        }
        other => return Err((VIDEO_ERR_CODEC, format!("unknown video codec {other}"))),
    };
    if cfg.simulcast != 0 && host_encoder_registered(cfg.codec) {
        return Err(invalid("simulcast is not available with a host encoder: it produces one stream"));
    }
    let source = match cfg.source {
        LK_VIDEO_SOURCE_CAMERA => VideoSourceKind::Camera,
        LK_VIDEO_SOURCE_SCREEN => VideoSourceKind::Screen,
        other => return Err(invalid(format!("unknown video source kind {other}"))),
    };
    let name = if cfg.track_name.is_null() {
        DEFAULT_VIDEO_TRACK_NAME.to_string()
    } else {
        match CStr::from_ptr(cfg.track_name).to_str() {
            Ok(s) => s.to_string(),
            Err(_) => return Err(invalid("track_name is not valid UTF-8")),
        }
    };
    Ok(VideoTrackParams {
        name,
        width: cfg.width,
        height: cfg.height,
        max_fps: cfg.max_fps,
        max_bitrate_bps: cfg.max_bitrate_bps,
        codec,
        simulcast: cfg.simulcast != 0,
        source,
    })
}

/// Borrowed, bounds-checked I420 planes from the host.
pub struct I420Input<'a> {
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub stride_y: u32,
    pub stride_u: u32,
    pub stride_v: u32,
}

/// Each plane must hold `stride * rows` bytes (rows = height for Y, (height + 1) / 2 for U and V).
///
/// # Safety
/// `planes` is NULL or points to at least `struct_size` readable bytes, and its plane
/// pointers satisfy the size contract above.
pub unsafe fn validate_i420_planes<'a>(planes: *const LkI420Planes, width: u32, height: u32) -> Result<I420Input<'a>, VideoError> {
    if planes.is_null() {
        return Err(invalid("planes null"));
    }
    let size = std::ptr::read_unaligned(planes as *const u32) as usize;
    if size < std::mem::size_of::<LkI420Planes>() {
        return Err(invalid(format!(
            "planes struct_size {} is smaller than sizeof(LkI420Planes) = {}",
            size,
            std::mem::size_of::<LkI420Planes>()
        )));
    }
    let p = &*planes;
    if p.width != width || p.height != height {
        return Err(invalid(format!(
            "frame is {}x{}, the track was created for {}x{}",
            p.width, p.height, width, height
        )));
    }
    if p.y.is_null() || p.u.is_null() || p.v.is_null() {
        return Err(invalid("plane pointer null"));
    }
    let chroma_w = (width + 1) / 2;
    let chroma_h = (height + 1) / 2;
    if p.stride_y < width || p.stride_u < chroma_w || p.stride_v < chroma_w {
        return Err(invalid(format!(
            "strides {}/{}/{} too small for width {}",
            p.stride_y, p.stride_u, p.stride_v, width
        )));
    }
    // Bounded by MAX_VIDEO_DIMENSION, but a host stride is not; u64 cannot overflow here.
    let len = |stride: u32, rows: u32| -> Result<usize, VideoError> {
        usize::try_from(stride as u64 * rows as u64).map_err(|_| invalid("plane too large"))
    };
    Ok(I420Input {
        y: std::slice::from_raw_parts(p.y, len(p.stride_y, height)?),
        u: std::slice::from_raw_parts(p.u, len(p.stride_u, chroma_h)?),
        v: std::slice::from_raw_parts(p.v, len(p.stride_v, chroma_h)?),
        stride_y: p.stride_y,
        stride_u: p.stride_u,
        stride_v: p.stride_v,
    })
}

/// `data` must hold `stride * height` bytes.
///
/// # Safety
/// `data` is NULL or points to at least `stride * height` readable bytes.
pub unsafe fn validate_bgra<'a>(
    data: *const u8,
    stride: u32,
    frame_w: u32,
    frame_h: u32,
    width: u32,
    height: u32,
) -> Result<&'a [u8], VideoError> {
    if data.is_null() {
        return Err(invalid("data null"));
    }
    if frame_w != width || frame_h != height {
        return Err(invalid(format!(
            "frame is {frame_w}x{frame_h}, the track was created for {width}x{height}"
        )));
    }
    let min_stride = width as u64 * 4;
    if (stride as u64) < min_stride {
        return Err(invalid(format!("stride {stride} is smaller than width * 4 = {min_stride}")));
    }
    // libyuv's safety check in libwebrtc multiplies stride * height in u32.
    let total = stride as u64 * height as u64;
    if total > u32::MAX as u64 {
        return Err(invalid("frame too large"));
    }
    Ok(std::slice::from_raw_parts(data, total as usize))
}

/// A native frame is only a handle; its size must still match the track's.
pub fn validate_native(frame: *mut c_void, frame_w: u32, frame_h: u32, width: u32, height: u32) -> Result<(), VideoError> {
    if frame.is_null() {
        return Err(invalid("native_frame null"));
    }
    if frame_w != width || frame_h != height {
        return Err(invalid(format!(
            "frame is {frame_w}x{frame_h}, the track was created for {width}x{height}"
        )));
    }
    Ok(())
}

/// Single-slot, latest-wins hand-off from the capturing (host) thread to a worker.
///
/// `post` never blocks on the worker: a frame still waiting when the next one arrives is
/// replaced and counted as dropped, so a slow encoder costs frames, not host time.
pub struct FrameMailbox<T> {
    state: Mutex<MailboxState<T>>,
    ready: Condvar,
    captured: AtomicU64,
    dropped: AtomicU64,
}

struct MailboxState<T> {
    pending: Option<T>,
    closed: bool,
}

impl<T> Default for FrameMailbox<T> {
    fn default() -> Self {
        Self {
            state: Mutex::new(MailboxState { pending: None, closed: false }),
            ready: Condvar::new(),
            captured: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        }
    }
}

impl<T> FrameMailbox<T> {
    /// Returns false (and drops the frame) once the mailbox is closed.
    pub fn post(&self, frame: T) -> bool {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.closed {
            return false;
        }
        let replaced = s.pending.replace(frame);
        drop(s);
        // Dropped outside the lock: a native frame's release callback runs here.
        if replaced.is_some() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        drop(replaced);
        self.ready.notify_one();
        true
    }

    /// Blocks until a frame is posted; None once the mailbox is closed.
    pub fn take(&self) -> Option<T> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if s.closed {
                return None;
            }
            if let Some(f) = s.pending.take() {
                return Some(f);
            }
            s = self.ready.wait(s).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Wakes the worker and refuses further frames. A frame still pending counts as dropped.
    pub fn close(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.closed = true;
        let pending = s.pending.take();
        drop(s);
        if pending.is_some() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        drop(pending);
        self.ready.notify_all();
    }

    pub fn is_closed(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).closed
    }

    pub fn mark_captured(&self) {
        self.captured.fetch_add(1, Ordering::Relaxed);
    }

    pub fn captured(&self) -> u64 {
        self.captured.load(Ordering::Relaxed)
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// Checks the caller's struct_size and writes `stats`.
///
/// # Safety
/// `out` is NULL or points to at least `struct_size` writable bytes.
pub unsafe fn write_video_stats(out: *mut LkVideoStats, stats: LkVideoStats) -> Result<(), VideoError> {
    if out.is_null() {
        return Err(invalid("out_stats null"));
    }
    let size = std::ptr::read_unaligned(out as *const u32) as usize;
    if size < std::mem::size_of::<LkVideoStats>() {
        return Err(invalid(format!(
            "stats struct_size {} is smaller than sizeof(LkVideoStats) = {}",
            size,
            std::mem::size_of::<LkVideoStats>()
        )));
    }
    *out = LkVideoStats { struct_size: std::mem::size_of::<LkVideoStats>() as u32, ..stats };
    Ok(())
}

// ---- Host codecs (Path B) ----
//
// The structs mirror livekit_ffi.h. The LiveKit backend hands them to the
// vendored webrtc-sys (`host_video_codec`), whose structs have the same layout.

pub type LkEncoderSink = c_void;
pub type LkDecoderSink = c_void;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LkI420PlanesMut {
    pub struct_size: u32,
    pub width: u32,
    pub height: u32,
    pub y: *mut u8,
    pub u: *mut u8,
    pub v: *mut u8,
    pub stride_y: u32,
    pub stride_u: u32,
    pub stride_v: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LkEncoderSettings {
    pub struct_size: u32,
    pub codec: c_int,
    pub width: u32,
    pub height: u32,
    pub max_framerate: f64,
    pub start_bitrate_bps: u64,
    pub min_bitrate_bps: u64,
    pub max_bitrate_bps: u64,
    pub screen_content: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LkEncodedInfo {
    pub struct_size: u32,
    pub rtp_timestamp: u32,
    pub capture_time_us: i64,
    pub width: u32,
    pub height: u32,
    pub keyframe: c_int,
    pub qp: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LkEncoderInfo {
    pub struct_size: u32,
    pub is_hardware_accelerated: c_int,
    pub supports_native_handle: c_int,
    pub requested_resolution_alignment: u32,
    pub implementation_name: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LkVideoEncoderCallbacks {
    pub struct_size: u32,
    pub user: *mut c_void,
    pub create: Option<
        unsafe extern "C" fn(*mut c_void, *const LkEncoderSettings, *mut LkEncoderSink, *mut *mut c_void) -> c_int,
    >,
    pub encode: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *const LkI420Planes, u32, i64, c_int) -> c_int>,
    pub set_rates: Option<unsafe extern "C" fn(*mut c_void, u64, f64)>,
    pub destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    pub native_to_i420: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *const LkI420PlanesMut) -> c_int>,
    pub release_native: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LkVideoDecoderCallbacks {
    pub struct_size: u32,
    pub user: *mut c_void,
    pub create: Option<unsafe extern "C" fn(*mut c_void, c_int, *mut LkDecoderSink, *mut *mut c_void) -> c_int>,
    pub decode: Option<unsafe extern "C" fn(*mut c_void, *const u8, usize, u32, c_int) -> c_int>,
    pub destroy: Option<unsafe extern "C" fn(*mut c_void)>,
}

/// Reads a versioned struct's struct_size and rejects one smaller than this build's.
///
/// # Safety
/// `p` is NULL or points to at least 4 readable bytes.
unsafe fn check_struct_size<T>(p: *const T, what: &str) -> Result<(), VideoError> {
    if p.is_null() {
        return Err(invalid(format!("{what} null")));
    }
    let size = std::ptr::read_unaligned(p as *const u32) as usize;
    if size < std::mem::size_of::<T>() {
        return Err(invalid(format!(
            "{what} struct_size {size} is smaller than {}",
            std::mem::size_of::<T>()
        )));
    }
    Ok(())
}

fn check_host_codec(codec: c_int) -> Result<(), VideoError> {
    match codec {
        LK_VIDEO_CODEC_VP8 | LK_VIDEO_CODEC_AV1 | LK_VIDEO_CODEC_H264 => Ok(()),
        LK_VIDEO_CODEC_VP9 => Err((VIDEO_ERR_CODEC, "VP9 cannot be a host codec (its RTP header needs per-frame layer data the ABI does not carry)".into())),
        other => Err((VIDEO_ERR_CODEC, format!("unknown video codec {other}"))),
    }
}

/// A host encoder registration, copied out of the caller's structs.
#[derive(Clone, Copy)]
pub struct HostEncoder {
    pub callbacks: LkVideoEncoderCallbacks,
    pub info: LkEncoderInfo,
}

/// # Safety
/// `callbacks` and `info` are NULL or valid for their struct_size.
pub unsafe fn validate_encoder_registration(
    codec: c_int,
    callbacks: *const LkVideoEncoderCallbacks,
    info: *const LkEncoderInfo,
) -> Result<HostEncoder, VideoError> {
    check_host_codec(codec)?;
    check_struct_size(callbacks, "callbacks")?;
    check_struct_size(info, "info")?;
    let (cb, info) = (*callbacks, *info);
    if cb.create.is_none() || cb.encode.is_none() || cb.set_rates.is_none() || cb.destroy.is_none() {
        return Err(invalid("create, encode, set_rates and destroy are required"));
    }
    if cb.native_to_i420.is_some() != cb.release_native.is_some() {
        return Err(invalid("native_to_i420 and release_native are set together or not at all"));
    }
    if info.supports_native_handle != 0 && cb.native_to_i420.is_none() {
        return Err(invalid("supports_native_handle needs native_to_i420 and release_native"));
    }
    if !info.implementation_name.is_null() && CStr::from_ptr(info.implementation_name).to_str().is_err() {
        return Err(invalid("implementation_name is not valid UTF-8"));
    }
    Ok(HostEncoder { callbacks: cb, info })
}

/// # Safety
/// `callbacks` is NULL or valid for its struct_size.
pub unsafe fn validate_decoder_registration(
    codec: c_int,
    callbacks: *const LkVideoDecoderCallbacks,
) -> Result<LkVideoDecoderCallbacks, VideoError> {
    check_host_codec(codec)?;
    check_struct_size(callbacks, "callbacks")?;
    let cb = *callbacks;
    if cb.create.is_none() || cb.decode.is_none() || cb.destroy.is_none() {
        return Err(invalid("create, decode and destroy are required"));
    }
    Ok(cb)
}

/// # Safety
/// `info` is NULL or valid for its struct_size; `data` holds `len` bytes.
pub unsafe fn validate_encoded(data: *const u8, len: usize, info: *const LkEncodedInfo) -> Result<LkEncodedInfo, VideoError> {
    if data.is_null() || len == 0 {
        return Err(invalid("empty access unit"));
    }
    check_struct_size(info, "info")?;
    Ok(*info)
}

/// # Safety
/// `frame` is NULL or valid for its struct_size, with planes of `stride * rows` bytes.
pub unsafe fn validate_decoded(frame: *const LkI420Planes) -> Result<LkI420Planes, VideoError> {
    check_struct_size(frame, "frame")?;
    let f = *frame;
    check_dimensions(f.width, f.height)?;
    validate_i420_planes(frame, f.width, f.height)?;
    Ok(f)
}

struct HostCodecState {
    // Set by the first lk_connect*: libwebrtc may already have offered the codecs.
    frozen: bool,
    encoders: HashMap<c_int, HostEncoder>,
    decoders: HashMap<c_int, LkVideoDecoderCallbacks>,
}

// The callbacks' user pointers are the host's; the host promises they are usable from any thread.
unsafe impl Send for HostCodecState {}

static HOST_CODECS: Mutex<Option<HostCodecState>> = Mutex::new(None);

fn with_host_codecs<R>(f: impl FnOnce(&mut HostCodecState) -> R) -> R {
    let mut g = HOST_CODECS.lock().unwrap_or_else(|e| e.into_inner());
    let state = g.get_or_insert_with(|| HostCodecState { frozen: false, encoders: HashMap::new(), decoders: HashMap::new() });
    f(state)
}

fn too_late() -> VideoError {
    (VIDEO_ERR_TOO_LATE, "host codecs must be registered before the first lk_connect".into())
}

/// Records a validated encoder; `forward` passes it on to the backend while the registry is locked.
pub fn register_host_encoder(
    codec: c_int,
    enc: HostEncoder,
    forward: impl FnOnce(&HostEncoder) -> Result<(), VideoError>,
) -> Result<(), VideoError> {
    with_host_codecs(|s| {
        if s.frozen {
            return Err(too_late());
        }
        forward(&enc)?;
        s.encoders.insert(codec, enc);
        Ok(())
    })
}

pub fn register_host_decoder(
    codec: c_int,
    dec: LkVideoDecoderCallbacks,
    forward: impl FnOnce(&LkVideoDecoderCallbacks) -> Result<(), VideoError>,
) -> Result<(), VideoError> {
    with_host_codecs(|s| {
        if s.frozen {
            return Err(too_late());
        }
        forward(&dec)?;
        s.decoders.insert(codec, dec);
        Ok(())
    })
}

pub fn freeze_host_codecs() {
    with_host_codecs(|s| s.frozen = true);
}

pub fn host_encoder(codec: c_int) -> Option<HostEncoder> {
    with_host_codecs(|s| s.encoders.get(&codec).copied())
}

pub fn host_encoder_registered(codec: c_int) -> bool {
    host_encoder(codec).is_some()
}

/// Serialises the tests that register host codecs, connect, or depend on there being none.
#[cfg(test)]
pub static HOST_CODEC_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Unfreezes and forgets every registration; `forward` clears the backend's copy.
#[cfg(test)]
pub fn reset_host_codecs(forward: impl FnOnce()) {
    with_host_codecs(|s| {
        s.frozen = false;
        s.encoders.clear();
        s.decoders.clear();
        forward();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::sync::Arc;

    fn config(width: u32, height: u32, codec: c_int) -> LkVideoTrackConfig {
        LkVideoTrackConfig {
            struct_size: std::mem::size_of::<LkVideoTrackConfig>() as u32,
            track_name: std::ptr::null(),
            width,
            height,
            max_fps: 30.0,
            max_bitrate_bps: 0,
            codec,
            simulcast: 0,
            source: LK_VIDEO_SOURCE_CAMERA,
        }
    }

    #[test]
    fn abi_version_matches_header() {
        let header = include_str!("../include/livekit_ffi.h");
        assert!(header.contains(&format!("#define LK_ABI_VERSION_MAJOR {}", LK_ABI_VERSION_MAJOR)));
        assert!(header.contains(&format!("#define LK_ABI_VERSION_MINOR {}", LK_ABI_VERSION_MINOR)));
        assert_eq!(LK_ABI_VERSION, 0x0001_0001);
    }

    /// Sizes and offsets gcc reports for the header's structs on x86_64 (Linux and Windows
    /// agree: no long or long double members).
    #[test]
    fn struct_layout_matches_header() {
        use std::mem::{offset_of, size_of};
        assert_eq!(size_of::<LkVideoTrackConfig>(), 56);
        assert_eq!(offset_of!(LkVideoTrackConfig, codec), 40);
        assert_eq!(offset_of!(LkVideoTrackConfig, source), 48);
        assert_eq!(size_of::<LkI420Planes>(), 56);
        assert_eq!(offset_of!(LkI420Planes, stride_v), 48);
        assert_eq!(size_of::<LkVideoFrameI420>(), 64);
        assert_eq!(offset_of!(LkVideoFrameI420, timestamp_us), 56);
        assert_eq!(size_of::<LkVideoStats>(), 88);
        assert_eq!(offset_of!(LkVideoStats, frames_encoded), 32);
        assert_eq!(offset_of!(LkVideoStats, quality_limitation), 80);
    }

    #[test]
    fn valid_config_is_accepted_with_defaults() {
        let p = unsafe { validate_video_config(&config(1280, 720, LK_VIDEO_CODEC_VP8)) }.unwrap();
        assert_eq!(p.name, DEFAULT_VIDEO_TRACK_NAME);
        assert_eq!((p.width, p.height), (1280, 720));
        assert_eq!(p.codec, VideoCodecKind::Vp8);
        assert_eq!(p.source, VideoSourceKind::Camera);
        assert!(!p.simulcast);
    }

    #[test]
    fn config_reads_name_codec_and_source() {
        let name = CString::new("cam-1").unwrap();
        let mut c = config(640, 480, LK_VIDEO_CODEC_AV1);
        c.track_name = name.as_ptr();
        c.simulcast = 1;
        c.source = LK_VIDEO_SOURCE_SCREEN;
        let p = unsafe { validate_video_config(&c) }.unwrap();
        assert_eq!(p.name, "cam-1");
        assert_eq!(p.codec, VideoCodecKind::Av1);
        assert_eq!(p.source, VideoSourceKind::Screen);
        assert!(p.simulcast);
        let c = config(640, 480, LK_VIDEO_CODEC_VP9);
        assert_eq!(unsafe { validate_video_config(&c) }.unwrap().codec, VideoCodecKind::Vp9);
    }

    #[test]
    fn config_rejects_null_and_small_struct_size() {
        assert_eq!(unsafe { validate_video_config(std::ptr::null()) }.unwrap_err().0, VIDEO_ERR_INVALID);
        let mut c = config(640, 480, LK_VIDEO_CODEC_VP8);
        c.struct_size -= 1;
        assert_eq!(unsafe { validate_video_config(&c) }.unwrap_err().0, VIDEO_ERR_INVALID);
        c.struct_size = 0;
        assert_eq!(unsafe { validate_video_config(&c) }.unwrap_err().0, VIDEO_ERR_INVALID);
    }

    #[test]
    fn config_accepts_larger_struct_size() {
        // A host built against a newer header passes a bigger struct; the known prefix is read.
        #[repr(C)]
        struct Newer {
            base: LkVideoTrackConfig,
            future: [u64; 4],
        }
        let mut n = Newer { base: config(320, 240, LK_VIDEO_CODEC_VP8), future: [7; 4] };
        n.base.struct_size = std::mem::size_of::<Newer>() as u32;
        let p = unsafe { validate_video_config(&n.base) }.unwrap();
        assert_eq!((p.width, p.height), (320, 240));
    }

    #[test]
    fn config_rejects_bad_dimensions_and_fps() {
        for (w, h) in [(0, 720), (1280, 0), (0, 0), (MAX_VIDEO_DIMENSION + 1, 16)] {
            let e = unsafe { validate_video_config(&config(w, h, LK_VIDEO_CODEC_VP8)) }.unwrap_err();
            assert_eq!(e.0, VIDEO_ERR_INVALID, "{w}x{h}");
        }
        for fps in [-1.0, f64::NAN, f64::INFINITY] {
            let mut c = config(640, 480, LK_VIDEO_CODEC_VP8);
            c.max_fps = fps;
            assert_eq!(unsafe { validate_video_config(&c) }.unwrap_err().0, VIDEO_ERR_INVALID);
        }
    }

    #[test]
    fn config_rejects_h264_and_unknown_codecs() {
        let _lock = HOST_CODEC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_host_codecs(|| {});
        for codec in [LK_VIDEO_CODEC_H264, 0, 5, -1] {
            let e = unsafe { validate_video_config(&config(640, 480, codec)) }.unwrap_err();
            assert_eq!(e.0, VIDEO_ERR_CODEC, "codec {codec}");
        }
    }

    #[test]
    fn config_rejects_unknown_source_and_bad_name() {
        let mut c = config(640, 480, LK_VIDEO_CODEC_VP8);
        c.source = 2;
        assert_eq!(unsafe { validate_video_config(&c) }.unwrap_err().0, VIDEO_ERR_INVALID);
        let bad = [0xffu8, 0xfe, 0];
        let mut c = config(640, 480, LK_VIDEO_CODEC_VP8);
        c.track_name = bad.as_ptr() as *const c_char;
        assert_eq!(unsafe { validate_video_config(&c) }.unwrap_err().0, VIDEO_ERR_INVALID);
    }

    fn planes(w: u32, h: u32, y: &[u8], u: &[u8], v: &[u8]) -> LkI420Planes {
        LkI420Planes {
            struct_size: std::mem::size_of::<LkI420Planes>() as u32,
            width: w,
            height: h,
            y: y.as_ptr(),
            u: u.as_ptr(),
            v: v.as_ptr(),
            stride_y: w,
            stride_u: (w + 1) / 2,
            stride_v: (w + 1) / 2,
        }
    }

    #[test]
    fn i420_planes_are_checked() {
        let (y, u, v) = (vec![1u8; 5 * 3], vec![2u8; 3 * 2], vec![3u8; 3 * 2]);
        let p = planes(5, 3, &y, &u, &v);
        let ok = unsafe { validate_i420_planes(&p, 5, 3) }.unwrap();
        assert_eq!((ok.y.len(), ok.u.len(), ok.v.len()), (15, 6, 6));

        assert!(unsafe { validate_i420_planes(&p, 6, 3) }.is_err(), "size mismatch");
        let mut q = planes(5, 3, &y, &u, &v);
        q.stride_u = 2;
        assert!(unsafe { validate_i420_planes(&q, 5, 3) }.is_err(), "chroma stride");
        let mut q = planes(5, 3, &y, &u, &v);
        q.v = std::ptr::null();
        assert!(unsafe { validate_i420_planes(&q, 5, 3) }.is_err(), "null plane");
        let mut q = planes(5, 3, &y, &u, &v);
        q.struct_size = 8;
        assert!(unsafe { validate_i420_planes(&q, 5, 3) }.is_err(), "struct_size");
        assert!(unsafe { validate_i420_planes(std::ptr::null(), 5, 3) }.is_err());
    }

    #[test]
    fn bgra_is_checked() {
        let buf = vec![0u8; 16 * 4 * 8];
        assert_eq!(unsafe { validate_bgra(buf.as_ptr(), 64, 16, 8, 16, 8) }.unwrap().len(), 512);
        assert!(unsafe { validate_bgra(buf.as_ptr(), 63, 16, 8, 16, 8) }.is_err(), "stride");
        assert!(unsafe { validate_bgra(buf.as_ptr(), 64, 16, 8, 16, 9) }.is_err(), "size mismatch");
        assert!(unsafe { validate_bgra(std::ptr::null(), 64, 16, 8, 16, 8) }.is_err(), "null");
        assert!(
            unsafe { validate_bgra(buf.as_ptr(), u32::MAX, 16, 8, 16, 8) }.is_err(),
            "stride * height beyond u32"
        );
    }

    #[test]
    fn mailbox_keeps_latest_and_counts_drops() {
        let m = FrameMailbox::default();
        assert!(m.post(1));
        assert!(m.post(2));
        assert!(m.post(3));
        assert_eq!(m.dropped(), 2);
        assert_eq!(m.take(), Some(3));
        m.close();
        assert!(!m.post(4));
        assert_eq!(m.take(), None);
        assert_eq!(m.dropped(), 2);
    }

    #[test]
    fn mailbox_close_wakes_worker() {
        let m = Arc::new(FrameMailbox::<u32>::default());
        let worker = {
            let m = m.clone();
            std::thread::spawn(move || {
                let mut seen = 0;
                while m.take().is_some() {
                    seen += 1;
                    m.mark_captured();
                }
                seen
            })
        };
        assert!(m.post(1));
        while m.captured() == 0 {
            std::thread::yield_now();
        }
        m.close();
        assert_eq!(worker.join().unwrap(), 1);
        assert!(m.is_closed());
    }

    #[test]
    fn stats_struct_size_is_checked() {
        let mut out = LkVideoStats { struct_size: 4, ..Default::default() };
        let stats = LkVideoStats { frames_captured: 3, ..Default::default() };
        assert!(unsafe { write_video_stats(&mut out, stats) }.is_err());
        out.struct_size = std::mem::size_of::<LkVideoStats>() as u32;
        unsafe { write_video_stats(&mut out, stats) }.unwrap();
        assert_eq!(out.frames_captured, 3);
        assert_eq!(out.struct_size as usize, std::mem::size_of::<LkVideoStats>());
    }
    /// Sizes and offsets gcc reports for the host-codec structs of livekit_ffi.h on x86_64.
    #[test]
    fn host_codec_struct_layout_matches_header() {
        use std::mem::{offset_of, size_of};
        assert_eq!(size_of::<LkI420PlanesMut>(), 56);
        assert_eq!(offset_of!(LkI420PlanesMut, stride_v), 48);
        assert_eq!(size_of::<LkEncoderSettings>(), 56);
        assert_eq!(offset_of!(LkEncoderSettings, codec), 4);
        assert_eq!(offset_of!(LkEncoderSettings, max_framerate), 16);
        assert_eq!(offset_of!(LkEncoderSettings, max_bitrate_bps), 40);
        assert_eq!(offset_of!(LkEncoderSettings, screen_content), 48);
        assert_eq!(size_of::<LkEncodedInfo>(), 32);
        assert_eq!(offset_of!(LkEncodedInfo, capture_time_us), 8);
        assert_eq!(offset_of!(LkEncodedInfo, keyframe), 24);
        assert_eq!(offset_of!(LkEncodedInfo, qp), 28);
        assert_eq!(size_of::<LkEncoderInfo>(), 24);
        assert_eq!(offset_of!(LkEncoderInfo, requested_resolution_alignment), 12);
        assert_eq!(offset_of!(LkEncoderInfo, implementation_name), 16);
        assert_eq!(size_of::<LkVideoEncoderCallbacks>(), 64);
        assert_eq!(offset_of!(LkVideoEncoderCallbacks, user), 8);
        assert_eq!(offset_of!(LkVideoEncoderCallbacks, create), 16);
        assert_eq!(offset_of!(LkVideoEncoderCallbacks, release_native), 56);
        assert_eq!(size_of::<LkVideoDecoderCallbacks>(), 40);
        assert_eq!(offset_of!(LkVideoDecoderCallbacks, decode), 24);
        assert_eq!(offset_of!(LkVideoDecoderCallbacks, destroy), 32);
    }

    unsafe extern "C" fn t_create(_: *mut c_void, _: *const LkEncoderSettings, _: *mut LkEncoderSink, _: *mut *mut c_void) -> c_int { 0 }
    unsafe extern "C" fn t_encode(_: *mut c_void, _: *mut c_void, _: *const LkI420Planes, _: u32, _: i64, _: c_int) -> c_int { 0 }
    unsafe extern "C" fn t_rates(_: *mut c_void, _: u64, _: f64) {}
    unsafe extern "C" fn t_destroy(_: *mut c_void) {}
    unsafe extern "C" fn t_to_i420(_: *mut c_void, _: *mut c_void, _: *const LkI420PlanesMut) -> c_int { 0 }
    unsafe extern "C" fn t_release(_: *mut c_void, _: *mut c_void) {}
    unsafe extern "C" fn t_dcreate(_: *mut c_void, _: c_int, _: *mut LkDecoderSink, _: *mut *mut c_void) -> c_int { 0 }
    unsafe extern "C" fn t_decode(_: *mut c_void, _: *const u8, _: usize, _: u32, _: c_int) -> c_int { 0 }

    pub(crate) fn encoder_callbacks() -> LkVideoEncoderCallbacks {
        LkVideoEncoderCallbacks {
            struct_size: std::mem::size_of::<LkVideoEncoderCallbacks>() as u32,
            user: std::ptr::null_mut(),
            create: Some(t_create),
            encode: Some(t_encode),
            set_rates: Some(t_rates),
            destroy: Some(t_destroy),
            native_to_i420: None,
            release_native: None,
        }
    }

    fn encoder_info(native: bool) -> LkEncoderInfo {
        LkEncoderInfo {
            struct_size: std::mem::size_of::<LkEncoderInfo>() as u32,
            is_hardware_accelerated: 1,
            supports_native_handle: native as c_int,
            requested_resolution_alignment: 16,
            implementation_name: std::ptr::null(),
        }
    }

    fn decoder_callbacks() -> LkVideoDecoderCallbacks {
        LkVideoDecoderCallbacks {
            struct_size: std::mem::size_of::<LkVideoDecoderCallbacks>() as u32,
            user: std::ptr::null_mut(),
            create: Some(t_dcreate),
            decode: Some(t_decode),
            destroy: Some(t_destroy),
        }
    }

    #[test]
    fn encoder_registration_is_validated() {
        let check = |codec, cb: &LkVideoEncoderCallbacks, info: &LkEncoderInfo| unsafe {
            validate_encoder_registration(codec, cb, info).map(|_| ()).map_err(|e| e.0)
        };
        let (cb, info) = (encoder_callbacks(), encoder_info(false));
        for codec in [LK_VIDEO_CODEC_VP8, LK_VIDEO_CODEC_AV1, LK_VIDEO_CODEC_H264] {
            assert_eq!(check(codec, &cb, &info), Ok(()));
        }
        assert_eq!(check(LK_VIDEO_CODEC_VP9, &cb, &info), Err(VIDEO_ERR_CODEC));
        assert_eq!(check(7, &cb, &info), Err(VIDEO_ERR_CODEC));
        assert_eq!(unsafe { validate_encoder_registration(LK_VIDEO_CODEC_H264, std::ptr::null(), &info) }.err().map(|e| e.0), Some(VIDEO_ERR_INVALID));
        assert_eq!(unsafe { validate_encoder_registration(LK_VIDEO_CODEC_H264, &cb, std::ptr::null()) }.err().map(|e| e.0), Some(VIDEO_ERR_INVALID));

        let mut small = cb;
        small.struct_size -= 8;
        assert_eq!(check(LK_VIDEO_CODEC_H264, &small, &info), Err(VIDEO_ERR_INVALID));
        let mut small_info = info;
        small_info.struct_size = 4;
        assert_eq!(check(LK_VIDEO_CODEC_H264, &cb, &small_info), Err(VIDEO_ERR_INVALID));
        let mut missing = cb;
        missing.encode = None;
        assert_eq!(check(LK_VIDEO_CODEC_H264, &missing, &info), Err(VIDEO_ERR_INVALID));

        // Native support needs both native callbacks; one without the other is refused.
        assert_eq!(check(LK_VIDEO_CODEC_H264, &cb, &encoder_info(true)), Err(VIDEO_ERR_INVALID));
        let mut half = cb;
        half.native_to_i420 = Some(t_to_i420);
        assert_eq!(check(LK_VIDEO_CODEC_H264, &half, &info), Err(VIDEO_ERR_INVALID));
        half.release_native = Some(t_release);
        assert_eq!(check(LK_VIDEO_CODEC_H264, &half, &encoder_info(true)), Ok(()));

        let bad = [0xffu8, 0];
        let mut bad_name = info;
        bad_name.implementation_name = bad.as_ptr() as *const c_char;
        assert_eq!(check(LK_VIDEO_CODEC_H264, &cb, &bad_name), Err(VIDEO_ERR_INVALID));
    }

    #[test]
    fn decoder_registration_is_validated() {
        let cb = decoder_callbacks();
        assert!(unsafe { validate_decoder_registration(LK_VIDEO_CODEC_H264, &cb) }.is_ok());
        assert_eq!(unsafe { validate_decoder_registration(LK_VIDEO_CODEC_VP9, &cb) }.err().map(|e| e.0), Some(VIDEO_ERR_CODEC));
        let mut missing = cb;
        missing.decode = None;
        assert_eq!(unsafe { validate_decoder_registration(LK_VIDEO_CODEC_H264, &missing) }.err().map(|e| e.0), Some(VIDEO_ERR_INVALID));
        let mut small = cb;
        small.struct_size = 8;
        assert_eq!(unsafe { validate_decoder_registration(LK_VIDEO_CODEC_H264, &small) }.err().map(|e| e.0), Some(VIDEO_ERR_INVALID));
    }

    #[test]
    fn host_h264_enables_h264_tracks_without_simulcast_and_registration_freezes() {
        let _lock = HOST_CODEC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_host_codecs(|| {});
        let enc = unsafe { validate_encoder_registration(LK_VIDEO_CODEC_H264, &encoder_callbacks(), &encoder_info(false)) }.unwrap();
        let mut forwarded = 0;
        register_host_encoder(LK_VIDEO_CODEC_H264, enc, |_| { forwarded += 1; Ok(()) }).unwrap();
        assert_eq!(forwarded, 1);
        // A backend refusal is passed through and nothing is recorded.
        let e = register_host_encoder(LK_VIDEO_CODEC_AV1, enc, |_| Err((VIDEO_ERR_INVALID, "no".into()))).unwrap_err();
        assert_eq!(e.0, VIDEO_ERR_INVALID);
        assert!(!host_encoder_registered(LK_VIDEO_CODEC_AV1));

        let p = unsafe { validate_video_config(&config(640, 480, LK_VIDEO_CODEC_H264)) }.unwrap();
        assert_eq!(p.codec, VideoCodecKind::H264);
        let mut c = config(640, 480, LK_VIDEO_CODEC_H264);
        c.simulcast = 1;
        assert_eq!(unsafe { validate_video_config(&c) }.unwrap_err().0, VIDEO_ERR_INVALID);
        // Simulcast stays available for software codecs.
        let mut c = config(640, 480, LK_VIDEO_CODEC_VP8);
        c.simulcast = 1;
        assert!(unsafe { validate_video_config(&c) }.is_ok());

        freeze_host_codecs();
        let e = register_host_encoder(LK_VIDEO_CODEC_VP8, enc, |_| panic!("not forwarded after freeze")).unwrap_err();
        assert_eq!(e.0, VIDEO_ERR_TOO_LATE);
        let dec = unsafe { validate_decoder_registration(LK_VIDEO_CODEC_H264, &decoder_callbacks()) }.unwrap();
        assert_eq!(register_host_decoder(LK_VIDEO_CODEC_H264, dec, |_| Ok(())).unwrap_err().0, VIDEO_ERR_TOO_LATE);
        reset_host_codecs(|| {});
        assert!(!host_encoder_registered(LK_VIDEO_CODEC_H264));
    }

    #[test]
    fn encoded_and_decoded_frames_are_validated() {
        let info = LkEncodedInfo { struct_size: 32, rtp_timestamp: 9, capture_time_us: 1, width: 0, height: 0, keyframe: 1, qp: -1 };
        let au = [0u8, 0, 0, 1, 0x65];
        assert_eq!(unsafe { validate_encoded(au.as_ptr(), au.len(), &info) }.unwrap().rtp_timestamp, 9);
        assert!(unsafe { validate_encoded(au.as_ptr(), 0, &info) }.is_err());
        assert!(unsafe { validate_encoded(std::ptr::null(), 5, &info) }.is_err());
        assert!(unsafe { validate_encoded(au.as_ptr(), au.len(), &LkEncodedInfo { struct_size: 16, ..info }) }.is_err());

        let (y, u, v) = (vec![1u8; 4 * 2], vec![2u8; 2], vec![3u8; 2]);
        let p = planes(4, 2, &y, &u, &v);
        assert!(unsafe { validate_decoded(&p) }.is_ok());
        assert!(unsafe { validate_decoded(&planes(0, 2, &y, &u, &v)) }.is_err());
        assert!(unsafe { validate_decoded(std::ptr::null()) }.is_err());
    }

    #[test]
    fn native_frames_are_checked() {
        let mut x = 0u8;
        let f = &mut x as *mut u8 as *mut c_void;
        assert!(validate_native(f, 64, 32, 64, 32).is_ok());
        assert_eq!(validate_native(std::ptr::null_mut(), 64, 32, 64, 32).unwrap_err().0, VIDEO_ERR_INVALID);
        assert_eq!(validate_native(f, 64, 33, 64, 32).unwrap_err().0, VIDEO_ERR_INVALID);
    }
}
