//! Stub backend builds on any platform without pulling LiveKit deps.

use std::os::raw::{c_char, c_int, c_void, c_float};
use std::ffi::CString;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::video_common::*;

#[repr(C)]
pub struct LkResult { pub code: c_int, pub message: *const c_char }
fn ok() -> LkResult { LkResult { code: 0, message: std::ptr::null() } }
fn err(msg: &str, code: i32) -> LkResult {
    let c = CString::new(msg).unwrap_or_else(|_| CString::new("ffi error").unwrap());
    LkResult { code, message: c.into_raw() }
}

/// # Safety
/// The caller must ensure that `p` is either NULL or a valid pointer
/// previously allocated by this FFI layer via CString::into_raw.
#[no_mangle]
pub unsafe extern "C" fn lk_free_str(p: *mut c_char) {
    if !p.is_null() {
        let _ = CString::from_raw(p);
    }
}

#[repr(C)] pub enum LkReliability { Reliable = 0, Lossy = 1 }
#[repr(C)] pub enum LkRole { Auto = 0, Publisher = 1, Subscriber = 2, Both = 3 }
#[repr(C)] pub enum LkConnectionState { Connecting = 0, Connected = 1, Reconnecting = 2, Disconnected = 3, Failed = 4 }
#[repr(C)] pub enum LkParticipantEvent { Joined = 0, Left = 1 }
#[repr(C)] pub enum LkLogLevel { Error = 0, Warn = 1, Info = 2, Debug = 3, Trace = 4 }
#[repr(C)] pub struct LkClientHandle { _private: [u8;0] }

#[repr(C)]
pub struct LkAudioStats {
    pub sample_rate: c_int,
    pub channels: c_int,
    pub ring_capacity_frames: c_int,
    pub ring_queued_frames: c_int,
    pub underruns: c_int,
    pub overruns: c_int,
}

#[repr(C)]
pub struct LkDataStats {
    pub reliable_sent_bytes: i64,
    pub reliable_dropped: i64,
    pub lossy_sent_bytes: i64,
    pub lossy_dropped: i64,
}

#[repr(C)]
pub struct LkAudioTrackConfig {
    pub track_name: *const c_char,
    pub sample_rate: c_int,
    pub channels: c_int,
    pub buffer_ms: c_int,
}

#[repr(C)]
pub struct LkAudioTrackHandle {
    _private: [u8; 0],
}

struct ClientState { connected: bool }
struct Client(std::sync::Arc<std::sync::Mutex<ClientState>>);

#[no_mangle] pub extern "C" fn lk_client_create() -> *mut LkClientHandle {
    let state = ClientState { connected: false };
    let boxed = Box::new(Client(Arc::new(Mutex::new(state))));
    Box::into_raw(boxed) as *mut LkClientHandle
}

#[no_mangle] pub extern "C" fn lk_client_destroy(client: *mut LkClientHandle) {
    if client.is_null() { return; }
    unsafe { drop(Box::from_raw(client as *mut Client)); }
}

#[no_mangle] pub extern "C" fn lk_client_set_data_callback(
    _client: *mut LkClientHandle,
    _cb: Option<extern "C" fn(user:*mut c_void, bytes:*const u8, len:usize)>,
    _user: *mut c_void
) -> LkResult { ok() }

#[no_mangle] pub extern "C" fn lk_client_set_data_callback_ex(
    _client: *mut LkClientHandle,
    _cb: Option<extern "C" fn(user:*mut c_void, label:*const c_char, reliability: LkReliability, bytes:*const u8, len:usize)>,
    _user: *mut c_void
) -> LkResult { ok() }

#[no_mangle] pub extern "C" fn lk_client_set_audio_callback(
    _client: *mut LkClientHandle,
    _cb: Option<extern "C" fn(user:*mut c_void, pcm:*const i16, frames_per_channel:usize, channels:c_int, sample_rate:c_int)>,
    _user: *mut c_void
) -> LkResult { ok() }

#[no_mangle] pub extern "C" fn lk_client_set_audio_callback_ex(
    _client: *mut LkClientHandle,
    _cb: Option<extern "C" fn(user:*mut c_void, pcm:*const i16, frames_per_channel:usize, channels:c_int, sample_rate:c_int, participant_name:*const c_char, track_name:*const c_char)>,
    _user: *mut c_void
) -> LkResult { ok() }

#[no_mangle] pub extern "C" fn lk_set_audio_format_change_callback(
    _client: *mut LkClientHandle,
    _cb: Option<extern "C" fn(user:*mut c_void, sample_rate:c_int, channels:c_int)>,
    _user: *mut c_void
) -> LkResult { ok() }

#[no_mangle] pub extern "C" fn lk_set_connection_callback(
    _client: *mut LkClientHandle,
    _cb: Option<extern "C" fn(user:*mut c_void, state:LkConnectionState, reason_code:c_int, message:*const c_char)>,
    _user: *mut c_void
) -> LkResult { ok() }

#[no_mangle] pub extern "C" fn lk_connect(client:*mut LkClientHandle, _url:*const c_char, _token:*const c_char) -> LkResult {
    if client.is_null() { return err("client null", 1); }
    let c = unsafe { &*(client as *const Client) };
    let mut g = c.0.lock().unwrap();
    g.connected = true;
    freeze_host_codecs();
    ok()
}

#[no_mangle] pub extern "C" fn lk_connect_with_role(
    client:*mut LkClientHandle,
    _url:*const c_char,
    _token:*const c_char,
    _role: LkRole
) -> LkResult {
    if client.is_null() { return err("client null", 1); }
    let c = unsafe { &*(client as *const Client) };
    let mut g = c.0.lock().unwrap();
    g.connected = true;
    freeze_host_codecs();
    ok()
}

#[no_mangle] pub extern "C" fn lk_disconnect(client:*mut LkClientHandle) -> LkResult {
    if client.is_null() { return err("client null", 1); }
    let c = unsafe { &*(client as *const Client) };
    let mut g = c.0.lock().unwrap();
    g.connected = false;
    ok()
}

#[no_mangle] pub extern "C" fn lk_client_is_ready(client:*mut LkClientHandle) -> c_int {
    if client.is_null() { return 0; }
    let c = unsafe { &*(client as *const Client) };
    let g = c.0.lock().unwrap();
    if g.connected { 1 } else { 0 }
}

#[no_mangle] pub extern "C" fn lk_set_audio_publish_options(
    _client:*mut LkClientHandle,
    _bitrate_bps:c_int,
    _enable_dtx:c_int,
    _stereo:c_int
) -> LkResult { ok() }

#[no_mangle] pub extern "C" fn lk_set_audio_output_format(
    _client:*mut LkClientHandle,
    _sample_rate:c_int,
    _channels:c_int
) -> LkResult { ok() }

#[no_mangle] pub extern "C" fn lk_publish_audio_pcm_i16(
    client:*mut LkClientHandle,
    _pcm:*const i16,
    _frames_per_ch: usize,
    channels:c_int,
    sample_rate:c_int
) -> LkResult {
    if client.is_null() { return err("client null", 1); }
    if channels <= 0 || sample_rate <= 0 { return err("bad params", 3); }
    ok()
}

#[no_mangle]
pub extern "C" fn lk_audio_track_create(
    client: *mut LkClientHandle,
    _config: *const LkAudioTrackConfig,
    out_track: *mut *mut LkAudioTrackHandle,
) -> LkResult {
    if client.is_null() { return err("client null", 1); }
    if out_track.is_null() { return err("out_track null", 1); }
    unsafe {
        *out_track = Box::into_raw(Box::new(LkAudioTrackHandle { _private: [] }));
    }
    ok()
}

#[no_mangle]
pub extern "C" fn lk_audio_track_destroy(track: *mut LkAudioTrackHandle) -> LkResult {
    if track.is_null() {
        return err("track null", 1);
    }
    unsafe {
        drop(Box::from_raw(track));
    }
    ok()
}

#[no_mangle]
pub extern "C" fn lk_audio_track_publish_pcm_i16(
    track: *mut LkAudioTrackHandle,
    _pcm: *const i16,
    _frames_per_channel: usize,
) -> LkResult {
    if track.is_null() {
        return err("track null", 1);
    }
    ok()
}

#[no_mangle] pub extern "C" fn lk_send_data(
    client:*mut LkClientHandle,
    _bytes:*const u8,
    _len: usize,
    _rel: LkReliability
) -> LkResult {
    if client.is_null() { return err("client null", 1); }
    ok()
}

#[no_mangle] pub extern "C" fn lk_send_data_ex(
    client:*mut LkClientHandle,
    _bytes:*const u8,
    _len: usize,
    _rel: LkReliability,
    _ordered: c_int,
    _label: *const c_char
) -> LkResult {
    if client.is_null() { return err("client null", 1); }
    ok()
}

#[no_mangle] pub extern "C" fn lk_set_default_data_labels(
    _client:*mut LkClientHandle,
    _reliable_label: *const c_char,
    _lossy_label: *const c_char
) -> LkResult { ok() }

#[no_mangle] pub extern "C" fn lk_set_participant_callback(
    _client:*mut LkClientHandle,
    _cb: Option<extern "C" fn(user:*mut c_void, event:LkParticipantEvent, identity:*const c_char, name:*const c_char)>,
    _user: *mut c_void
) -> LkResult { ok() }

#[no_mangle] pub extern "C" fn lk_set_lossy_unreliable(
    _client:*mut LkClientHandle,
    _enable: c_int
) -> LkResult { ok() }

#[no_mangle] pub extern "C" fn lk_set_send_timeout_ms(
    _client:*mut LkClientHandle,
    _timeout_ms: c_int
) -> LkResult { ok() }

#[no_mangle] pub extern "C" fn lk_set_reconnect_backoff(
    _client:*mut LkClientHandle,
    _initial_ms: c_int,
    _max_ms: c_int,
    _multiplier: c_float
) -> LkResult { ok() }

#[no_mangle] pub extern "C" fn lk_refresh_token(
    _client:*mut LkClientHandle,
    _token: *const c_char
) -> LkResult { err("Token refresh not supported in stub backend", 501) }

#[no_mangle] pub extern "C" fn lk_set_role(
    _client:*mut LkClientHandle,
    _role: LkRole,
    _auto_subscribe: c_int
) -> LkResult { err("Dynamic role switching not supported in stub backend", 501) }

#[no_mangle] pub extern "C" fn lk_set_log_level(
    _client:*mut LkClientHandle,
    _level: LkLogLevel
) -> LkResult { ok() }

/// # Safety
/// The caller must ensure `out_stats` points to valid writable memory.
#[no_mangle] pub unsafe extern "C" fn lk_get_audio_stats(
    client:*mut LkClientHandle,
    out_stats: *mut LkAudioStats
) -> LkResult {
    if client.is_null() { return err("client null", 1); }
    if out_stats.is_null() { return err("out_stats null", 1); }
    *out_stats = LkAudioStats {
        sample_rate: 0,
        channels: 0,
        ring_capacity_frames: 0,
        ring_queued_frames: 0,
        underruns: 0,
        overruns: 0,
    };
    ok()
}

/// # Safety
/// The caller must ensure `out_stats` points to valid writable memory.
#[no_mangle] pub unsafe extern "C" fn lk_get_data_stats(
    client:*mut LkClientHandle,
    out_stats: *mut LkDataStats
) -> LkResult {
    if client.is_null() { return err("client null", 1); }
    if out_stats.is_null() { return err("out_stats null", 1); }
    *out_stats = LkDataStats {
        reliable_sent_bytes: 0,
        reliable_dropped: 0,
        lossy_sent_bytes: 0,
        lossy_dropped: 0,
    };
    ok()
}

// --------- Video (validates like the LiveKit backend; frames go nowhere) ---------

pub struct LkVideoTrackHandle {
    width: u32,
    height: u32,
    codec: c_int,
    captured: AtomicU64,
}

fn video_err((code, msg): VideoError) -> LkResult { err(&msg, code) }

/// # Safety
/// `config` is NULL or a valid LkVideoTrackConfig of at least `struct_size` bytes.
#[no_mangle]
pub unsafe extern "C" fn lk_video_track_create(
    client: *mut LkClientHandle,
    config: *const LkVideoTrackConfig,
    out_track: *mut *mut LkVideoTrackHandle,
) -> LkResult {
    if client.is_null() { return err("client null", 1); }
    if out_track.is_null() { return err("out_track null", VIDEO_ERR_INVALID); }
    let params = match validate_video_config(config) {
        Ok(p) => p,
        Err(e) => return video_err(e),
    };
    let c = &*(client as *const Client);
    if !c.0.lock().unwrap().connected { return err("not connected", VIDEO_ERR_NOT_CONNECTED); }
    *out_track = Box::into_raw(Box::new(LkVideoTrackHandle {
        width: params.width,
        height: params.height,
        codec: params.codec.abi(),
        captured: AtomicU64::new(0),
    }));
    ok()
}

/// # Safety
/// `track` is NULL or a handle from lk_video_track_create that was not destroyed.
#[no_mangle]
pub unsafe extern "C" fn lk_video_track_destroy(track: *mut LkVideoTrackHandle) -> LkResult {
    if !track.is_null() {
        drop(Box::from_raw(track));
    }
    ok()
}

/// # Safety
/// `track` is a live handle; `planes` follows the LkI420Planes contract in livekit_ffi.h.
#[no_mangle]
pub unsafe extern "C" fn lk_video_track_capture_i420(
    track: *mut LkVideoTrackHandle,
    planes: *const LkI420Planes,
    _capture_time_us: i64,
) -> LkResult {
    if track.is_null() { return err("track null", 1); }
    let t = &*track;
    if let Err(e) = validate_i420_planes(planes, t.width, t.height) { return video_err(e); }
    t.captured.fetch_add(1, Ordering::Relaxed);
    ok()
}

/// # Safety
/// `track` is a live handle; `data` holds `stride * height` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn lk_video_track_capture_bgra(
    track: *mut LkVideoTrackHandle,
    data: *const u8,
    stride: u32,
    width: u32,
    height: u32,
    _capture_time_us: i64,
) -> LkResult {
    if track.is_null() { return err("track null", 1); }
    let t = &*track;
    if let Err(e) = validate_bgra(data, stride, width, height, t.width, t.height) { return video_err(e); }
    t.captured.fetch_add(1, Ordering::Relaxed);
    ok()
}

/// # Safety
/// `track` is a live handle; `out_stats` is NULL or points to a writable LkVideoStats.
#[no_mangle]
pub unsafe extern "C" fn lk_get_video_stats(track: *mut LkVideoTrackHandle, out_stats: *mut LkVideoStats) -> LkResult {
    if track.is_null() { return err("track null", 1); }
    let stats = LkVideoStats { frames_captured: (*track).captured.load(Ordering::Relaxed), ..Default::default() };
    match write_video_stats(out_stats, stats) {
        Ok(()) => ok(),
        Err(e) => video_err(e),
    }
}

/// # Safety
/// `track` is a live handle; `native_frame` is the host's.
#[no_mangle]
pub unsafe extern "C" fn lk_video_track_capture_native(
    track: *mut LkVideoTrackHandle,
    native_frame: *mut c_void,
    width: u32,
    height: u32,
    _capture_time_us: i64,
) -> LkResult {
    if track.is_null() { return err("track null", 1); }
    let t = &*track;
    if let Err(e) = validate_native(native_frame, width, height, t.width, t.height) { return video_err(e); }
    let release = host_encoder(t.codec).and_then(|e| e.callbacks.release_native.map(|r| (r, e.callbacks.user)));
    let Some((release, user)) = release else {
        return err("no host encoder with native_to_i420/release_native is registered for the track's codec", VIDEO_ERR_CODEC);
    };
    // Accepted: the frame goes nowhere, so it is released at once.
    release(user, native_frame);
    t.captured.fetch_add(1, Ordering::Relaxed);
    ok()
}

/// # Safety
/// `callbacks` and `info` are NULL or valid for their struct_size.
#[no_mangle]
pub unsafe extern "C" fn lk_register_video_encoder(
    codec: c_int,
    callbacks: *const LkVideoEncoderCallbacks,
    info: *const LkEncoderInfo,
) -> LkResult {
    let r = validate_encoder_registration(codec, callbacks, info).and_then(|enc| register_host_encoder(codec, enc, |_| Ok(())));
    match r { Ok(()) => ok(), Err(e) => video_err(e) }
}

/// # Safety
/// `callbacks` is NULL or valid for its struct_size.
#[no_mangle]
pub unsafe extern "C" fn lk_register_video_decoder(codec: c_int, callbacks: *const LkVideoDecoderCallbacks) -> LkResult {
    let r = validate_decoder_registration(codec, callbacks).and_then(|dec| register_host_decoder(codec, dec, |_| Ok(())));
    match r { Ok(()) => ok(), Err(e) => video_err(e) }
}

/// The stub never creates encoders, so no sink is active.
#[no_mangle]
pub extern "C" fn lk_encoder_deliver(_sink: *mut LkEncoderSink, _data: *const u8, _len: usize, _info: *const LkEncodedInfo) -> c_int {
    VIDEO_ERR_INACTIVE
}

/// The stub never creates decoders, so no sink is active.
#[no_mangle]
pub extern "C" fn lk_decoder_deliver(_sink: *mut LkDecoderSink, _frame: *const LkI420Planes, _rtp_timestamp: u32) -> c_int {
    VIDEO_ERR_INACTIVE
}

#[no_mangle] pub extern "C" fn lk_client_set_video_callback(
    client:*mut LkClientHandle,
    _cb: Option<LkVideoFrameCallback>,
    _user: *mut c_void
) -> LkResult {
    if client.is_null() { return err("client null", 1); }
    ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(w: u32, h: u32, codec: c_int) -> LkVideoTrackConfig {
        LkVideoTrackConfig {
            struct_size: std::mem::size_of::<LkVideoTrackConfig>() as u32,
            track_name: std::ptr::null(),
            width: w,
            height: h,
            max_fps: 0.0,
            max_bitrate_bps: 0,
            codec,
            simulcast: 0,
            source: LK_VIDEO_SOURCE_CAMERA,
        }
    }

    fn free(r: LkResult) -> i32 {
        let code = r.code;
        unsafe { lk_free_str(r.message as *mut c_char) };
        code
    }

    #[test]
    fn video_track_round_trip() {
        let _lock = HOST_CODEC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_host_codecs(|| {});
        let client = lk_client_create();
        let mut track: *mut LkVideoTrackHandle = std::ptr::null_mut();
        unsafe {
            assert_eq!(free(lk_video_track_create(client, &config(4, 2, LK_VIDEO_CODEC_VP8), &mut track)), VIDEO_ERR_NOT_CONNECTED);
            let url = std::ffi::CString::new("ws://stub").unwrap();
            assert_eq!(free(lk_connect(client, url.as_ptr(), url.as_ptr())), 0);
            assert_eq!(free(lk_video_track_create(client, &config(0, 4, LK_VIDEO_CODEC_VP8), &mut track)), VIDEO_ERR_INVALID);
            assert_eq!(free(lk_video_track_create(client, &config(4, 4, LK_VIDEO_CODEC_H264), &mut track)), VIDEO_ERR_CODEC);
            assert!(track.is_null());
            assert_eq!(free(lk_video_track_create(client, &config(4, 2, LK_VIDEO_CODEC_VP8), &mut track)), 0);
            let bgra = [0u8; 4 * 4 * 2];
            assert_eq!(free(lk_video_track_capture_bgra(track, bgra.as_ptr(), 16, 4, 2, 0)), 0);
            assert_eq!(free(lk_video_track_capture_bgra(track, bgra.as_ptr(), 16, 4, 3, 0)), VIDEO_ERR_INVALID);
            let mut stats = LkVideoStats { struct_size: std::mem::size_of::<LkVideoStats>() as u32, ..Default::default() };
            assert_eq!(free(lk_get_video_stats(track, &mut stats)), 0);
            assert_eq!(stats.frames_captured, 1);
            assert_eq!(free(lk_video_track_destroy(track)), 0);
        }
        lk_client_destroy(client);
    }

    static RELEASED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    unsafe extern "C" fn create(_: *mut c_void, _: *const LkEncoderSettings, _: *mut LkEncoderSink, _: *mut *mut c_void) -> c_int { 0 }
    unsafe extern "C" fn encode(_: *mut c_void, _: *mut c_void, _: *const LkI420Planes, _: u32, _: i64, _: c_int) -> c_int { 0 }
    unsafe extern "C" fn rates(_: *mut c_void, _: u64, _: f64) {}
    unsafe extern "C" fn destroy(_: *mut c_void) {}
    unsafe extern "C" fn to_i420(_: *mut c_void, _: *mut c_void, _: *const LkI420PlanesMut) -> c_int { 0 }
    unsafe extern "C" fn release(_: *mut c_void, frame: *mut c_void) {
        assert_eq!(*(frame as *const u32), 0xC0FFEE);
        RELEASED.fetch_add(1, Ordering::Relaxed);
    }
    unsafe extern "C" fn dcreate(_: *mut c_void, _: c_int, _: *mut LkDecoderSink, _: *mut *mut c_void) -> c_int { 0 }
    unsafe extern "C" fn decode(_: *mut c_void, _: *const u8, _: usize, _: u32, _: c_int) -> c_int { 0 }

    #[test]
    fn host_codecs_register_before_connect_and_release_native_frames() {
        let _lock = HOST_CODEC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_host_codecs(|| {});
        let enc = LkVideoEncoderCallbacks {
            struct_size: std::mem::size_of::<LkVideoEncoderCallbacks>() as u32,
            user: std::ptr::null_mut(),
            create: Some(create),
            encode: Some(encode),
            set_rates: Some(rates),
            destroy: Some(destroy),
            native_to_i420: Some(to_i420),
            release_native: Some(release),
        };
        let info = LkEncoderInfo {
            struct_size: std::mem::size_of::<LkEncoderInfo>() as u32,
            is_hardware_accelerated: 1,
            supports_native_handle: 1,
            requested_resolution_alignment: 2,
            implementation_name: std::ptr::null(),
        };
        let dec = LkVideoDecoderCallbacks {
            struct_size: std::mem::size_of::<LkVideoDecoderCallbacks>() as u32,
            user: std::ptr::null_mut(),
            create: Some(dcreate),
            decode: Some(decode),
            destroy: Some(destroy),
        };
        let client = lk_client_create();
        unsafe {
            assert_eq!(free(lk_register_video_encoder(LK_VIDEO_CODEC_VP9, &enc, &info)), VIDEO_ERR_CODEC);
            assert_eq!(free(lk_register_video_encoder(LK_VIDEO_CODEC_H264, &enc, &info)), 0);
            assert_eq!(free(lk_register_video_decoder(LK_VIDEO_CODEC_H264, &dec)), 0);
            let url = std::ffi::CString::new("ws://stub").unwrap();
            assert_eq!(free(lk_connect(client, url.as_ptr(), url.as_ptr())), 0);
            assert_eq!(free(lk_register_video_encoder(LK_VIDEO_CODEC_AV1, &enc, &info)), VIDEO_ERR_TOO_LATE);
            assert_eq!(free(lk_register_video_decoder(LK_VIDEO_CODEC_AV1, &dec)), VIDEO_ERR_TOO_LATE);

            let mut h264: *mut LkVideoTrackHandle = std::ptr::null_mut();
            assert_eq!(free(lk_video_track_create(client, &config(4, 2, LK_VIDEO_CODEC_H264), &mut h264)), 0);
            let mut frame = 0xC0FFEEu32;
            let f = &mut frame as *mut u32 as *mut c_void;
            let before = RELEASED.load(Ordering::Relaxed);
            assert_eq!(free(lk_video_track_capture_native(h264, f, 4, 3, 0)), VIDEO_ERR_INVALID);
            assert_eq!(RELEASED.load(Ordering::Relaxed), before, "a refused frame stays the caller's");
            assert_eq!(free(lk_video_track_capture_native(h264, f, 4, 2, 0)), 0);
            assert_eq!(RELEASED.load(Ordering::Relaxed), before + 1);

            let mut vp8: *mut LkVideoTrackHandle = std::ptr::null_mut();
            assert_eq!(free(lk_video_track_create(client, &config(4, 2, LK_VIDEO_CODEC_VP8), &mut vp8)), 0);
            assert_eq!(free(lk_video_track_capture_native(vp8, f, 4, 2, 0)), VIDEO_ERR_CODEC);

            let au = [0u8, 0, 0, 1, 0x65];
            assert_eq!(lk_encoder_deliver(f, au.as_ptr(), au.len(), std::ptr::null()), VIDEO_ERR_INACTIVE);
            assert_eq!(lk_decoder_deliver(f, std::ptr::null(), 0), VIDEO_ERR_INACTIVE);
            assert_eq!(free(lk_video_track_destroy(h264)), 0);
            assert_eq!(free(lk_video_track_destroy(vp8)), 0);
        }
        lk_client_destroy(client);
        reset_host_codecs(|| {});
    }
}
