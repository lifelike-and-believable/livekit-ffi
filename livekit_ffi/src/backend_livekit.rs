//! LiveKit backend with lock-free SPSC ring buffer for audio frames.
//! Producer: FFI call (UE thread) → push PCM i16 into ring (non-blocking).
//! Consumer: Tokio task → every 10ms pops N samples and feeds NativeAudioSource.
//! Underruns are zero-padded; overflow drops tail to avoid stalling UE audio.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void, c_float};
use std::ptr;
use std::sync::atomic::{AtomicI32, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use once_cell::sync::OnceCell;
use rtrb::{Consumer, Producer, RingBuffer};
use tokio::{
    runtime::Runtime,
    task::JoinHandle,
    time::{interval, Duration},
};
use futures::StreamExt;

use livekit::options::TrackPublishOptions;
use livekit::prelude::*;
use livekit::RoomOptions;
use livekit::{ByteStreamWriter, StreamByteOptions, StreamWriter};
use livekit::{DataPacket, DataPacketKind, RoomEvent};
// use livekit::data_stream::ByteStreamReader; // not currently used
use livekit::StreamReader;
use livekit::webrtc::audio_source::{native::NativeAudioSource, AudioSourceOptions, RtcAudioSource};
use livekit::webrtc::prelude::AudioFrame;
use livekit::webrtc::audio_stream::native::NativeAudioStream;
use livekit::options::{compute_appropriate_encoding, AudioEncoding, VideoCodec, VideoEncoding};
use livekit::webrtc::native::host_video_codec as hvc;
use livekit::webrtc::native::yuv_helper;
use livekit::webrtc::stats::{QualityLimitationReason, RtcStats};
use livekit::webrtc::video_frame::native::VideoFrameBufferExt;
use livekit::webrtc::video_frame::native::NativeBuffer;
use livekit::webrtc::video_frame::{I420Buffer, VideoBuffer, VideoFrame, VideoRotation};
use livekit::webrtc::video_source::{native::NativeVideoSource, RtcVideoSource, VideoResolution};
use livekit::webrtc::video_stream::native::NativeVideoStream;
use futures::FutureExt;

use crate::video_common::*;

// --------- Internal logging helpers (gated by LkLogLevel) ---------
// A message is emitted if msg_level <= current level. Default level is Error (quiet).
macro_rules! lk_log {
    ($state:expr, $level:expr, $($arg:tt)*) => {{
        if ($level as i32) <= ($state.log_level as i32) {
            println!("[livekit_ffi] {}", format_args!($($arg)*));
        }
    }};
}
macro_rules! lk_log_arc {
    ($arc:expr, $level:expr, $($arg:tt)*) => {{
        if let Ok(__g) = $arc.lock() {
            if ($level as i32) <= (__g.log_level as i32) {
                println!("[livekit_ffi] {}", format_args!($($arg)*));
            }
        }
    }};
}

// --------- C ABI surface ---------

#[repr(C)]
pub struct LkResult {
    pub code: c_int,
    pub message: *const c_char,
}

fn ok() -> LkResult {
    LkResult {
        code: 0,
        message: ptr::null(),
    }
}
fn err(code: i32, msg: &str) -> LkResult {
    let c = CString::new(msg).unwrap_or_else(|_| CString::new("ffi error").unwrap());
    LkResult {
        code,
        message: c.into_raw(),
    }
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

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub enum LkReliability {
    Reliable = 0,
    Lossy = 1,
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub enum LkRole {
    Auto = 0,
    Publisher = 1,
    Subscriber = 2,
    Both = 3,
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub enum LkConnectionState {
    Connecting = 0,
    Connected = 1,
    Reconnecting = 2,
    Disconnected = 3,
    Failed = 4,
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub enum LkParticipantEvent {
    Joined = 0,
    Left = 1,
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub enum LkLogLevel {
    Error = 0,
    Warn = 1,
    Info = 2,
    Debug = 3,
    Trace = 4,
}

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

struct AudioTrackHandleRef {
    client: Arc<Mutex<ClientState>>,
    track_id: u64,
}

#[repr(C)]
pub struct LkAudioTrackHandle(AudioTrackHandleRef);

#[repr(C)]
pub struct LkClientHandle {
    _private: [u8; 0],
}

// --------- Internal state ---------

struct AudioRing {
    prod: Producer<i16>,
    capacity_frames: usize,
    underruns: Arc<AtomicI32>,
    overruns: Arc<AtomicI32>,
}

impl AudioRing {
    fn queued_frames(&self, channels: u32) -> usize {
        if channels == 0 {
            return 0;
        }
        let total_samples = self.capacity_frames.saturating_mul(channels as usize);
        let free_slots = self.prod.slots();
        let used_samples = total_samples.saturating_sub(free_slots);
        used_samples / channels as usize
    }

    /// Queues whole frames only: half a frame would shift every later sample by one channel.
    fn push_frames(&mut self, data: &[i16], channels: u32) {
        let n = whole_frames(self.prod.slots().min(data.len()), channels);
        if n < data.len() {
            self.overruns.fetch_add(1, Ordering::Relaxed);
        }
        if let Ok(chunk) = self.prod.write_chunk_uninit(n) {
            chunk.fill_from_iter(data[..n].iter().copied());
        }
    }
}

/// `samples` rounded down to whole interleaved frames.
fn whole_frames(samples: usize, channels: u32) -> usize {
    samples - samples % channels.max(1) as usize
}

/// Moves whole frames from the ring into `out`; returns the samples written.
fn pop_frames(cons: &mut Consumer<i16>, out: &mut [i16], channels: u32) -> usize {
    let n = whole_frames(cons.slots().min(out.len()), channels);
    let Ok(chunk) = cons.read_chunk(n) else { return 0; };
    for (dst, src) in out.iter_mut().zip(chunk) {
        *dst = src;
    }
    n
}

#[allow(dead_code)]
struct AudioPipeline {
    label: String,
    sample_rate: u32,
    channels: u32,
    ring: AudioRing,
    local_track: LocalAudioTrack,
    src: NativeAudioSource,
    worker: JoinHandle<()>,
}

impl Drop for AudioPipeline {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl AudioPipeline {
    fn push(&mut self, data: &[i16]) -> Result<()> {
        if data.len() % self.channels as usize != 0 {
            anyhow::bail!(
                "pcm payload len {} is not divisible by channel count {}",
                data.len(),
                self.channels
            );
        }
        self.ring.push_frames(data, self.channels);
        Ok(())
    }
}

struct UserPtr(*mut c_void);
unsafe impl Send for UserPtr {}
unsafe impl Sync for UserPtr {}

#[derive(Clone)]
struct AudioPublishOptions {
    bitrate_bps: i32,
    enable_dtx: bool,
}

#[derive(Clone)]
struct AudioOutputFormat {
    sample_rate: i32,
    channels: i32,
}

impl Default for AudioOutputFormat {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 1,
        }
    }
}

#[derive(Clone)]
struct DataLabels {
    reliable: String,
    lossy: String,
}

impl Default for DataLabels {
    fn default() -> Self {
        Self {
            reliable: "mocap-bin-reliable".to_string(),
            lossy: "mocap-bin-lossy".to_string(),
        }
    }
}

struct DataStatsCounters {
    reliable_sent_bytes: AtomicI64,
    reliable_dropped: AtomicI64,
    lossy_sent_bytes: AtomicI64,
    lossy_dropped: AtomicI64,
}

impl Default for DataStatsCounters {
    fn default() -> Self {
        Self {
            reliable_sent_bytes: AtomicI64::new(0),
            reliable_dropped: AtomicI64::new(0),
            lossy_sent_bytes: AtomicI64::new(0),
            lossy_dropped: AtomicI64::new(0),
        }
    }
}

/// Fences user callbacks off from lk_disconnect / lk_client_destroy.
///
/// Every event loop and audio task records the generation it was started under and
/// delivers callbacks through `run`. `retire` bumps the generation and then waits for
/// any callback in flight, so once it returns no callback from an earlier session can
/// start. Callbacks run without the client lock held, which lets a callback that
/// queues work to another thread do so without deadlocking against FFI calls.
struct CallbackGate {
    generation: AtomicU64,
    dispatch: Mutex<()>,
}

impl CallbackGate {
    fn new() -> Self {
        Self { generation: AtomicU64::new(0), dispatch: Mutex::new(()) }
    }

    fn current(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    fn run<F: FnOnce()>(&self, generation: u64, f: F) {
        let _d = self.dispatch.lock().unwrap_or_else(|e| e.into_inner());
        if self.generation.load(Ordering::SeqCst) == generation {
            f();
        }
    }

    fn retire(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        drop(self.dispatch.lock().unwrap_or_else(|e| e.into_inner()));
    }
}

/// Copies a callback out of the client state so it can be invoked after the lock is released.
fn cb_copy<F: Copy>(slot: &Option<(F, UserPtr)>) -> Option<(F, *mut c_void)> {
    slot.as_ref().map(|(f, u)| (*f, u.0))
}

/// Upper bound for reading one incoming byte stream. The SDK never closes a stream whose
/// trailer is lost (e.g. the sender's session was replaced mid-stream), and streams are
/// read in order on the event loop, so without a bound one lost trailer would stall every
/// later event.
const STREAM_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// Default bound for lk_send_data / lk_send_data_ex (see lk_set_send_timeout_ms).
const DEFAULT_SEND_TIMEOUT_MS: u64 = 1_000;

struct ClientState {
    room: Option<Room>,
    audio_tracks: HashMap<u64, AudioPipeline>,
    default_audio_track_id: Option<u64>,
    /// Held while the default audio track is created, so two first publishes make one track.
    default_audio_create: Arc<Mutex<()>>,
    next_audio_track_id: u64,
    video_tracks: HashMap<u64, VideoPipeline>,
    next_video_track_id: u64,
    rt: Arc<Runtime>,
    
    // Callbacks
    data_cb: Option<(extern "C" fn(*mut c_void, *const u8, usize), UserPtr)>,
    data_cb_ex: Option<(extern "C" fn(*mut c_void, *const c_char, LkReliability, *const u8, usize), UserPtr)>,
    audio_cb: Option<(extern "C" fn(*mut c_void, *const i16, usize, c_int, c_int), UserPtr)>,
    audio_cb_ex: Option<(extern "C" fn(*mut c_void, *const i16, usize, c_int, c_int, *const c_char, *const c_char), UserPtr)>,
    audio_format_change_cb: Option<(extern "C" fn(*mut c_void, c_int, c_int), UserPtr)>,
    connection_cb: Option<(extern "C" fn(*mut c_void, LkConnectionState, c_int, *const c_char), UserPtr)>,
    participant_cb: Option<(extern "C" fn(*mut c_void, LkParticipantEvent, *const c_char, *const c_char), UserPtr)>,
    video_cb: Option<(LkVideoFrameCallback, UserPtr)>,
    gate: Arc<CallbackGate>,
    
    // Configuration
    role: LkRole,
    /// None until lk_set_audio_publish_options: the SDK defaults (48 kbps, DTX on).
    audio_publish_opts: Option<AudioPublishOptions>,
    audio_output_format: AudioOutputFormat,
    data_labels: DataLabels,
    log_level: LkLogLevel,
    lossy_unreliable: bool,
    send_timeout_ms: u64,
    
    // Statistics
    data_stats: Arc<DataStatsCounters>,
}

struct Client(Arc<Mutex<ClientState>>);

static RT: OnceCell<Arc<Runtime>> = OnceCell::new();
fn runtime() -> Arc<Runtime> {
    RT.get_or_init(|| Arc::new(Runtime::new().expect("tokio runtime"))).clone()
}

unsafe fn cstr<'a>(p: *const c_char) -> Result<&'a str> {
    if p.is_null() {
        anyhow::bail!("null pointer")
    }
    Ok(CStr::from_ptr(p).to_str()?)
}

// --------- FFI functions ---------

#[no_mangle]
pub extern "C" fn lk_client_create() -> *mut LkClientHandle {
    let state = ClientState {
        room: None,
        audio_tracks: HashMap::new(),
        default_audio_track_id: None,
        next_audio_track_id: 1,
        video_tracks: HashMap::new(),
        next_video_track_id: 1,
        rt: runtime(),
        data_cb: None,
        data_cb_ex: None,
        audio_cb: None,
        audio_cb_ex: None,
        audio_format_change_cb: None,
        connection_cb: None,
        participant_cb: None,
        video_cb: None,
        gate: Arc::new(CallbackGate::new()),
        role: LkRole::Both,
        audio_publish_opts: None,
        default_audio_create: Arc::new(Mutex::new(())),
        audio_output_format: AudioOutputFormat::default(),
        data_labels: DataLabels::default(),
        log_level: LkLogLevel::Error,
        lossy_unreliable: false,
        send_timeout_ms: DEFAULT_SEND_TIMEOUT_MS,
        data_stats: Arc::new(DataStatsCounters::default()),
    };
    let boxed = Box::new(Client(Arc::new(Mutex::new(state))));
    Box::into_raw(boxed) as *mut LkClientHandle
}

#[no_mangle]
pub extern "C" fn lk_client_destroy(client: *mut LkClientHandle) {
    if client.is_null() {
        return;
    }
    let boxed = unsafe { Box::from_raw(client as *mut Client) };
    // Event loops and audio tasks hold their own reference to the state, so retire them
    // explicitly: the header promises no callbacks once this returns.
    let gate = match boxed.0.lock() {
        Ok(g) => g.gate.clone(),
        Err(e) => e.into_inner().gate.clone(),
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        // Called from inside a callback, which holds the dispatch lock on this thread:
        // waiting for it would self-deadlock, so only retire the generation.
        gate.generation.fetch_add(1, Ordering::SeqCst);
    } else {
        gate.retire();
    }
    let (room, rt) = match boxed.0.lock() {
        Ok(mut g) => {
            g.audio_tracks.clear();
            g.video_tracks.clear();
            (g.room.take(), g.rt.clone())
        }
        Err(_) => (None, runtime()),
    };
    if let Some(room) = room {
        // block_on would panic on a runtime thread; there the room is just dropped.
        if tokio::runtime::Handle::try_current().is_err() {
            rt.block_on(async move {
                let _ = room.close().await;
            });
        }
    }
    drop(boxed);
}

#[no_mangle]
pub extern "C" fn lk_client_set_data_callback(
    client: *mut LkClientHandle,
    cb: Option<extern "C" fn(user: *mut c_void, bytes: *const u8, len: usize)>,
    user: *mut c_void,
) -> LkResult {
    if client.is_null() { return err(1, "client null"); }
    let c = unsafe { &*(client as *const Client) };
    let mut g = c.0.lock().unwrap();
    g.data_cb = cb.map(|f| (f, UserPtr(user)));
    ok()
}

#[no_mangle]
pub extern "C" fn lk_client_set_audio_callback(
    client: *mut LkClientHandle,
    cb: Option<extern "C" fn(user: *mut c_void, pcm: *const i16, frames_per_channel: usize, channels: c_int, sample_rate: c_int)>,
    user: *mut c_void,
) -> LkResult {
    if client.is_null() { return err(1, "client null"); }
    let c = unsafe { &*(client as *const Client) };
    let mut g = c.0.lock().unwrap();
    g.audio_cb = cb.map(|f| (f, UserPtr(user)));
    // Clear extended callback if standard callback is set
    if cb.is_some() {
        g.audio_cb_ex = None;
    }
    ok()
}

#[no_mangle]
pub extern "C" fn lk_client_set_audio_callback_ex(
    client: *mut LkClientHandle,
    cb: Option<extern "C" fn(user: *mut c_void, pcm: *const i16, frames_per_channel: usize, channels: c_int, sample_rate: c_int, participant_name: *const c_char, track_name: *const c_char)>,
    user: *mut c_void,
) -> LkResult {
    if client.is_null() { return err(1, "client null"); }
    let c = unsafe { &*(client as *const Client) };
    let mut g = c.0.lock().unwrap();
    g.audio_cb_ex = cb.map(|f| (f, UserPtr(user)));
    // Clear standard callback if extended callback is set
    if cb.is_some() {
        g.audio_cb = None;
    }
    ok()
}

#[no_mangle]
pub extern "C" fn lk_client_set_data_callback_ex(
    client: *mut LkClientHandle,
    cb: Option<extern "C" fn(user: *mut c_void, label: *const c_char, reliability: LkReliability, bytes: *const u8, len: usize)>,
    user: *mut c_void,
) -> LkResult {
    if client.is_null() { return err(1, "client null"); }
    let c = unsafe { &*(client as *const Client) };
    let mut g = c.0.lock().unwrap();
    g.data_cb_ex = cb.map(|f| (f, UserPtr(user)));
    ok()
}

#[no_mangle]
pub extern "C" fn lk_set_audio_format_change_callback(
    client: *mut LkClientHandle,
    cb: Option<extern "C" fn(user: *mut c_void, sample_rate: c_int, channels: c_int)>,
    user: *mut c_void,
) -> LkResult {
    if client.is_null() { return err(1, "client null"); }
    let c = unsafe { &*(client as *const Client) };
    let mut g = c.0.lock().unwrap();
    g.audio_format_change_cb = cb.map(|f| (f, UserPtr(user)));
    ok()
}

#[no_mangle]
pub extern "C" fn lk_set_connection_callback(
    client: *mut LkClientHandle,
    cb: Option<extern "C" fn(user: *mut c_void, state: LkConnectionState, reason_code: c_int, message: *const c_char)>,
    user: *mut c_void,
) -> LkResult {
    if client.is_null() { return err(1, "client null"); }
    let c = unsafe { &*(client as *const Client) };
    let mut g = c.0.lock().unwrap();
    g.connection_cb = cb.map(|f| (f, UserPtr(user)));
    ok()
}

#[no_mangle]
pub extern "C" fn lk_set_participant_callback(
    client: *mut LkClientHandle,
    cb: Option<extern "C" fn(user: *mut c_void, event: LkParticipantEvent, identity: *const c_char, name: *const c_char)>,
    user: *mut c_void,
) -> LkResult {
    if client.is_null() { return err(1, "client null"); }
    let c = unsafe { &*(client as *const Client) };
    let mut g = c.0.lock().unwrap();
    g.participant_cb = cb.map(|f| (f, UserPtr(user)));
    ok()
}

#[no_mangle]
pub extern "C" fn lk_client_set_video_callback(
    client: *mut LkClientHandle,
    cb: Option<LkVideoFrameCallback>,
    user: *mut c_void,
) -> LkResult {
    if client.is_null() { return err(1, "client null"); }
    let c = unsafe { &*(client as *const Client) };
    let mut g = c.0.lock().unwrap();
    g.video_cb = cb.map(|f| (f, UserPtr(user)));
    ok()
}

// --------- Configuration Functions ---------

#[no_mangle]
pub extern "C" fn lk_set_lossy_unreliable(
    client: *mut LkClientHandle,
    enable: c_int,
) -> LkResult {
    if client.is_null() { return err(1, "client null"); }
    let c = unsafe { &*(client as *const Client) };
    let mut g = c.0.lock().unwrap();
    g.lossy_unreliable = enable != 0;
    lk_log!(g, LkLogLevel::Debug, "Lossy transport: {}", if g.lossy_unreliable { "unreliable data packets" } else { "reliable byte streams" });
    ok()
}

#[no_mangle]
pub extern "C" fn lk_set_send_timeout_ms(
    client: *mut LkClientHandle,
    timeout_ms: c_int,
) -> LkResult {
    if client.is_null() { return err(1, "client null"); }
    if timeout_ms < 0 { return err(5, "timeout_ms must be >= 0"); }
    let c = unsafe { &*(client as *const Client) };
    let mut g = c.0.lock().unwrap();
    g.send_timeout_ms = timeout_ms as u64;
    lk_log!(g, LkLogLevel::Debug, "Send timeout set to {} ms (0 = unbounded)", timeout_ms);
    ok()
}

#[no_mangle]
pub extern "C" fn lk_set_audio_publish_options(
    client: *mut LkClientHandle,
    bitrate_bps: c_int,
    enable_dtx: c_int,
    stereo: c_int,
) -> LkResult {
    if client.is_null() { return err(1, "client null"); }
    let c = unsafe { &*(client as *const Client) };
    let mut g = c.0.lock().unwrap();
    g.audio_publish_opts = Some(AudioPublishOptions { bitrate_bps, enable_dtx: enable_dtx != 0 });
    if stereo != 0 {
        // The SDK does not ask the server for stereo Opus (AddTrackRequest.stereo stays unset).
        lk_log!(g, LkLogLevel::Warn, "Stereo audio is not supported by the LiveKit SDK in this build; the track is encoded as mono");
    }
    lk_log!(g, LkLogLevel::Debug, "Audio publish options set: bitrate={}bps, dtx={}, stereo={}", bitrate_bps, enable_dtx != 0, stereo != 0);
    ok()
}

#[no_mangle]
pub extern "C" fn lk_set_audio_output_format(
    client: *mut LkClientHandle,
    sample_rate: c_int,
    channels: c_int,
) -> LkResult {
    if client.is_null() { return err(1, "client null"); }
    if sample_rate <= 0 || channels <= 0 {
        return err(5, "invalid audio output format");
    }
    let c = unsafe { &*(client as *const Client) };
    let mut g = c.0.lock().unwrap();
    g.audio_output_format = AudioOutputFormat {
        sample_rate,
        channels,
    };
    lk_log!(g, LkLogLevel::Debug, "Audio output format set: sr={}Hz, ch={}", sample_rate, channels);
    ok()
}

#[no_mangle]
pub extern "C" fn lk_set_default_data_labels(
    client: *mut LkClientHandle,
    reliable_label: *const c_char,
    lossy_label: *const c_char,
) -> LkResult {
    if client.is_null() { return err(1, "client null"); }
    let c = unsafe { &*(client as *const Client) };
    let mut g = c.0.lock().unwrap();
    
    if !reliable_label.is_null() {
        if let Ok(s) = unsafe { cstr(reliable_label) } {
            g.data_labels.reliable = s.to_string();
        }
    }
    if !lossy_label.is_null() {
        if let Ok(s) = unsafe { cstr(lossy_label) } {
            g.data_labels.lossy = s.to_string();
        }
    }
    
    lk_log!(g, LkLogLevel::Debug, "Data labels set: reliable='{}', lossy='{}'", g.data_labels.reliable, g.data_labels.lossy);
    ok()
}

#[no_mangle]
pub extern "C" fn lk_set_reconnect_backoff(
    client: *mut LkClientHandle,
    _initial_ms: c_int,
    _max_ms: c_int,
    _multiplier: c_float,
) -> LkResult {
    // Note: LiveKit SDK manages reconnection internally; this is a placeholder
    // for future implementation if SDK exposes these controls
    if !client.is_null() {
        let c = unsafe { &*(client as *const Client) };
        if let Ok(g) = c.0.lock() {
            lk_log!(g, LkLogLevel::Trace, "Reconnect backoff configuration requested (not yet implemented)");
        }
    }
    ok()
}

#[no_mangle]
pub extern "C" fn lk_refresh_token(
    _client: *mut LkClientHandle,
    _token: *const c_char,
) -> LkResult {
    // Note: Token refresh at runtime is not currently supported by LiveKit SDK
    // Best practice is to disconnect and reconnect with new token
    err(501, "Token refresh not supported; use disconnect + reconnect")
}

#[no_mangle]
pub extern "C" fn lk_set_role(
    _client: *mut LkClientHandle,
    _role: LkRole,
    _auto_subscribe: c_int,
) -> LkResult {
    // Note: Dynamic role switching without reconnect is not currently supported
    // Best practice is to disconnect and reconnect with new role
    err(501, "Dynamic role switching not supported; use disconnect + reconnect with new role")
}

#[no_mangle]
pub extern "C" fn lk_set_log_level(
    client: *mut LkClientHandle,
    level: LkLogLevel,
) -> LkResult {
    if client.is_null() { return err(1, "client null"); }
    let c = unsafe { &*(client as *const Client) };
    let mut g = c.0.lock().unwrap();
    g.log_level = level;
    lk_log!(g, LkLogLevel::Debug, "Log level set to: {:?}", level);
    ok()
}

// --------- Event loop (shared by sync and async connect) ---------

/// Everything a session's event loop and its audio tasks need to deliver callbacks.
/// Callbacks are copied out under the client lock and invoked after it is released,
/// through the gate, so lk_disconnect can retire them.
#[derive(Clone)]
struct EventCtx {
    client: Arc<Mutex<ClientState>>,
    gate: Arc<CallbackGate>,
    generation: u64,
}

impl EventCtx {
    fn new(client: &Arc<Mutex<ClientState>>, gate: Arc<CallbackGate>, generation: u64) -> Self {
        Self { client: client.clone(), gate, generation }
    }

    fn emit_data(&self, label: &str, reliability: LkReliability, bytes: &[u8]) {
        let (ex, plain) = match self.client.lock() {
            Ok(g) => (cb_copy(&g.data_cb_ex), cb_copy(&g.data_cb)),
            Err(_) => return,
        };
        let label_c = CString::new(label).unwrap_or_default();
        self.gate.run(self.generation, || {
            // The extended callback wins when both are set; no packet reaches both.
            if let Some((cb, user)) = ex {
                cb(user, label_c.as_ptr(), reliability, bytes.as_ptr(), bytes.len());
            } else if let Some((cb, user)) = plain {
                cb(user, bytes.as_ptr(), bytes.len());
            }
        });
    }

    fn emit_connection(&self, state: LkConnectionState, reason_code: c_int, message: Option<&str>) {
        let cb = match self.client.lock() {
            Ok(g) => cb_copy(&g.connection_cb),
            Err(_) => return,
        };
        let Some((cb, user)) = cb else { return; };
        let msg = message.map(|m| CString::new(m).unwrap_or_default());
        self.gate.run(self.generation, || {
            cb(user, state, reason_code, msg.as_ref().map_or(ptr::null(), |m| m.as_ptr()));
        });
    }

    fn emit_participant(&self, event: LkParticipantEvent, identity: &str, name: &str) {
        let cb = match self.client.lock() {
            Ok(g) => cb_copy(&g.participant_cb),
            Err(_) => return,
        };
        let Some((cb, user)) = cb else { return; };
        let identity_c = CString::new(identity).unwrap_or_default();
        let name_c = CString::new(name).unwrap_or_default();
        self.gate.run(self.generation, || {
            cb(user, event, identity_c.as_ptr(), name_c.as_ptr());
        });
    }

    fn emit_audio(&self, pcm: &[i16], frames_per_channel: usize, channels: c_int, sample_rate: c_int, participant: &CStr, track: &CStr) {
        let (ex, plain) = match self.client.lock() {
            Ok(g) => (cb_copy(&g.audio_cb_ex), cb_copy(&g.audio_cb)),
            Err(_) => return,
        };
        self.gate.run(self.generation, || {
            if let Some((cb, user)) = ex {
                cb(user, pcm.as_ptr(), frames_per_channel, channels, sample_rate, participant.as_ptr(), track.as_ptr());
            } else if let Some((cb, user)) = plain {
                cb(user, pcm.as_ptr(), frames_per_channel, channels, sample_rate);
            }
        });
    }
}

fn to_lk_state(state: livekit::ConnectionState) -> LkConnectionState {
    match state {
        livekit::ConnectionState::Disconnected => LkConnectionState::Disconnected,
        livekit::ConnectionState::Connected => LkConnectionState::Connected,
        livekit::ConnectionState::Reconnecting => LkConnectionState::Reconnecting,
    }
}

/// Remote participants already in the room. Room::connect creates them from the join
/// response without dispatching ParticipantConnected, so the loop announces them itself.
fn present_participants(room: &Room) -> Vec<(String, String)> {
    room.remote_participants()
        .values()
        .map(|p| (p.identity().to_string(), p.name()))
        .collect()
}

fn spawn_audio_forwarder(ctx: EventCtx, audio: RemoteAudioTrack, participant_identity: String, track_name: String) -> JoinHandle<()> {
    let (sample_rate, channels) = match ctx.client.lock() {
        Ok(g) => (g.audio_output_format.sample_rate, g.audio_output_format.channels),
        Err(_) => (48_000, 1),
    };
    let rtc = audio.rtc_track();
    tokio::spawn(async move {
        let mut stream = NativeAudioStream::new(rtc, sample_rate, channels);
        let participant_c = CString::new(participant_identity).unwrap_or_default();
        let track_c = CString::new(track_name).unwrap_or_default();
        let mut logged_first = false;
        while let Some(frame) = stream.next().await {
            if ctx.gate.current() != ctx.generation {
                break;
            }
            ctx.emit_audio(
                frame.data.as_ref(),
                frame.samples_per_channel as usize,
                frame.num_channels as c_int,
                frame.sample_rate as c_int,
                &participant_c,
                &track_c,
            );
            if !logged_first {
                lk_log_arc!(ctx.client, LkLogLevel::Debug, "First remote audio frame: sr={}Hz, ch={}, fpc={}", frame.sample_rate, frame.num_channels, frame.samples_per_channel);
                logged_first = true;
            }
        }
    })
}

/// Runs `f` on the frame as I420, converting other formats first. None for formats with
/// no CPU-side conversion (platform-native buffers).
fn with_i420<R>(buffer: &dyn VideoBuffer, f: impl FnOnce(&I420Buffer) -> R) -> Option<R> {
    if let Some(b) = buffer.as_i420() {
        return Some(f(b));
    }
    let converted = if let Some(b) = buffer.as_i420a() {
        b.to_i420()
    } else if let Some(b) = buffer.as_nv12() {
        b.to_i420()
    } else if let Some(b) = buffer.as_i422() {
        b.to_i420()
    } else if let Some(b) = buffer.as_i444() {
        b.to_i420()
    } else if let Some(b) = buffer.as_i010() {
        b.to_i420()
    } else {
        return None;
    };
    Some(f(&converted))
}

fn spawn_video_forwarder(ctx: EventCtx, video: RemoteVideoTrack, participant_identity: String, track_name: String) -> JoinHandle<()> {
    let rtc = video.rtc_track();
    tokio::spawn(async move {
        let mut stream = NativeVideoStream::new(rtc);
        let participant_c = CString::new(participant_identity).unwrap_or_default();
        let track_c = CString::new(track_name).unwrap_or_default();
        let mut logged_first = false;
        let mut logged_unsupported = false;
        while let Some(mut frame) = stream.next().await {
            // A callback that falls behind skips to the newest frame instead of queueing.
            while let Some(Some(newer)) = stream.next().now_or_never() {
                frame = newer;
            }
            if ctx.gate.current() != ctx.generation {
                break;
            }
            let cb = match ctx.client.lock() {
                Ok(g) => cb_copy(&g.video_cb),
                Err(_) => break,
            };
            let Some((cb, user)) = cb else { continue; };
            let delivered = with_i420(&*frame.buffer, |i420| {
                let (stride_y, stride_u, stride_v) = i420.strides();
                let (y, u, v) = i420.data();
                let out = LkVideoFrameI420 {
                    struct_size: std::mem::size_of::<LkVideoFrameI420>() as u32,
                    width: i420.width(),
                    height: i420.height(),
                    y: y.as_ptr(),
                    u: u.as_ptr(),
                    v: v.as_ptr(),
                    stride_y,
                    stride_u,
                    stride_v,
                    timestamp_us: frame.timestamp_us,
                };
                ctx.gate.run(ctx.generation, || cb(user, participant_c.as_ptr(), track_c.as_ptr(), &out));
                (out.width, out.height)
            });
            match delivered {
                Some((w, h)) if !logged_first => {
                    lk_log_arc!(ctx.client, LkLogLevel::Debug, "First remote video frame: {}x{}", w, h);
                    logged_first = true;
                }
                None if !logged_unsupported => {
                    lk_log_arc!(ctx.client, LkLogLevel::Warn, "Dropping remote video frames of unsupported buffer type {:?}", frame.buffer.buffer_type());
                    logged_unsupported = true;
                }
                _ => {}
            }
        }
    })
}

/// The one event loop both connect paths use, so they cannot drift apart again (#13).
fn spawn_event_loop(
    rt: &Runtime,
    ctx: EventCtx,
    mut events: tokio::sync::mpsc::UnboundedReceiver<RoomEvent>,
    initial_participants: Vec<(String, String)>,
) {
    rt.spawn(async move {
        // Identities announced as joined. Joined/Left fire only on a real change, so a
        // participant who shows up both in the connect-time snapshot and as a queued
        // ParticipantConnected is announced once.
        let mut present: HashSet<String> = HashSet::new();
        // Remote track forwarders by track sid. The SDK's native streams never end on their
        // own, so they are stopped on unsubscribe and when this loop ends.
        let mut track_tasks: HashMap<String, JoinHandle<()>> = HashMap::new();
        for (identity, name) in initial_participants {
            if present.insert(identity.clone()) {
                lk_log_arc!(ctx.client, LkLogLevel::Info, "Participant present at connect: '{}'", identity);
                ctx.emit_participant(LkParticipantEvent::Joined, &identity, &name);
            }
        }

        while let Some(ev) = events.recv().await {
            if ctx.gate.current() != ctx.generation {
                break;
            }
            match ev {
                RoomEvent::ParticipantConnected(participant) => {
                    let identity = participant.identity().to_string();
                    if present.insert(identity.clone()) {
                        lk_log_arc!(ctx.client, LkLogLevel::Info, "Participant joined: '{}'", identity);
                        ctx.emit_participant(LkParticipantEvent::Joined, &identity, &participant.name());
                    }
                }
                RoomEvent::ParticipantDisconnected(participant) => {
                    let identity = participant.identity().to_string();
                    if present.remove(&identity) {
                        lk_log_arc!(ctx.client, LkLogLevel::Info, "Participant left: '{}'", identity);
                        ctx.emit_participant(LkParticipantEvent::Left, &identity, &participant.name());
                    }
                }
                RoomEvent::ByteStreamOpened { reader, topic, participant_identity } => {
                    let Some(reader) = reader.take() else { continue; };
                    // Read inline: callbacks then arrive in the order the streams were opened.
                    match tokio::time::timeout(STREAM_READ_TIMEOUT, reader.read_all()).await {
                        Ok(Ok(content)) => {
                            lk_log_arc!(ctx.client, LkLogLevel::Debug, "ByteStreamOpened: received {} bytes on topic '{}' from '{}'", content.len(), topic, participant_identity);
                            // Byte streams always travel on the reliable, ordered channel.
                            ctx.emit_data(&topic, LkReliability::Reliable, &content);
                        }
                        Ok(Err(e)) => {
                            lk_log_arc!(ctx.client, LkLogLevel::Warn, "Dropped incomplete byte stream on topic '{}' from '{}': {}", topic, participant_identity, e);
                        }
                        Err(_) => {
                            lk_log_arc!(ctx.client, LkLogLevel::Warn, "Dropped byte stream on topic '{}' from '{}': not completed within {:?}", topic, participant_identity, STREAM_READ_TIMEOUT);
                        }
                    }
                }
                RoomEvent::DataReceived { payload, topic, kind, participant: _ } => {
                    let reliability = match kind {
                        DataPacketKind::Lossy => LkReliability::Lossy,
                        DataPacketKind::Reliable => LkReliability::Reliable,
                    };
                    let label = topic.as_deref().unwrap_or("");
                    lk_log_arc!(ctx.client, LkLogLevel::Debug, "DataReceived: {} bytes, topic '{}', {:?}", payload.len(), label, kind);
                    ctx.emit_data(label, reliability, &payload);
                }
                RoomEvent::Disconnected { reason } => {
                    lk_log_arc!(ctx.client, LkLogLevel::Info, "Disconnected event: reason={:?}", reason);
                    ctx.emit_connection(LkConnectionState::Disconnected, 0, Some(&format!("{:?}", reason)));
                }
                RoomEvent::ConnectionStateChanged(state) => {
                    lk_log_arc!(ctx.client, LkLogLevel::Debug, "ConnectionStateChanged: {:?}", state);
                    ctx.emit_connection(to_lk_state(state), 0, None);
                }
                RoomEvent::TrackSubscribed { track, publication, participant } => {
                    let (identity, name) = (participant.identity().to_string(), publication.name().to_string());
                    let task = match track {
                        RemoteTrack::Audio(audio) => {
                            lk_log_arc!(ctx.client, LkLogLevel::Info, "TrackSubscribed audio: name='{}', sid='{}', participant='{}'", name, publication.sid(), identity);
                            spawn_audio_forwarder(ctx.clone(), audio, identity, name)
                        }
                        RemoteTrack::Video(video) => {
                            lk_log_arc!(ctx.client, LkLogLevel::Info, "TrackSubscribed video: name='{}', sid='{}', participant='{}'", name, publication.sid(), identity);
                            spawn_video_forwarder(ctx.clone(), video, identity, name)
                        }
                    };
                    if let Some(old) = track_tasks.insert(publication.sid().to_string(), task) {
                        old.abort();
                    }
                }
                RoomEvent::TrackUnsubscribed { publication, .. } => {
                    if let Some(task) = track_tasks.remove(&publication.sid().to_string()) {
                        task.abort();
                    }
                }
                other => {
                    lk_log_arc!(ctx.client, LkLogLevel::Trace, "Event: {:?}", other);
                }
            }
        }
        for (_, task) in track_tasks {
            task.abort();
        }
    });
}

// --------- Connection Functions ---------

#[no_mangle]
pub extern "C" fn lk_connect(
    client: *mut LkClientHandle,
    url: *const c_char,
    token: *const c_char,
) -> LkResult {
    // Default to Both
    lk_connect_with_role(client, url, token, LkRole::Both)
}

#[no_mangle]
pub extern "C" fn lk_connect_with_role(
    client: *mut LkClientHandle,
    url: *const c_char,
    token: *const c_char,
    role: LkRole,
) -> LkResult {
    if client.is_null() {
        return err(1, "client null");
    }
    freeze_host_codecs();

    let url = unsafe { match cstr(url) {
        Ok(s) => s.to_string(),
        Err(e) => return err(2, &e.to_string()),
    }};
    let token = unsafe { match cstr(token) {
        Ok(s) => s.to_string(),
        Err(e) => return err(2, &e.to_string()),
    }};

    let c = unsafe { &*(client as *const Client) };
    let mut g = c.0.lock().unwrap();
    let rt = g.rt.clone();

    let role_copy = role; // copy enum (Copy)
    let res = rt.block_on(async move {
        let mut opts = RoomOptions::default();
        // If explicit Publisher, disable auto_subscribe to avoid subscribing to media.
        if matches!(role_copy, LkRole::Publisher) { opts.auto_subscribe = false; }
        let (room, events) = Room::connect(&url, &token, opts).await?;
        Ok::<(Room, tokio::sync::mpsc::UnboundedReceiver<RoomEvent>), anyhow::Error>((room, events))
    });

    match res {
        Ok((room, events)) => {
            g.role = role_copy;
            lk_log!(g, LkLogLevel::Info, "Connected. role={:?} auto_subscribe={}", role_copy, !matches!(role_copy, LkRole::Publisher));

            // Notify connection established
            if let Some((cb, user)) = g.connection_cb.as_ref() {
                cb(user.0, LkConnectionState::Connected, 0, ptr::null());
            }

            // The loop starts with the participants already present; it blocks on the
            // client lock until this call returns, so they are reported after Connected.
            let ctx = EventCtx::new(&c.0, g.gate.clone(), g.gate.current());
            spawn_event_loop(&rt, ctx, events, present_participants(&room));
            g.room = Some(room);
            ok()
        }
        Err(e) => err(3, &format!("connect failed: {e}")),
    }
}

#[no_mangle]
pub extern "C" fn lk_connect_async(
    client: *mut LkClientHandle,
    url: *const c_char,
    token: *const c_char,
) -> LkResult {
    // Default to Both
    lk_connect_with_role_async(client, url, token, LkRole::Both)
}

#[no_mangle]
pub extern "C" fn lk_connect_with_role_async(
    client: *mut LkClientHandle,
    url: *const c_char,
    token: *const c_char,
    role: LkRole,
) -> LkResult {
    if client.is_null() {
        return err(1, "client null");
    }
    freeze_host_codecs();

    let url = unsafe { match cstr(url) {
        Ok(s) => s.to_string(),
        Err(e) => return err(2, &e.to_string()),
    }};
    let token = unsafe { match cstr(token) {
        Ok(s) => s.to_string(),
        Err(e) => return err(2, &e.to_string()),
    }};

    let c = unsafe { &*(client as *const Client) };
    let client_arc = c.0.clone();

    // Early-out if already connected
    let ctx = {
        let g = match client_arc.lock() {
            Ok(g) => g,
            Err(_) => return err(5, "client state poisoned"),
        };
        if g.room.is_some() {
            return err(104, "already connected");
        }
        // Notify connecting state if callback present
        if let Some((cb, user)) = g.connection_cb.as_ref() {
            cb(user.0, LkConnectionState::Connecting, 0, ptr::null());
        }
        // A disconnect issued before the attempt completes retires this generation.
        EventCtx::new(&client_arc, g.gate.clone(), g.gate.current())
    };

    // Spawn the connection attempt without blocking the caller
    let rt = runtime();
    let rt_loop = rt.clone();
    rt.spawn(async move {
        let mut opts = RoomOptions::default();
        if matches!(role, LkRole::Publisher) { opts.auto_subscribe = false; }
        match Room::connect(&url, &token, opts).await {
            Ok((room, events)) => {
                let initial = present_participants(&room);
                // Install the room unless lk_disconnect ran (or another connect won) meanwhile.
                let stale_room = match ctx.client.lock() {
                    Ok(mut g) if g.gate.current() == ctx.generation && g.room.is_none() => {
                        g.role = role;
                        g.room = Some(room);
                        lk_log!(g, LkLogLevel::Info, "Connected (async). role={:?} auto_subscribe={}", role, !matches!(role, LkRole::Publisher));
                        None
                    }
                    _ => Some(room),
                };
                if let Some(room) = stale_room {
                    lk_log_arc!(ctx.client, LkLogLevel::Info, "Async connect completed after disconnect; closing the new session");
                    let _ = room.close().await;
                    return;
                }
                ctx.emit_connection(LkConnectionState::Connected, 0, None);
                spawn_event_loop(&rt_loop, ctx, events, initial);
            }
            Err(e) => {
                lk_log_arc!(ctx.client, LkLogLevel::Error, "Async connect failed: {}", e);
                ctx.emit_connection(LkConnectionState::Failed, 1, Some(&e.to_string()));
            }
        }
    });

    ok()
}

#[no_mangle]
pub extern "C" fn lk_disconnect(client: *mut LkClientHandle) -> LkResult {
    if client.is_null() {
        return err(1, "client null");
    }
    if tokio::runtime::Handle::try_current().is_ok() {
        return err(403, "lk_disconnect cannot be called from an FFI callback; call it from your own thread");
    }
    let c = unsafe { &*(client as *const Client) };

    // Retire this session's callbacks before taking the client lock: a callback in flight
    // may itself be waiting on that lock (e.g. a send from a participant callback).
    let gate = c.0.lock().unwrap().gate.clone();
    gate.retire();

    let mut g = c.0.lock().unwrap();
    let had_room = if let Some(room) = g.room.take() {
        let rt = g.rt.clone();
        let _ = rt.block_on(async move {
            let _ = room.close().await; // graceful shutdown
        });
        true
    } else {
        false
    };
    lk_log!(g, LkLogLevel::Info, "Disconnected");
    g.audio_tracks.clear();
    g.default_audio_track_id = None;
    // Closes each track's hand-off slot: captures on the remaining handles return 605.
    g.video_tracks.clear();
    let conn_cb = if had_room { cb_copy(&g.connection_cb) } else { None };
    drop(g);

    // The room's own Disconnected event belongs to the retired generation, so report the
    // disconnect here, on the caller's thread, before returning.
    if let Some((cb, user)) = conn_cb {
        let msg = CString::new("ClientInitiated").unwrap_or_default();
        cb(user, LkConnectionState::Disconnected, 0, msg.as_ptr());
    }
    ok()
}

#[no_mangle]
pub extern "C" fn lk_client_is_ready(client: *mut LkClientHandle) -> c_int {
    if client.is_null() {
        return 0;
    }
    let c = unsafe { &*(client as *const Client) };
    let g = c.0.lock().unwrap();
    if g.room.is_some() { 1 } else { 0 }
}

fn next_audio_track_id(g: &mut ClientState) -> u64 {
    let id = g.next_audio_track_id;
    g.next_audio_track_id = g.next_audio_track_id.wrapping_add(1);
    if g.next_audio_track_id == 0 {
        g.next_audio_track_id = 1;
    }
    id
}

fn audio_publish_options(opts: Option<&AudioPublishOptions>) -> TrackPublishOptions {
    let Some(opts) = opts else { return TrackPublishOptions::default(); };
    TrackPublishOptions {
        audio_encoding: (opts.bitrate_bps > 0).then_some(AudioEncoding { max_bitrate: opts.bitrate_bps as u64 }),
        dtx: opts.enable_dtx,
        ..Default::default()
    }
}

/// How much audio NativeAudioSource queues before capture_frame waits. It has to be a
/// multiple of 10 (the constructor asserts it).
const AUDIO_SOURCE_QUEUE_MS: u32 = 100;

/// Publishes an audio track and registers its pipeline. Waits for the server without the
/// client lock held, so data, video and other tracks keep flowing meanwhile. Must not run
/// on a runtime thread.
fn publish_audio_track(client: &Arc<Mutex<ClientState>>, label: &str, sample_rate: u32, channels: u32, buffer_ms: u32) -> Result<u64> {
    let (participant, rt, generation, opts) = {
        let g = client.lock().unwrap();
        let room = g.room.as_ref().ok_or_else(|| anyhow::anyhow!("not connected"))?;
        let state = room.connection_state();
        if state != livekit::ConnectionState::Connected {
            anyhow::bail!("not connected: connection is {:?}", state);
        }
        (room.local_participant(), g.rt.clone(), g.gate.current(), audio_publish_options(g.audio_publish_opts.as_ref()))
    };

    let (pipeline, track) = create_audio_pipeline(&rt, label, sample_rate, channels, buffer_ms)?;
    if let Err(e) = rt.block_on(participant.publish_track(LocalTrack::Audio(track), opts)) {
        lk_log_arc!(client, LkLogLevel::Error, "Failed to publish audio track '{}': {}", label, e);
        return Err(e.into());
    }

    let mut g = client.lock().unwrap();
    if g.gate.current() != generation {
        // lk_disconnect ran while publishing; that room is closed.
        anyhow::bail!("disconnected while publishing the audio track");
    }
    let id = next_audio_track_id(&mut g);
    g.audio_tracks.insert(id, pipeline);
    lk_log!(g, LkLogLevel::Info, "Published audio track '{}' (sr={} ch={} buffer={}ms)", label, sample_rate, channels, buffer_ms);
    Ok(id)
}

fn default_audio_track(g: &mut ClientState, sample_rate: u32, channels: u32) -> Result<Option<u64>> {
    let Some(id) = g.default_audio_track_id else { return Ok(None); };
    let Some(pipeline) = g.audio_tracks.get(&id) else {
        g.default_audio_track_id = None;
        return Ok(None);
    };
    if pipeline.sample_rate != sample_rate || pipeline.channels != channels {
        anyhow::bail!(
            "default audio track already configured for {} Hz ({} ch), requested {} Hz ({} ch)",
            pipeline.sample_rate,
            pipeline.channels,
            sample_rate,
            channels
        );
    }
    Ok(Some(id))
}

fn ensure_default_audio_track(client: &Arc<Mutex<ClientState>>, sample_rate: u32, channels: u32) -> Result<u64> {
    let create_lock = {
        let mut g = client.lock().unwrap();
        if let Some(id) = default_audio_track(&mut g, sample_rate, channels)? {
            return Ok(id);
        }
        g.default_audio_create.clone()
    };
    let _creating = create_lock.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(id) = default_audio_track(&mut client.lock().unwrap(), sample_rate, channels)? {
        return Ok(id);
    }
    if tokio::runtime::Handle::try_current().is_ok() {
        anyhow::bail!("the first publish cannot be made from an FFI callback");
    }
    let id = publish_audio_track(client, "ue-audio", sample_rate, channels, 1_000)?;
    client.lock().unwrap().default_audio_track_id = Some(id);
    Ok(id)
}

/// The track to publish and the pipeline that feeds it. Dropping the pipeline stops its worker.
fn create_audio_pipeline(
    rt: &Runtime,
    label: &str,
    sample_rate: u32,
    channels: u32,
    buffer_ms: u32,
) -> Result<(AudioPipeline, LocalAudioTrack)> {
    if sample_rate == 0 || channels == 0 {
        anyhow::bail!("invalid audio parameters");
    }
    let buffer_ms = buffer_ms.clamp(100, 5_000);
    let samples_per_10ms = (sample_rate / 100).max(1);
    let src = NativeAudioSource::new(AudioSourceOptions::default(), sample_rate, channels, AUDIO_SOURCE_QUEUE_MS);
    let local = LocalAudioTrack::create_audio_track(label, RtcAudioSource::Native(src.clone()));

    let safe_channels = channels.max(1);
    let safe_channels_for_worker = safe_channels;
    let capacity_samples = ((sample_rate as usize * channels as usize) * buffer_ms as usize / 1_000)
        .max(samples_per_10ms as usize * channels as usize)
        .max(1);
    let (prod, mut cons) = RingBuffer::<i16>::new(capacity_samples);
    let frame_samples = ((sample_rate as usize / 100) * channels as usize).max(1);
    let underruns = Arc::new(AtomicI32::new(0));
    let overruns = Arc::new(AtomicI32::new(0));
    let underruns_clone = underruns.clone();
    let src_clone = src.clone();

    let worker = rt.spawn(async move {
        let mut tick = interval(Duration::from_millis(10));
        let mut buf: Vec<i16> = vec![0; frame_samples];
        loop {
            tick.tick().await;

            let got = pop_frames(&mut cons, &mut buf, channels);
            if got < buf.len() {
                underruns_clone.fetch_add(1, Ordering::Relaxed);
                for x in &mut buf[got..] {
                    *x = 0;
                }
            }

            let samples_per_channel = (buf.len() as u32) / safe_channels_for_worker;
            let frame = AudioFrame {
                data: Cow::Borrowed(&buf[..]),
                sample_rate,
                num_channels: channels,
                samples_per_channel,
            };
            let _ = src_clone.capture_frame(&frame).await;
        }
    });

    let ring = AudioRing {
        prod,
        capacity_frames: (capacity_samples / (safe_channels as usize)).max(1),
        underruns,
        overruns,
    };

    let pipeline = AudioPipeline {
        label: label.to_string(),
        sample_rate,
        channels,
        ring,
        local_track: local.clone(),
        src,
        worker,
    };
    Ok((pipeline, local))
}

#[no_mangle]
pub extern "C" fn lk_publish_audio_pcm_i16(
    client: *mut LkClientHandle,
    pcm: *const i16,
    frames_per_channel: usize,
    channels: c_int,
    sample_rate: c_int,
) -> LkResult {
    if client.is_null() {
        return err(1, "client null");
    }
    if pcm.is_null() {
        return err(4, "pcm null");
    }
    if channels <= 0 || sample_rate <= 0 {
        return err(5, "bad params");
    }

    let c = unsafe { &*(client as *const Client) };
    if c.0.lock().unwrap().room.is_none() {
        return err(6, "not connected");
    }

    let channels = channels as u32;
    let sample_rate = sample_rate as u32;

    let track_id = match ensure_default_audio_track(&c.0, sample_rate, channels) {
        Ok(id) => id,
        Err(e) => {
            let msg = format!("audio pipeline init failed: {}", e);
            lk_log_arc!(c.0, LkLogLevel::Error, "{}", msg);
            return err(7, &msg);
        }
    };
    let mut g = c.0.lock().unwrap();

    let total = frames_per_channel * channels as usize;
    let slice = unsafe { std::slice::from_raw_parts(pcm, total) };

    match g.audio_tracks.get_mut(&track_id) {
        Some(pipeline) => {
            if let Err(e) = pipeline.push(slice) {
                let msg = format!("audio ring push failed: {}", e);
                lk_log!(g, LkLogLevel::Error, "{}", msg);
                return err(8, &msg);
            }
        }
        None => {
            let msg = "audio pipeline disappeared";
            lk_log!(g, LkLogLevel::Error, "{}", msg);
            return err(8, msg);
        }
    }

    ok()
}

#[no_mangle]
pub extern "C" fn lk_audio_track_create(
    client: *mut LkClientHandle,
    config: *const LkAudioTrackConfig,
    out_track: *mut *mut LkAudioTrackHandle,
) -> LkResult {
    if client.is_null() {
        return err(1, "client null");
    }
    if config.is_null() {
        return err(5, "config null");
    }
    if out_track.is_null() {
        return err(5, "out_track null");
    }

    let cfg = unsafe { &*config };
    if cfg.sample_rate <= 0 || cfg.channels <= 0 {
        return err(5, "invalid audio track parameters");
    }

    let label = if cfg.track_name.is_null() {
        "ue-audio-track"
    } else {
        match unsafe { cstr(cfg.track_name) } {
            Ok(s) => s,
            Err(_) => "ue-audio-track",
        }
    };
    let buffer_ms = if cfg.buffer_ms <= 0 { 1_000 } else { cfg.buffer_ms };

    // Publishing waits on the runtime, which a runtime thread cannot do.
    if tokio::runtime::Handle::try_current().is_ok() {
        return err(403, "lk_audio_track_create cannot be called from an FFI callback; call it from your own thread");
    }
    let c = unsafe { &*(client as *const Client) };
    let track_id = match publish_audio_track(
        &c.0,
        label,
        cfg.sample_rate as u32,
        cfg.channels as u32,
        buffer_ms as u32,
    ) {
        Ok(id) => id,
        Err(e) => {
            let msg = format!("audio track create failed: {}", e);
            return err(7, &msg);
        }
    };

    let handle = Box::new(LkAudioTrackHandle(AudioTrackHandleRef {
        client: c.0.clone(),
        track_id,
    }));
    unsafe {
        *out_track = Box::into_raw(handle);
    }
    ok()
}

#[no_mangle]
pub extern "C" fn lk_audio_track_destroy(track: *mut LkAudioTrackHandle) -> LkResult {
    if track.is_null() {
        return err(1, "track null");
    }
    unsafe {
        let handle = Box::from_raw(track);
        let client = handle.0.client.clone();
        let track_id = handle.0.track_id;
        drop(handle);

        let (pipeline, participant, rt) = {
            let mut g = client.lock().unwrap();
            (g.audio_tracks.remove(&track_id), g.room.as_ref().map(|r| r.local_participant()), g.rt.clone())
        };
        if let (Some(p), Some(participant)) = (pipeline, participant) {
            let unpublish = async move {
                // Read the sid now: a full reconnect republishes the track under a new one.
                let sid = p.local_track.sid();
                if let Err(e) = participant.unpublish_track(&sid).await {
                    lk_log_arc!(client, LkLogLevel::Warn, "Unpublishing audio track {} failed: {}", sid, e);
                }
            };
            // In a callback block_on would panic, so there the unpublish finishes after the call.
            if tokio::runtime::Handle::try_current().is_ok() {
                rt.spawn(unpublish);
            } else {
                rt.block_on(unpublish);
            }
        }
    }
    ok()
}

#[no_mangle]
pub extern "C" fn lk_audio_track_publish_pcm_i16(
    track: *mut LkAudioTrackHandle,
    pcm: *const i16,
    frames_per_channel: usize,
) -> LkResult {
    if track.is_null() {
        return err(1, "track null");
    }
    if pcm.is_null() {
        return err(4, "pcm null");
    }
    let handle = unsafe { &*(track as *mut LkAudioTrackHandle) };
    let client = handle.0.client.clone();
    let mut g = client.lock().unwrap();
    let pipeline = match g.audio_tracks.get_mut(&handle.0.track_id) {
        Some(p) => p,
        None => return err(6, "audio track not found"),
    };
    let total = frames_per_channel * pipeline.channels as usize;
    let slice = unsafe { std::slice::from_raw_parts(pcm, total) };
    if let Err(e) = pipeline.push(slice) {
        let msg = format!("audio ring push failed: {}", e);
        return err(8, &msg);
    }
    ok()
}

#[no_mangle]
pub extern "C" fn lk_send_data(
    client: *mut LkClientHandle,
    bytes: *const u8,
    len: usize,
    reliability: LkReliability,
) -> LkResult {
    // Delegate to lk_send_data_ex with default parameters
    lk_send_data_ex(client, bytes, len, reliability, 1, ptr::null())
}

#[no_mangle]
pub extern "C" fn lk_send_data_ex(
    client: *mut LkClientHandle,
    bytes: *const u8,
    len: usize,
    reliability: LkReliability,
    _ordered: c_int, // no effect: reliable data is always ordered, unreliable never is
    label: *const c_char,
) -> LkResult {
    if client.is_null() {
        return err(1, "client null");
    }
    if bytes.is_null() {
        return err(4, "bytes null");
    }
    // Callbacks run on runtime threads, where block_on would panic (and abort the host).
    if tokio::runtime::Handle::try_current().is_ok() {
        return err(206, "lk_send_data cannot be called from an FFI callback; queue the send to your own thread");
    }

    // Size limits (lossy traffic auto-falls back to reliable if payload exceeds MTU)
    const LOSSY_MAX: usize = 1300;
    const RELIABLE_MAX: usize = 15 * 1024;

    struct LogCtx { log_level: LkLogLevel }

    // Gather what the send needs, then release the client lock so a slow send never
    // holds up other FFI calls (#15).
    let c = unsafe { &*(client as *const Client) };
    let (participant, topic, effective_rel, unreliable, rt, stats, timeout_ms, lg) = {
        let g = c.0.lock().unwrap();
        let room = match g.room.as_ref() {
            Some(r) => r,
            None => return err(6, "not connected"),
        };
        // While reconnecting the SDK would park the send until the session is back.
        // Fail fast instead and let the caller drop or queue the data.
        let state = room.connection_state();
        if state != livekit::ConnectionState::Connected {
            match reliability {
                LkReliability::Reliable => g.data_stats.reliable_dropped.fetch_add(1, Ordering::Relaxed),
                LkReliability::Lossy => g.data_stats.lossy_dropped.fetch_add(1, Ordering::Relaxed),
            };
            lk_log!(g, LkLogLevel::Debug, "Send refused: connection state {:?}", state);
            return err(204, &format!("not sent: connection is {:?}", state));
        }

        let mut effective_rel = reliability;
        if matches!(reliability, LkReliability::Lossy) && len > LOSSY_MAX {
            effective_rel = LkReliability::Reliable;
            lk_log!(g, LkLogLevel::Warn,
                "Payload size ({} bytes) exceeds lossy limit ({} bytes); switching to reliable channel",
                len, LOSSY_MAX);
        }
        if matches!(effective_rel, LkReliability::Reliable) && len > RELIABLE_MAX {
            return err(202, &format!("reliable data size {} exceeds limit {}", len, RELIABLE_MAX));
        }

        // Determine topic from label or defaults
        let topic = if !label.is_null() {
            unsafe { cstr(label) }.unwrap_or("custom").to_string()
        } else {
            match effective_rel {
                LkReliability::Reliable => g.data_labels.reliable.clone(),
                LkReliability::Lossy => g.data_labels.lossy.clone(),
            }
        };
        let unreliable = g.lossy_unreliable && matches!(effective_rel, LkReliability::Lossy);
        (
            room.local_participant(),
            topic,
            effective_rel,
            unreliable,
            g.rt.clone(),
            g.data_stats.clone(),
            g.send_timeout_ms,
            LogCtx { log_level: g.log_level },
        )
    };

    let payload = unsafe { std::slice::from_raw_parts(bytes, len) }.to_vec();

    // One byte stream on the reliable, ordered data channel. total_length lets the
    // receiver reject a stream cut short (e.g. by the send timeout) rather than deliver
    // a truncated payload.
    async fn send_stream(participant: &LocalParticipant, topic: &str, payload: &[u8]) -> Result<()> {
        let options = StreamByteOptions {
            topic: topic.to_string(),
            total_length: Some(payload.len() as u64),
            ..Default::default()
        };
        let writer: ByteStreamWriter = participant.stream_bytes(options).await?;
        writer.write(payload).await?;
        writer.close().await?;
        Ok(())
    }

    let send = async {
        if unreliable {
            // Unreliable, unordered, no retransmits (opt-in, see lk_set_lossy_unreliable).
            let packet = DataPacket {
                payload: payload.clone(),
                topic: Some(topic.clone()),
                reliable: false,
                ..Default::default()
            };
            participant.publish_data(packet).await.map_err(anyhow::Error::from)
        } else {
            match send_stream(&participant, &topic, &payload).await {
                Ok(()) => Ok(()),
                Err(e1) => {
                    // Brief backoff then one retry; common when engine is still settling right after join
                    lk_log!(lg, LkLogLevel::Warn, "send_data first attempt failed, retrying: {}", e1);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    send_stream(&participant, &topic, &payload).await
                }
            }
        }
    };

    let res = rt.block_on(async {
        if timeout_ms == 0 {
            Ok::<_, tokio::time::error::Elapsed>(send.await)
        } else {
            tokio::time::timeout(Duration::from_millis(timeout_ms), send).await
        }
    });

    let count_drop = || match effective_rel {
        LkReliability::Reliable => stats.reliable_dropped.fetch_add(1, Ordering::Relaxed),
        LkReliability::Lossy => stats.lossy_dropped.fetch_add(1, Ordering::Relaxed),
    };
    match res {
        Ok(Ok(())) => {
            match effective_rel {
                LkReliability::Reliable => stats.reliable_sent_bytes.fetch_add(len as i64, Ordering::Relaxed),
                LkReliability::Lossy => stats.lossy_sent_bytes.fetch_add(len as i64, Ordering::Relaxed),
            };
            lk_log!(lg, LkLogLevel::Debug, "Sent data: {} bytes, topic='{}', {}", len, topic, if unreliable { "unreliable packet" } else { "byte stream" });
            ok()
        }
        Ok(Err(e)) => {
            count_drop();
            let msg = format!("send failed: {}", e);
            lk_log!(lg, LkLogLevel::Error, "{}", msg);
            err(203, &msg)
        }
        Err(_) => {
            count_drop();
            let msg = format!("send did not complete within {} ms (reconnecting or congested); it may or may not have been delivered", timeout_ms);
            lk_log!(lg, LkLogLevel::Warn, "{}", msg);
            err(205, &msg)
        }
    }
}

// --------- Statistics Functions ---------

/// # Safety
/// The caller must ensure `out_stats` points to valid writable memory.
#[no_mangle]
pub unsafe extern "C" fn lk_get_audio_stats(
    client: *mut LkClientHandle,
    out_stats: *mut LkAudioStats,
) -> LkResult {
    if client.is_null() {
        return err(1, "client null");
    }
    if out_stats.is_null() {
        return err(4, "out_stats null");
    }
    
    let c = &*(client as *const Client);
    let g = c.0.lock().unwrap();
    
    let mut stats = LkAudioStats {
        sample_rate: 0,
        channels: 0,
        ring_capacity_frames: 0,
        ring_queued_frames: 0,
        underruns: 0,
        overruns: 0,
    };
    if let Some(id) = g.default_audio_track_id {
        if let Some(pipeline) = g.audio_tracks.get(&id) {
            stats.sample_rate = pipeline.sample_rate as c_int;
            stats.channels = pipeline.channels as c_int;
            stats.ring_capacity_frames = pipeline
                .ring
                .capacity_frames
                .min(c_int::MAX as usize) as c_int;
            stats.ring_queued_frames = pipeline
                .ring
                .queued_frames(pipeline.channels)
                .min(c_int::MAX as usize) as c_int;
            stats.underruns = pipeline.ring.underruns.load(Ordering::Relaxed);
            stats.overruns = pipeline.ring.overruns.load(Ordering::Relaxed);
        }
    }
    
    *out_stats = stats;
    
    ok()
}

/// # Safety
/// The caller must ensure `out_stats` points to valid writable memory.
#[no_mangle]
pub unsafe extern "C" fn lk_get_data_stats(
    client: *mut LkClientHandle,
    out_stats: *mut LkDataStats,
) -> LkResult {
    if client.is_null() {
        return err(1, "client null");
    }
    if out_stats.is_null() {
        return err(4, "out_stats null");
    }
    
    let c = &*(client as *const Client);
    let g = c.0.lock().unwrap();
    
    *out_stats = LkDataStats {
        reliable_sent_bytes: g.data_stats.reliable_sent_bytes.load(Ordering::Relaxed),
        reliable_dropped: g.data_stats.reliable_dropped.load(Ordering::Relaxed),
        lossy_sent_bytes: g.data_stats.lossy_sent_bytes.load(Ordering::Relaxed),
        lossy_dropped: g.data_stats.lossy_dropped.load(Ordering::Relaxed),
    };
    
    ok()
}

// --------- Video publishing ---------
//
// Host thread: validate, convert/copy into a fresh I420Buffer, post it to the track's
// single-slot mailbox (latest wins). Worker thread: hand frames to NativeVideoSource,
// whose capture path (adaptation, scaling) then never runs on the host thread. A tokio
// task samples the sender's WebRTC stats once a second for lk_get_video_stats.

enum PendingBuffer {
    I420(I420Buffer),
    Native(NativeBuffer),
}

struct PendingVideoFrame {
    buffer: PendingBuffer,
    timestamp_us: i64,
}

struct VideoTrackShared {
    width: u32,
    height: u32,
    codec: c_int,
    mailbox: FrameMailbox<PendingVideoFrame>,
    encoder: Mutex<Option<LkVideoStats>>,
}

struct VideoTrackHandleRef {
    client: Arc<Mutex<ClientState>>,
    track_id: u64,
    shared: Arc<VideoTrackShared>,
}

pub struct LkVideoTrackHandle(VideoTrackHandleRef);

struct VideoPipeline {
    shared: Arc<VideoTrackShared>,
    track: LocalVideoTrack,
    worker: Option<std::thread::JoinHandle<()>>,
    stats_task: JoinHandle<()>,
}

impl Drop for VideoPipeline {
    fn drop(&mut self) {
        self.shared.mailbox.close();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.stats_task.abort();
    }
}

fn video_err((code, msg): VideoError) -> LkResult {
    err(code, &msg)
}

fn black_i420(width: u32, height: u32) -> I420Buffer {
    let mut buf = I420Buffer::new(width, height);
    let (y, u, v) = buf.data_mut();
    y.fill(16);
    u.fill(128);
    v.fill(128);
    buf
}

/// Converts B,G,R,A bytes (libyuv calls this byte order "ARGB": little-endian 0xAARRGGBB).
fn bgra_to_i420(src: &[u8], stride: u32, width: u32, height: u32) -> I420Buffer {
    let mut buf = I420Buffer::new(width, height);
    let (sy, su, sv) = buf.strides();
    let (y, u, v) = buf.data_mut();
    yuv_helper::argb_to_i420(src, stride, y, sy, u, su, v, sv, width as i32, height as i32);
    buf
}

fn copy_plane(src: &[u8], src_stride: u32, dst: &mut [u8], dst_stride: u32, row_bytes: u32, rows: u32) {
    let (ss, ds, rb) = (src_stride as usize, dst_stride as usize, row_bytes as usize);
    for r in 0..rows as usize {
        dst[r * ds..r * ds + rb].copy_from_slice(&src[r * ss..r * ss + rb]);
    }
}

fn copy_i420(src: &I420Input, width: u32, height: u32) -> I420Buffer {
    let mut buf = I420Buffer::new(width, height);
    let (sy, su, sv) = buf.strides();
    let (cw, ch) = ((width + 1) / 2, (height + 1) / 2);
    let (y, u, v) = buf.data_mut();
    copy_plane(src.y, src.stride_y, y, sy, width, height);
    copy_plane(src.u, src.stride_u, u, su, cw, ch);
    copy_plane(src.v, src.stride_v, v, sv, cw, ch);
    buf
}

fn spawn_capture_worker(source: NativeVideoSource, shared: Arc<VideoTrackShared>) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name("lk-video-capture".into()).spawn(move || {
        while let Some(f) = shared.mailbox.take() {
            let rotation = VideoRotation::VideoRotation0;
            match f.buffer {
                PendingBuffer::I420(buffer) => source.capture_frame(&VideoFrame { rotation, timestamp_us: f.timestamp_us, buffer }),
                PendingBuffer::Native(buffer) => source.capture_frame(&VideoFrame { rotation, timestamp_us: f.timestamp_us, buffer }),
            }
            shared.mailbox.mark_captured();
        }
    })
}

fn codec_from_mime(mime: &str) -> c_int {
    match mime.to_ascii_lowercase().as_str() {
        "video/vp8" => LK_VIDEO_CODEC_VP8,
        "video/vp9" => LK_VIDEO_CODEC_VP9,
        "video/av1" => LK_VIDEO_CODEC_AV1,
        "video/h264" => LK_VIDEO_CODEC_H264,
        _ => 0,
    }
}

/// Encoder fields of LkVideoStats from one sender's stats report; None without video
/// outbound-rtp entries (not negotiated yet, or between a reconnect's unpublish and republish).
fn summarize_encoder_stats(stats: &[RtcStats]) -> Option<LkVideoStats> {
    let mut out = LkVideoStats::default();
    let mut largest: Option<&livekit::webrtc::stats::OutboundRtpStats> = None;
    for s in stats {
        if let RtcStats::OutboundRtp(o) = s {
            if o.stream.kind != "video" {
                continue;
            }
            out.frames_encoded += o.outbound.frames_encoded as u64;
            out.key_frames_encoded += o.outbound.key_frames_encoded as u64;
            out.frames_sent += o.outbound.frames_sent as u64;
            out.target_bitrate_bps += o.outbound.target_bitrate;
            if largest.map_or(true, |l| o.outbound.frame_width > l.outbound.frame_width) {
                largest = Some(o);
            }
        }
    }
    let l = largest?;
    out.encoder_stats_valid = 1;
    out.encode_width = l.outbound.frame_width;
    out.encode_height = l.outbound.frame_height;
    out.encode_fps = l.outbound.frames_per_second;
    out.quality_limitation = match l.outbound.quality_limitation_reason {
        QualityLimitationReason::None => 0,
        QualityLimitationReason::Cpu => 1,
        QualityLimitationReason::Bandwidth => 2,
        QualityLimitationReason::Other => 3,
    };
    out.codec = stats
        .iter()
        .find_map(|s| match s {
            RtcStats::Codec(c) if c.rtc.id == l.stream.codec_id => Some(codec_from_mime(&c.codec.mime_type)),
            _ => None,
        })
        .unwrap_or(0);
    Some(out)
}

fn publish_options(p: &VideoTrackParams) -> TrackPublishOptions {
    let codec = match p.codec {
        VideoCodecKind::Vp8 => VideoCodec::VP8,
        VideoCodecKind::Vp9 => VideoCodec::VP9,
        VideoCodecKind::Av1 => VideoCodec::AV1,
        VideoCodecKind::H264 => VideoCodec::H264,
    };
    let screen = p.source == VideoSourceKind::Screen;
    let default = compute_appropriate_encoding(screen, p.width, p.height, codec);
    TrackPublishOptions {
        video_codec: codec,
        video_encoding: Some(VideoEncoding {
            max_bitrate: if p.max_bitrate_bps > 0 { p.max_bitrate_bps } else { default.max_bitrate },
            max_framerate: if p.max_fps > 0.0 { p.max_fps } else { default.max_framerate },
        }),
        simulcast: p.simulcast,
        source: if screen { TrackSource::Screenshare } else { TrackSource::Camera },
        ..Default::default()
    }
}

/// # Safety
/// `config` is NULL or a valid LkVideoTrackConfig of at least `struct_size` bytes;
/// `out_track` is NULL or writable.
#[no_mangle]
pub unsafe extern "C" fn lk_video_track_create(
    client: *mut LkClientHandle,
    config: *const LkVideoTrackConfig,
    out_track: *mut *mut LkVideoTrackHandle,
) -> LkResult {
    if client.is_null() {
        return err(1, "client null");
    }
    if out_track.is_null() {
        return err(VIDEO_ERR_INVALID, "out_track null");
    }
    let params = match validate_video_config(config) {
        Ok(p) => p,
        Err(e) => return video_err(e),
    };
    // block_on below would panic on a runtime thread, which is where callbacks run.
    if tokio::runtime::Handle::try_current().is_ok() {
        return err(VIDEO_ERR_IN_CALLBACK, "lk_video_track_create cannot be called from an FFI callback; call it from your own thread");
    }
    let c = &*(client as *const Client);
    let (participant, rt, generation) = {
        let g = c.0.lock().unwrap();
        let Some(room) = g.room.as_ref() else {
            return err(VIDEO_ERR_NOT_CONNECTED, "not connected");
        };
        let state = room.connection_state();
        if state != livekit::ConnectionState::Connected {
            return err(VIDEO_ERR_NOT_CONNECTED, &format!("not connected: connection is {:?}", state));
        }
        (room.local_participant(), g.rt.clone(), g.gate.current())
    };

    let source = {
        // NativeVideoSource::new spawns its placeholder-frame task with tokio::spawn.
        let _rt = rt.enter();
        NativeVideoSource::new(VideoResolution { width: params.width, height: params.height })
    };
    // Until the first capture, that task sends an uninitialised I420 buffer at 10 fps.
    // One black frame now, before the track exists, ends it without anything being sent.
    source.capture_frame(&VideoFrame {
        rotation: VideoRotation::VideoRotation0,
        timestamp_us: 0,
        buffer: black_i420(params.width, params.height),
    });

    let shared = Arc::new(VideoTrackShared {
        width: params.width,
        height: params.height,
        codec: params.codec.abi(),
        mailbox: FrameMailbox::default(),
        encoder: Mutex::new(None),
    });
    let worker = match spawn_capture_worker(source.clone(), shared.clone()) {
        Ok(w) => w,
        Err(e) => return err(VIDEO_ERR_PUBLISH, &format!("could not start the capture thread: {e}")),
    };
    let track = LocalVideoTrack::create_video_track(&params.name, RtcVideoSource::Native(source));
    let stats_task = rt.spawn({
        let track = track.clone();
        let shared = shared.clone();
        async move {
            let mut tick = interval(Duration::from_secs(1));
            loop {
                tick.tick().await;
                if let Ok(stats) = track.get_stats().await {
                    if let Some(snapshot) = summarize_encoder_stats(&stats) {
                        *shared.encoder.lock().unwrap_or_else(|e| e.into_inner()) = Some(snapshot);
                    }
                }
            }
        }
    });
    // From here the pipeline owns the worker and task: dropping it stops both.
    let pipeline = VideoPipeline { shared: shared.clone(), track: track.clone(), worker: Some(worker), stats_task };

    let opts = publish_options(&params);
    if let Err(e) = rt.block_on(participant.publish_track(LocalTrack::Video(track), opts)) {
        lk_log_arc!(c.0, LkLogLevel::Error, "Failed to publish video track '{}': {}", params.name, e);
        return err(VIDEO_ERR_PUBLISH, &format!("video track publish failed: {e}"));
    }

    let mut g = c.0.lock().unwrap();
    if g.gate.current() != generation {
        // lk_disconnect ran while publishing; that room is closed.
        drop(g);
        drop(pipeline);
        return err(VIDEO_ERR_NOT_CONNECTED, "disconnected while publishing the video track");
    }
    let track_id = g.next_video_track_id;
    g.next_video_track_id = g.next_video_track_id.wrapping_add(1).max(1);
    g.video_tracks.insert(track_id, pipeline);
    lk_log!(g, LkLogLevel::Info, "Published video track '{}' ({}x{}, {:?}, simulcast={})", params.name, params.width, params.height, params.codec, params.simulcast);
    drop(g);

    *out_track = Box::into_raw(Box::new(LkVideoTrackHandle(VideoTrackHandleRef {
        client: c.0.clone(),
        track_id,
        shared,
    })));
    ok()
}

/// # Safety
/// `track` is NULL or a handle from lk_video_track_create that was not destroyed.
#[no_mangle]
pub unsafe extern "C" fn lk_video_track_destroy(track: *mut LkVideoTrackHandle) -> LkResult {
    if track.is_null() {
        return ok();
    }
    if tokio::runtime::Handle::try_current().is_ok() {
        return err(VIDEO_ERR_IN_CALLBACK, "lk_video_track_destroy cannot be called from an FFI callback; call it from your own thread");
    }
    let handle = Box::from_raw(track);
    let (pipeline, participant, rt) = {
        let mut g = handle.0.client.lock().unwrap_or_else(|e| e.into_inner());
        let pipeline = g.video_tracks.remove(&handle.0.track_id);
        (pipeline, g.room.as_ref().map(|r| r.local_participant()), g.rt.clone())
    };
    if let (Some(p), Some(participant)) = (pipeline.as_ref(), participant) {
        // Read the sid now: a full reconnect republishes the track under a new one.
        let sid = p.track.sid();
        if let Err(e) = rt.block_on(participant.unpublish_track(&sid)) {
            lk_log_arc!(handle.0.client, LkLogLevel::Warn, "Unpublishing video track {} failed: {}", sid, e);
        }
    }
    drop(pipeline);
    ok()
}

/// # Safety
/// `track` is a live handle; `planes` follows the LkI420Planes contract in livekit_ffi.h.
#[no_mangle]
pub unsafe extern "C" fn lk_video_track_capture_i420(
    track: *mut LkVideoTrackHandle,
    planes: *const LkI420Planes,
    capture_time_us: i64,
) -> LkResult {
    if track.is_null() {
        return err(1, "track null");
    }
    let shared = &(*track).0.shared;
    let input = match validate_i420_planes(planes, shared.width, shared.height) {
        Ok(i) => i,
        Err(e) => return video_err(e),
    };
    if shared.mailbox.is_closed() {
        return err(VIDEO_ERR_CLOSED, "video track was closed by lk_disconnect");
    }
    let buffer = PendingBuffer::I420(copy_i420(&input, shared.width, shared.height));
    if !shared.mailbox.post(PendingVideoFrame { buffer, timestamp_us: capture_time_us }) {
        return err(VIDEO_ERR_CLOSED, "video track was closed by lk_disconnect");
    }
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
    capture_time_us: i64,
) -> LkResult {
    if track.is_null() {
        return err(1, "track null");
    }
    let shared = &(*track).0.shared;
    let src = match validate_bgra(data, stride, width, height, shared.width, shared.height) {
        Ok(s) => s,
        Err(e) => return video_err(e),
    };
    if shared.mailbox.is_closed() {
        return err(VIDEO_ERR_CLOSED, "video track was closed by lk_disconnect");
    }
    let buffer = PendingBuffer::I420(bgra_to_i420(src, stride, width, height));
    if !shared.mailbox.post(PendingVideoFrame { buffer, timestamp_us: capture_time_us }) {
        return err(VIDEO_ERR_CLOSED, "video track was closed by lk_disconnect");
    }
    ok()
}

/// # Safety
/// `track` is a live handle; `out_stats` is NULL or points to a writable LkVideoStats.
#[no_mangle]
pub unsafe extern "C" fn lk_get_video_stats(track: *mut LkVideoTrackHandle, out_stats: *mut LkVideoStats) -> LkResult {
    if track.is_null() {
        return err(1, "track null");
    }
    let shared = &(*track).0.shared;
    let mut stats = shared.encoder.lock().unwrap_or_else(|e| e.into_inner()).unwrap_or_default();
    stats.frames_captured = shared.mailbox.captured();
    stats.frames_dropped = shared.mailbox.dropped();
    match write_video_stats(out_stats, stats) {
        Ok(()) => ok(),
        Err(e) => video_err(e),
    }
}

/// # Safety
/// `track` is a live handle; `native_frame` is the host's and stays valid until release_native.
#[no_mangle]
pub unsafe extern "C" fn lk_video_track_capture_native(
    track: *mut LkVideoTrackHandle,
    native_frame: *mut c_void,
    width: u32,
    height: u32,
    capture_time_us: i64,
) -> LkResult {
    if track.is_null() {
        return err(1, "track null");
    }
    let shared = &(*track).0.shared;
    if let Err(e) = validate_native(native_frame, width, height, shared.width, shared.height) {
        return video_err(e);
    }
    if shared.mailbox.is_closed() {
        return err(VIDEO_ERR_CLOSED, "video track was closed by lk_disconnect");
    }
    // From here the buffer owns the frame: dropping it calls release_native.
    let Some(buffer) = NativeBuffer::from_host_frame(shared.codec, native_frame, width, height) else {
        return err(VIDEO_ERR_CODEC, "no host encoder with native_to_i420/release_native is registered for the track's codec");
    };
    if !shared.mailbox.post(PendingVideoFrame { buffer: PendingBuffer::Native(buffer), timestamp_us: capture_time_us }) {
        return err(VIDEO_ERR_CLOSED, "video track was closed by lk_disconnect");
    }
    ok()
}

// ---- Host codecs (Path B) ----
//
// The registration is copied into webrtc-sys's process-wide registry, which the encoder and
// decoder factories consult; libwebrtc then calls the host through it on its encoder and
// decoder queues. The structs have the same layout on both sides (tests below check it).

/// # Safety
/// `callbacks` and `info` are NULL or valid for their struct_size.
#[no_mangle]
pub unsafe extern "C" fn lk_register_video_encoder(
    codec: c_int,
    callbacks: *const LkVideoEncoderCallbacks,
    info: *const LkEncoderInfo,
) -> LkResult {
    let enc = match validate_encoder_registration(codec, callbacks, info) {
        Ok(e) => e,
        Err(e) => return video_err(e),
    };
    let r = register_host_encoder(codec, enc, |enc| {
        let cb: hvc::EncoderCallbacks = std::mem::transmute(enc.callbacks);
        let info: hvc::EncoderInfo = std::mem::transmute(enc.info);
        match hvc::lkw_register_host_video_encoder(codec, &cb, &info) {
            hvc::OK => Ok(()),
            rc => Err((VIDEO_ERR_INVALID, format!("webrtc-sys refused the encoder ({rc})"))),
        }
    });
    match r {
        Ok(()) => ok(),
        Err(e) => video_err(e),
    }
}

/// # Safety
/// `callbacks` is NULL or valid for its struct_size.
#[no_mangle]
pub unsafe extern "C" fn lk_register_video_decoder(codec: c_int, callbacks: *const LkVideoDecoderCallbacks) -> LkResult {
    let dec = match validate_decoder_registration(codec, callbacks) {
        Ok(d) => d,
        Err(e) => return video_err(e),
    };
    let r = register_host_decoder(codec, dec, |dec| {
        let cb: hvc::DecoderCallbacks = std::mem::transmute(*dec);
        match hvc::lkw_register_host_video_decoder(codec, &cb) {
            hvc::OK => Ok(()),
            rc => Err((VIDEO_ERR_INVALID, format!("webrtc-sys refused the decoder ({rc})"))),
        }
    });
    match r {
        Ok(()) => ok(),
        Err(e) => video_err(e),
    }
}

fn deliver_code(rc: i32) -> c_int {
    match rc {
        hvc::OK => 0,
        hvc::ERR_INACTIVE => VIDEO_ERR_INACTIVE,
        _ => VIDEO_ERR_INVALID,
    }
}

/// # Safety
/// `sink` came from the encoder's create callback and that encoder is not destroyed;
/// `data` holds `len` bytes; `info` is NULL or valid for its struct_size.
#[no_mangle]
pub unsafe extern "C" fn lk_encoder_deliver(
    sink: *mut LkEncoderSink,
    data: *const u8,
    len: usize,
    info: *const LkEncodedInfo,
) -> c_int {
    if sink.is_null() {
        return VIDEO_ERR_INVALID;
    }
    let info = match validate_encoded(data, len, info) {
        Ok(i) => i,
        Err((code, _)) => return code,
    };
    let info: hvc::EncodedInfo = std::mem::transmute(info);
    deliver_code(hvc::lkw_host_encoder_deliver(sink, data, len, &info))
}

/// # Safety
/// `sink` came from the decoder's create callback and that decoder is not destroyed;
/// `frame` follows the LkI420Planes contract.
#[no_mangle]
pub unsafe extern "C" fn lk_decoder_deliver(sink: *mut LkDecoderSink, frame: *const LkI420Planes, rtp_timestamp: u32) -> c_int {
    if sink.is_null() {
        return VIDEO_ERR_INVALID;
    }
    let frame = match validate_decoded(frame) {
        Ok(f) => f,
        Err((code, _)) => return code,
    };
    let frame: hvc::I420Planes = std::mem::transmute(frame);
    deliver_code(hvc::lkw_host_decoder_deliver(sink, &frame, rtp_timestamp))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;
    use std::time::Instant;

    /// The result's code. A failure's message goes to stderr, so a failed assertion in CI
    /// shows why; anything from a token on is cut, since the message can quote the join URL.
    fn code(r: LkResult) -> i32 {
        let c = r.code;
        if c != 0 && !r.message.is_null() {
            let msg = unsafe { CStr::from_ptr(r.message) }.to_string_lossy().into_owned();
            let cut = ["access_token", "eyJ"].iter().filter_map(|p| msg.find(p)).min().unwrap_or(msg.len());
            eprintln!("LkResult {c}: {}{}", &msg[..cut], if cut < msg.len() { "[cut]" } else { "" });
        }
        unsafe { lk_free_str(r.message as *mut c_char) };
        c
    }

    fn solid_bgra(width: u32, height: u32, bgra: [u8; 4]) -> Vec<u8> {
        bgra.iter().copied().cycle().take((width * height * 4) as usize).collect()
    }

    fn near(actual: u8, expected: u8, tolerance: u8) -> bool {
        actual.abs_diff(expected) <= tolerance
    }

    #[test]
    fn bgra_to_i420_converts_solid_colours() {
        // BT.601 limited range, as libyuv's ARGBToI420 computes it.
        let cases: [([u8; 4], (u8, u8, u8)); 5] = [
            ([0, 0, 255, 255], (82, 90, 240)),    // red
            ([0, 255, 0, 255], (145, 54, 34)),    // green
            ([255, 0, 0, 255], (41, 240, 110)),   // blue
            ([255, 255, 255, 0], (235, 128, 128)), // white; alpha ignored
            ([0, 0, 0, 255], (16, 128, 128)),     // black
        ];
        for (bgra, (ey, eu, ev)) in cases {
            // Odd size and a padded stride exercise the chroma rounding and stride handling.
            let (w, h, stride) = (9u32, 5u32, 9 * 4 + 12);
            let mut src = vec![0xAAu8; (stride * h) as usize];
            for row in 0..h as usize {
                for col in 0..w as usize {
                    let o = row * stride as usize + col * 4;
                    src[o..o + 4].copy_from_slice(&bgra);
                }
            }
            let buf = bgra_to_i420(&src, stride, w, h);
            let (y, u, v) = buf.data();
            assert!(near(y[0], ey, 2) && near(u[0], eu, 2) && near(v[0], ev, 2), "{bgra:?}: got {} {} {}", y[0], u[0], v[0]);
            let (sy, _, _) = buf.strides();
            assert!(near(y[(h as usize - 1) * sy as usize + w as usize - 1], ey, 2), "{bgra:?}: last pixel");
        }
    }

    #[test]
    fn copy_i420_honours_strides() {
        let (w, h) = (5u32, 3u32);
        let (sy, sc) = (8u32, 4u32);
        let y: Vec<u8> = (0..sy * h).map(|i| i as u8).collect();
        let u: Vec<u8> = (0..sc * 2).map(|i| 100 + i as u8).collect();
        let v: Vec<u8> = (0..sc * 2).map(|i| 200 + i as u8).collect();
        let input = I420Input { y: &y, u: &u, v: &v, stride_y: sy, stride_u: sc, stride_v: sc };
        let buf = copy_i420(&input, w, h);
        let (dy, du, dv) = buf.data();
        let (dsy, dsu, _) = buf.strides();
        for r in 0..h as usize {
            assert_eq!(&dy[r * dsy as usize..r * dsy as usize + 5], &y[r * 8..r * 8 + 5]);
        }
        for r in 0..2usize {
            assert_eq!(&du[r * dsu as usize..r * dsu as usize + 3], &u[r * 4..r * 4 + 3]);
            assert_eq!(&dv[r * dsu as usize..r * dsu as usize + 3], &v[r * 4..r * 4 + 3]);
        }
    }

    /// The BGRA entry point converts on the caller's thread and hands frames to the worker,
    /// which feeds a real NativeVideoSource; no server needed.
    #[test]
    fn bgra_capture_hands_off_to_the_worker() {
        let (w, h) = (64u32, 32u32);
        let rt = runtime();
        let source = {
            let _rt = rt.enter();
            NativeVideoSource::new(VideoResolution { width: w, height: h })
        };
        let shared = Arc::new(VideoTrackShared {
            width: w,
            height: h,
            mailbox: FrameMailbox::default(),
            encoder: Mutex::new(None),
            codec: LK_VIDEO_CODEC_VP8,
        });
        let worker = spawn_capture_worker(source, shared.clone()).unwrap();
        let client = lk_client_create();
        let track = Box::into_raw(Box::new(LkVideoTrackHandle(VideoTrackHandleRef {
            client: unsafe { (*(client as *const Client)).0.clone() },
            track_id: 0,
            shared: shared.clone(),
        })));

        let frame = solid_bgra(w, h, [0, 0, 255, 255]);
        const FRAMES: u64 = 200;
        unsafe {
            assert_eq!(code(lk_video_track_capture_bgra(track, frame.as_ptr(), w * 4, w, h + 1, 0)), VIDEO_ERR_INVALID);
            for i in 0..FRAMES {
                assert_eq!(code(lk_video_track_capture_bgra(track, frame.as_ptr(), w * 4, w, h, i as i64 * 33_333)), 0);
            }
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while shared.mailbox.captured() + shared.mailbox.dropped() < FRAMES {
            assert!(Instant::now() < deadline, "worker did not drain the mailbox");
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut stats = LkVideoStats { struct_size: std::mem::size_of::<LkVideoStats>() as u32, ..Default::default() };
        unsafe { assert_eq!(code(lk_get_video_stats(track, &mut stats)), 0) };
        assert!(stats.frames_captured >= 1);
        assert_eq!(stats.frames_captured + stats.frames_dropped, FRAMES);
        assert_eq!(stats.encoder_stats_valid, 0);

        // What lk_disconnect does to a pipeline: later captures report the closed track.
        shared.mailbox.close();
        worker.join().unwrap();
        unsafe {
            assert_eq!(code(lk_video_track_capture_bgra(track, frame.as_ptr(), w * 4, w, h, 0)), VIDEO_ERR_CLOSED);
            assert_eq!(code(lk_video_track_destroy(track)), 0);
        }
        lk_client_destroy(client);
    }

    #[test]
    fn encoder_stats_sum_layers_and_resolve_the_codec() {
        use livekit::webrtc::stats::{CodecStats, OutboundRtpStats};
        let layer = |w: u32, encoded: u32, codec_id: &str, limit| {
            let mut o = OutboundRtpStats::default();
            o.stream.kind = "video".into();
            o.stream.codec_id = codec_id.into();
            o.outbound.frame_width = w;
            o.outbound.frame_height = w / 2;
            o.outbound.frames_encoded = encoded;
            o.outbound.frames_sent = encoded;
            o.outbound.key_frames_encoded = 1;
            o.outbound.target_bitrate = 1000.0;
            o.outbound.frames_per_second = 30.0;
            o.outbound.quality_limitation_reason = limit;
            RtcStats::OutboundRtp(o)
        };
        let mut codec = CodecStats::default();
        codec.rtc.id = "c1".into();
        codec.codec.mime_type = "video/VP9".into();
        let stats = vec![
            layer(320, 10, "c1", QualityLimitationReason::None),
            layer(1280, 20, "c1", QualityLimitationReason::Cpu),
            RtcStats::Codec(codec),
        ];
        let s = summarize_encoder_stats(&stats).unwrap();
        assert_eq!(s.encoder_stats_valid, 1);
        assert_eq!((s.frames_encoded, s.frames_sent, s.key_frames_encoded), (30, 30, 2));
        assert_eq!(s.target_bitrate_bps, 2000.0);
        assert_eq!((s.encode_width, s.encode_height), (1280, 640));
        assert_eq!(s.quality_limitation, 1);
        assert_eq!(s.codec, LK_VIDEO_CODEC_VP9);
        assert!(summarize_encoder_stats(&[]).is_none());
    }

    // ---- End to end against a LiveKit server (skipped unless configured) ----

    struct Received {
        frames: AtomicU32,
        width: AtomicU32,
        height: AtomicU32,
        center_y: AtomicU32,
        names_ok: AtomicU32,
        reconnected: AtomicU32,
    }

    /// Counts Reconnecting -> Connected transitions of the publisher.
    extern "C" fn on_publisher_state(user: *mut c_void, state: LkConnectionState, _reason: c_int, _msg: *const c_char) {
        static RECONNECTING: AtomicU32 = AtomicU32::new(0);
        let r = unsafe { &*(user as *const Received) };
        match state {
            LkConnectionState::Reconnecting => RECONNECTING.store(1, Ordering::Relaxed),
            LkConnectionState::Connected if RECONNECTING.swap(0, Ordering::Relaxed) == 1 => {
                r.reconnected.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
    }

    extern "C" fn on_video(user: *mut c_void, participant: *const c_char, track: *const c_char, frame: *const LkVideoFrameI420) {
        let r = unsafe { &*(user as *const Received) };
        let f = unsafe { &*frame };
        let participant = unsafe { CStr::from_ptr(participant) }.to_str().unwrap_or("");
        let track = unsafe { CStr::from_ptr(track) }.to_str().unwrap_or("");
        if participant == "video-pub" && track == "e2e-video" {
            r.names_ok.store(1, Ordering::Relaxed);
        }
        let y = unsafe { *f.y.add((f.height / 2 * f.stride_y + f.width / 2) as usize) };
        r.width.store(f.width, Ordering::Relaxed);
        r.height.store(f.height, Ordering::Relaxed);
        r.center_y.store(y as u32, Ordering::Relaxed);
        r.frames.fetch_add(1, Ordering::Relaxed);
    }

    fn server() -> Option<(String, String, String)> {
        let get = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Some((get("LK_TEST_SERVER_URL")?, get("LK_TEST_API_KEY")?, get("LK_TEST_API_SECRET")?))
    }

    fn token(key: &str, secret: &str, room: &str, identity: &str) -> CString {
        let jwt = livekit_api::access_token::AccessToken::with_api_key(key, secret)
            .with_identity(identity)
            .with_grants(livekit_api::access_token::VideoGrants { room_join: true, room: room.into(), ..Default::default() })
            .to_jwt()
            .unwrap();
        CString::new(jwt).unwrap()
    }

    /// Pushes frames for up to `secs` until `target` more frames have arrived.
    fn pump(track: *mut LkVideoTrackHandle, frame: &[u8], w: u32, h: u32, received: &Received, target: u32, secs: u64) -> u32 {
        let start = received.frames.load(Ordering::Relaxed);
        let begin = Instant::now();
        while begin.elapsed() < Duration::from_secs(secs) && received.frames.load(Ordering::Relaxed) - start < target {
            let ts = begin.elapsed().as_micros() as i64 + 1;
            assert_eq!(code(unsafe { lk_video_track_capture_bgra(track, frame.as_ptr(), w * 4, w, h, ts) }), 0);
            std::thread::sleep(Duration::from_millis(33));
        }
        received.frames.load(Ordering::Relaxed) - start
    }

    fn loopback(url: &str, key: &str, secret: &str, codec: c_int) {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let room = format!("ffi-video-{}-{}-{}", codec, std::process::id(), nanos);
        let url_c = CString::new(url).unwrap();
        let received = Box::new(Received {
            frames: AtomicU32::new(0),
            width: AtomicU32::new(0),
            height: AtomicU32::new(0),
            center_y: AtomicU32::new(0),
            names_ok: AtomicU32::new(0),
            reconnected: AtomicU32::new(0),
        });
        let sub = lk_client_create();
        let publ = lk_client_create();
        unsafe {
            assert_eq!(code(lk_client_set_video_callback(sub, Some(on_video), &*received as *const Received as *mut c_void)), 0);
            let t = token(key, secret, &room, "video-sub");
            assert_eq!(code(lk_connect_with_role(sub, url_c.as_ptr(), t.as_ptr(), LkRole::Subscriber)), 0);
            assert_eq!(code(lk_set_connection_callback(publ, Some(on_publisher_state), &*received as *const Received as *mut c_void)), 0);
            let t = token(key, secret, &room, "video-pub");
            assert_eq!(code(lk_connect_with_role(publ, url_c.as_ptr(), t.as_ptr(), LkRole::Publisher)), 0);

            let (w, h) = (320u32, 240u32);
            let name = CString::new("e2e-video").unwrap();
            let mut cfg = LkVideoTrackConfig {
                struct_size: std::mem::size_of::<LkVideoTrackConfig>() as u32,
                track_name: name.as_ptr(),
                width: w,
                height: h,
                max_fps: 30.0,
                max_bitrate_bps: 0,
                codec: LK_VIDEO_CODEC_H264,
                simulcast: 0,
                source: LK_VIDEO_SOURCE_CAMERA,
            };
            let mut track: *mut LkVideoTrackHandle = ptr::null_mut();
            assert_eq!(code(lk_video_track_create(publ, &cfg, &mut track)), VIDEO_ERR_CODEC);
            cfg.codec = codec;
            assert_eq!(code(lk_video_track_create(publ, &cfg, &mut track)), 0);

            let red = solid_bgra(w, h, [0, 0, 255, 255]);
            let got = pump(track, &red, w, h, &received, 30, 15);
            assert!(got >= 30, "codec {codec}: only {got} frames arrived");
            assert_eq!((received.width.load(Ordering::Relaxed), received.height.load(Ordering::Relaxed)), (w, h));
            assert_eq!(received.names_ok.load(Ordering::Relaxed), 1, "participant / track names");
            let y = received.center_y.load(Ordering::Relaxed) as u8;
            assert!(near(y, 82, 12), "codec {codec}: centre luma {y}, expected about 82 (red)");

            let mut stats = LkVideoStats { struct_size: std::mem::size_of::<LkVideoStats>() as u32, ..Default::default() };
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                assert_eq!(code(lk_get_video_stats(track, &mut stats)), 0);
                if stats.encoder_stats_valid == 1 || Instant::now() > deadline {
                    break;
                }
                pump(track, &red, w, h, &received, 1, 1);
            }
            println!("codec {codec}: {stats:?}");
            assert!(stats.frames_captured > 0);
            assert_eq!(stats.encoder_stats_valid, 1, "no encoder stats");
            assert_eq!(stats.codec, codec, "negotiated codec");
            assert!(stats.frames_encoded > 0);

            // SDK-driven reconnect: the server drops the publisher's session without a leave,
            // the SDK reconnects and republishes the track, and frames keep flowing.
            {
                // Taken out of the state so no FFI lock is held while the request is sent.
                let c = &*(publ as *const Client);
                let (room, rt) = {
                    let mut g = c.0.lock().unwrap();
                    (g.room.take().unwrap(), g.rt.clone())
                };
                rt.block_on(room.simulate_scenario(livekit::SimulateScenario::SignalReconnect)).unwrap();
                c.0.lock().unwrap().room = Some(room);
            }
            let got = pump(track, &red, w, h, &received, 30, 30);
            assert_eq!(received.reconnected.load(Ordering::Relaxed), 1, "codec {codec}: publisher did not report Reconnecting -> Connected");
            assert!(got >= 30, "codec {codec}: only {got} frames after the SDK reconnect");

            // Own disconnect closes the track; the handle still has to be destroyed.
            assert_eq!(code(lk_disconnect(publ)), 0);
            assert_eq!(code(lk_video_track_capture_bgra(track, red.as_ptr(), w * 4, w, h, 0)), VIDEO_ERR_CLOSED);
            assert_eq!(code(lk_video_track_destroy(track)), 0);
            assert_eq!(code(lk_disconnect(sub)), 0);
        }
        lk_client_destroy(publ);
        lk_client_destroy(sub);
        drop(received);
    }

    /// Needs LK_TEST_SERVER_URL, LK_TEST_API_KEY and LK_TEST_API_SECRET (for example a
    /// local `livekit-server --dev`); without them it passes without doing anything.
    #[test]
    fn e2e_video_loopback() {
        let _lock = HOST_CODEC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_all_host_codecs();
        let Some((url, key, secret)) = server() else {
            eprintln!("e2e_video_loopback skipped: set LK_TEST_SERVER_URL, LK_TEST_API_KEY, LK_TEST_API_SECRET");
            return;
        };
        for codec in [LK_VIDEO_CODEC_VP8, LK_VIDEO_CODEC_VP9, LK_VIDEO_CODEC_AV1] {
            loopback(&url, &key, &secret, codec);
        }
    }

    /// Tracks published one after another on one connection each use the codec they asked
    /// for. The SFU answers later video m-sections from the codec list of the first one, so
    /// every offer has to list all codecs with the requested one first (built-in encoders).
    /// Needs LK_TEST_SERVER_URL, LK_TEST_API_KEY and LK_TEST_API_SECRET.
    #[test]
    fn e2e_second_track_uses_its_own_codec() {
        let _lock = HOST_CODEC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_all_host_codecs();
        let Some((url, key, secret)) = server() else {
            eprintln!("e2e_second_track_uses_its_own_codec skipped: set LK_TEST_SERVER_URL, LK_TEST_API_KEY, LK_TEST_API_SECRET");
            return;
        };
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let room = format!("ffi-codecs-{}-{}", std::process::id(), nanos);
        let url_c = CString::new(url).unwrap();
        let received = Box::new(Received {
            frames: AtomicU32::new(0),
            width: AtomicU32::new(0),
            height: AtomicU32::new(0),
            center_y: AtomicU32::new(0),
            names_ok: AtomicU32::new(0),
            reconnected: AtomicU32::new(0),
        });
        let sub = lk_client_create();
        let publ = lk_client_create();
        unsafe {
            assert_eq!(code(lk_client_set_video_callback(sub, Some(on_video), &*received as *const Received as *mut c_void)), 0);
            let t = token(&key, &secret, &room, "video-sub");
            assert_eq!(code(lk_connect_with_role(sub, url_c.as_ptr(), t.as_ptr(), LkRole::Subscriber)), 0);
            let t = token(&key, &secret, &room, "video-pub");
            assert_eq!(code(lk_connect_with_role(publ, url_c.as_ptr(), t.as_ptr(), LkRole::Publisher)), 0);

            let (w, h) = (320u32, 240u32);
            let red = solid_bgra(w, h, [0, 0, 255, 255]);
            let name = CString::new("e2e-video").unwrap();
            for codec in [LK_VIDEO_CODEC_VP8, LK_VIDEO_CODEC_AV1, LK_VIDEO_CODEC_VP9, LK_VIDEO_CODEC_VP8] {
                let cfg = LkVideoTrackConfig {
                    struct_size: std::mem::size_of::<LkVideoTrackConfig>() as u32,
                    track_name: name.as_ptr(),
                    width: w,
                    height: h,
                    max_fps: 30.0,
                    max_bitrate_bps: 0,
                    codec,
                    simulcast: 0,
                    source: LK_VIDEO_SOURCE_CAMERA,
                };
                let mut track: *mut LkVideoTrackHandle = ptr::null_mut();
                assert_eq!(code(lk_video_track_create(publ, &cfg, &mut track)), 0);
                let got = pump(track, &red, w, h, &received, 30, 15);
                assert!(got >= 30, "codec {codec}: only {got} frames arrived");
                let mut stats = LkVideoStats { struct_size: std::mem::size_of::<LkVideoStats>() as u32, ..Default::default() };
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    assert_eq!(code(lk_get_video_stats(track, &mut stats)), 0);
                    if stats.encoder_stats_valid == 1 || Instant::now() > deadline {
                        break;
                    }
                    pump(track, &red, w, h, &received, 1, 1);
                }
                assert_eq!(stats.encoder_stats_valid, 1, "codec {codec}: no encoder stats");
                assert_eq!(stats.codec, codec, "track asked for codec {codec} but is sent as codec {}", stats.codec);
                assert_eq!(code(lk_video_track_destroy(track)), 0);
            }
            assert_eq!(code(lk_disconnect(publ)), 0);
            assert_eq!(code(lk_disconnect(sub)), 0);
        }
        lk_client_destroy(publ);
        lk_client_destroy(sub);
        drop(received);
    }
    // ---- Audio ----

    /// A full ring drops whole frames: half a stereo frame would swap left and right from then on.
    #[test]
    fn audio_ring_keeps_stereo_frames_whole() {
        // Room for three and a half stereo frames, so a push has to stop inside a frame.
        let (prod, mut cons) = RingBuffer::<i16>::new(7);
        let overruns = Arc::new(AtomicI32::new(0));
        let mut ring = AudioRing { prod, capacity_frames: 3, underruns: Arc::new(AtomicI32::new(0)), overruns: overruns.clone() };
        ring.push_frames(&[1, -1, 2, -2, 3, -3, 4, -4], 2);
        assert_eq!(overruns.load(Ordering::Relaxed), 1);

        let mut out = [0i16; 4];
        assert_eq!(pop_frames(&mut cons, &mut out, 2), 4);
        assert_eq!(out, [1, -1, 2, -2]);
        ring.push_frames(&[5, -5], 2);
        assert_eq!(pop_frames(&mut cons, &mut out, 2), 4);
        assert_eq!(out, [3, -3, 5, -5]);
        assert_eq!(pop_frames(&mut cons, &mut out, 2), 0);
    }

    /// The worker can run while a frame is half written.
    #[test]
    fn audio_ring_pop_leaves_half_a_frame() {
        let (mut prod, mut cons) = RingBuffer::<i16>::new(8);
        for s in [1, -1, 2] {
            prod.push(s).unwrap();
        }
        let mut out = [0i16; 4];
        assert_eq!(pop_frames(&mut cons, &mut out, 2), 2);
        assert_eq!(&out[..2], [1, -1]);
        prod.push(-2).unwrap();
        assert_eq!(pop_frames(&mut cons, &mut out, 2), 2);
        assert_eq!(&out[..2], [2, -2]);
    }

    #[derive(Default)]
    struct ReceivedAudio {
        /// Callbacks that carried an audible signal.
        loud: AtomicU32,
        rate: AtomicU32,
        channels: AtomicU32,
    }

    extern "C" fn on_audio(user: *mut c_void, pcm: *const i16, frames: usize, channels: c_int, rate: c_int, _participant: *const c_char, _track: *const c_char) {
        let r = unsafe { &*(user as *const ReceivedAudio) };
        let pcm = unsafe { std::slice::from_raw_parts(pcm, frames * channels as usize) };
        r.rate.store(rate as u32, Ordering::Relaxed);
        r.channels.store(channels as u32, Ordering::Relaxed);
        if pcm.iter().any(|s| s.unsigned_abs() > 2_000) {
            r.loud.fetch_add(1, Ordering::Relaxed);
        }
    }

    struct AudioPair {
        sub: *mut LkClientHandle,
        publ: *mut LkClientHandle,
        received: Box<ReceivedAudio>,
    }

    /// A publisher and a subscriber in a room of their own; None without a configured server.
    fn audio_pair(test: &str) -> Option<AudioPair> {
        let Some((url, key, secret)) = server() else {
            eprintln!("{test} skipped: set LK_TEST_SERVER_URL, LK_TEST_API_KEY, LK_TEST_API_SECRET");
            return None;
        };
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let room = format!("ffi-audio-{}-{}", std::process::id(), nanos);
        let url_c = CString::new(url).unwrap();
        let received = Box::new(ReceivedAudio::default());
        let (sub, publ) = (lk_client_create(), lk_client_create());
        assert_eq!(code(lk_client_set_audio_callback_ex(sub, Some(on_audio), &*received as *const ReceivedAudio as *mut c_void)), 0);
        let t = token(&key, &secret, &room, "audio-sub");
        assert_eq!(code(lk_connect_with_role(sub, url_c.as_ptr(), t.as_ptr(), LkRole::Subscriber)), 0);
        let t = token(&key, &secret, &room, "audio-pub");
        assert_eq!(code(lk_connect_with_role(publ, url_c.as_ptr(), t.as_ptr(), LkRole::Publisher)), 0);
        Some(AudioPair { sub, publ, received })
    }

    impl Drop for AudioPair {
        fn drop(&mut self) {
            lk_client_destroy(self.publ);
            lk_client_destroy(self.sub);
        }
    }

    fn state_of(client: *mut LkClientHandle) -> Arc<Mutex<ClientState>> {
        unsafe { (*(client as *const Client)).0.clone() }
    }

    fn audio_track(client: *mut LkClientHandle, name: &str, rate: u32, channels: u32) -> *mut LkAudioTrackHandle {
        let name = CString::new(name).unwrap();
        let cfg = LkAudioTrackConfig { track_name: name.as_ptr(), sample_rate: rate as c_int, channels: channels as c_int, buffer_ms: 1_000 };
        let mut track: *mut LkAudioTrackHandle = ptr::null_mut();
        assert_eq!(code(lk_audio_track_create(client, &cfg, &mut track)), 0);
        assert!(!track.is_null());
        track
    }

    /// Publishes `ms` of audio in real time, 10 ms at a time.
    fn push_audio(track: *mut LkAudioTrackHandle, rate: u32, channels: u32, ms: u32, mut sample: impl FnMut(usize) -> i16) {
        let per_push = (rate / 100) as usize;
        let begin = Instant::now();
        let mut n = 0usize;
        for i in 0..ms / 10 {
            let pcm: Vec<i16> = (0..per_push).flat_map(|k| std::iter::repeat_n(sample(n + k), channels as usize)).collect();
            n += per_push;
            assert_eq!(code(lk_audio_track_publish_pcm_i16(track, pcm.as_ptr(), per_push)), 0);
            std::thread::sleep((Duration::from_millis(10) * (i + 1)).saturating_sub(begin.elapsed()));
        }
    }

    fn tone(rate: u32) -> impl FnMut(usize) -> i16 {
        move |n| ((n as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 10_000.0) as i16
    }

    /// Audio published at every rate the plugin sends arrives. 44.1 kHz used to abort the process:
    /// its 441 samples per 10 ms were passed as a queue length in ms, which must be a multiple of 10.
    #[test]
    fn e2e_audio_loopback_at_every_rate() {
        for rate in [8_000, 11_025, 12_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000] {
            let Some(pair) = audio_pair("e2e_audio_loopback_at_every_rate") else { return; };
            let track = audio_track(pair.publ, "e2e-audio", rate, 1);
            push_audio(track, rate, 1, 2_000, tone(rate));
            let loud = pair.received.loud.load(Ordering::Relaxed);
            assert!(loud >= 50, "{rate} Hz: only {loud} audible callbacks");
            assert_eq!((pair.received.rate.load(Ordering::Relaxed), pair.received.channels.load(Ordering::Relaxed)), (48_000, 1));
            assert_eq!(code(lk_audio_track_destroy(track)), 0);
        }
    }

    /// Bytes and packets the publisher sent on its only audio track.
    fn audio_sent(client: *mut LkClientHandle) -> (u64, u64) {
        let (track, rt) = {
            let state = state_of(client);
            let g = state.lock().unwrap();
            (g.audio_tracks.values().next().unwrap().local_track.clone(), g.rt.clone())
        };
        rt.block_on(track.get_stats()).unwrap().iter().find_map(|s| match s {
            RtcStats::OutboundRtp(o) => Some((o.sent.bytes_sent, o.sent.packets_sent)),
            _ => None,
        }).expect("no outbound stats")
    }

    /// lk_set_audio_publish_options reaches the encoder: the bitrate, and DTX on or off.
    #[test]
    fn e2e_audio_publish_options_apply() {
        // White noise, so the encoder uses all the bitrate it is allowed.
        fn noise() -> impl FnMut(usize) -> i16 {
            let mut x = 0x1234_5678u32;
            move |_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x as i16) / 4
            }
        }
        let measure = |bitrate: c_int, dtx: c_int, silent: bool| -> Option<(u64, u64)> {
            let pair = audio_pair("e2e_audio_publish_options_apply")?;
            assert_eq!(code(lk_set_audio_publish_options(pair.publ, bitrate, dtx, 0)), 0);
            let track = audio_track(pair.publ, "e2e-audio", 48_000, 1);
            let mut n = noise();
            let mut sample = move |i| if silent { 0 } else { n(i) };
            push_audio(track, 48_000, 1, 1_500, &mut sample);
            let before = audio_sent(pair.publ);
            push_audio(track, 48_000, 1, 2_000, &mut sample);
            let after = audio_sent(pair.publ);
            assert_eq!(code(lk_audio_track_destroy(track)), 0);
            Some((after.0 - before.0, after.1 - before.1))
        };
        let Some((low, _)) = measure(16_000, 0, false) else { return; };
        let (high, _) = measure(96_000, 0, false).unwrap();
        println!("bytes in 2 s: {low} at 16 kbps, {high} at 96 kbps");
        assert!(high > low * 3, "bitrate ignored: {low} bytes at 16 kbps, {high} at 96 kbps");
        let (_, dtx_off) = measure(48_000, 0, true).unwrap();
        let (_, dtx_on) = measure(48_000, 1, true).unwrap();
        println!("packets of silence in 2 s: {dtx_off} without DTX, {dtx_on} with DTX");
        assert!(dtx_off >= 80, "silence is not sent with DTX off: {dtx_off} packets in 2 s");
        assert!(dtx_on < 40, "DTX on still sent {dtx_on} packets of silence in 2 s");
    }

    /// Destroying a track unpublishes it, so subscribers do not keep a silent track.
    #[test]
    fn e2e_audio_track_destroy_unpublishes() {
        let Some(pair) = audio_pair("e2e_audio_track_destroy_unpublishes") else { return; };
        let remote_tracks = || -> usize {
            let state = state_of(pair.sub);
            let g = state.lock().unwrap();
            g.room.as_ref().unwrap().remote_participants().values().map(|p| p.track_publications().len()).sum()
        };
        let track = audio_track(pair.publ, "e2e-audio", 48_000, 1);
        assert!(wait_for(5, || remote_tracks() == 1, || {}), "track never published");
        assert_eq!(code(lk_audio_track_destroy(track)), 0);
        assert!(wait_for(5, || remote_tracks() == 0, || {}), "the subscriber still sees the destroyed track");
    }

    /// Publishing waits for the server; the client stays usable meanwhile.
    #[test]
    fn e2e_audio_track_create_leaves_the_client_usable() {
        let Some(pair) = audio_pair("e2e_audio_track_create_leaves_the_client_usable") else { return; };
        let state = state_of(pair.publ);
        let done = Arc::new(AtomicU32::new(0));
        let watcher = std::thread::spawn({
            let done = done.clone();
            move || {
                let mut longest = Duration::ZERO;
                while done.load(Ordering::Relaxed) == 0 {
                    let begin = Instant::now();
                    drop(state.lock().unwrap());
                    longest = longest.max(begin.elapsed());
                    std::thread::sleep(Duration::from_micros(200));
                }
                longest
            }
        });
        let begin = Instant::now();
        let track = audio_track(pair.publ, "e2e-audio", 48_000, 1);
        let took = begin.elapsed();
        done.store(1, Ordering::Relaxed);
        let longest = watcher.join().unwrap();
        println!("create took {took:?}, longest wait for the client {longest:?}");
        assert!(longest < took / 2, "the client was locked for {longest:?} of the {took:?} a create takes");
        assert_eq!(code(lk_audio_track_destroy(track)), 0);
    }

    /// The task that forwards a remote audio track ends with the session. It holds the client's
    /// state, so a leaked one keeps the client and the track alive for the life of the process.
    #[test]
    fn e2e_audio_forwarder_ends_on_disconnect() {
        let Some(pair) = audio_pair("e2e_audio_forwarder_ends_on_disconnect") else { return; };
        let state = state_of(pair.sub);
        let track = audio_track(pair.publ, "e2e-audio", 48_000, 1);
        push_audio(track, 48_000, 1, 1_000, tone(48_000));
        assert!(pair.received.loud.load(Ordering::Relaxed) > 0, "no audio arrived");
        assert_eq!(code(lk_audio_track_destroy(track)), 0);
        assert_eq!(code(lk_disconnect(pair.sub)), 0);
        // Left: the client handle and this test.
        assert!(wait_for(5, || Arc::strong_count(&state) == 2, || {}), "{} references to the client state remain", Arc::strong_count(&state));
    }

    /// The SDK reads a connection's descriptions from its own tasks, on every reconnect among
    /// other times, while WebRTC's signaling thread replaces them. Two connections renegotiate
    /// here while other threads read; reading a freed description crashes the process.
    #[test]
    fn descriptions_can_be_read_while_renegotiating() {
        use livekit::webrtc::data_channel::DataChannelInit;
        use livekit::webrtc::peer_connection::{AnswerOptions, OfferOptions};
        use livekit::webrtc::peer_connection_factory::{PeerConnectionFactory, RtcConfiguration};

        let factory = PeerConnectionFactory::default();
        let config = RtcConfiguration {
            ice_servers: vec![],
            continual_gathering_policy: livekit::webrtc::peer_connection_factory::ContinualGatheringPolicy::GatherOnce,
            ice_transport_type: livekit::webrtc::peer_connection_factory::IceTransportsType::All,
        };
        let a = factory.create_peer_connection(config.clone()).unwrap();
        let b = factory.create_peer_connection(config).unwrap();
        let _dc = a.create_data_channel("dc", DataChannelInit::default()).unwrap();

        let done = Arc::new(AtomicU32::new(0));
        let readers: Vec<_> = [a.clone(), b.clone()]
            .into_iter()
            .map(|pc| {
                let done = done.clone();
                std::thread::spawn(move || {
                    let mut read = 0u32;
                    while done.load(Ordering::Relaxed) == 0 {
                        for d in [pc.current_local_description(), pc.current_remote_description()].into_iter().flatten() {
                            assert!(d.to_string().starts_with("v=0"));
                            read += 1;
                        }
                    }
                    read
                })
            })
            .collect();

        runtime().block_on(async {
            let begin = Instant::now();
            while begin.elapsed() < Duration::from_secs(2) {
                let offer = a.create_offer(OfferOptions::default()).await.unwrap();
                a.set_local_description(offer.clone()).await.unwrap();
                b.set_remote_description(offer).await.unwrap();
                let answer = b.create_answer(AnswerOptions::default()).await.unwrap();
                b.set_local_description(answer.clone()).await.unwrap();
                a.set_remote_description(answer).await.unwrap();
            }
        });
        done.store(1, Ordering::Relaxed);
        for r in readers {
            assert!(r.join().unwrap() > 0);
        }
        a.close();
        b.close();
    }

    // ---- Host codecs (Path B) ----

    fn reset_all_host_codecs() {
        reset_host_codecs(|| unsafe { hvc::lkw_clear_host_video_codecs() });
    }

    /// The FFI hands its structs to webrtc-sys by transmute; both sides must agree.
    #[test]
    fn host_codec_structs_match_webrtc_sys() {
        use std::mem::{offset_of, size_of};
        assert_eq!(size_of::<LkI420Planes>(), size_of::<hvc::I420Planes>());
        assert_eq!(offset_of!(LkI420Planes, stride_v), offset_of!(hvc::I420Planes, stride_v));
        assert_eq!(size_of::<LkI420PlanesMut>(), size_of::<hvc::I420PlanesMut>());
        assert_eq!(size_of::<LkEncoderSettings>(), size_of::<hvc::EncoderSettings>());
        assert_eq!(offset_of!(LkEncoderSettings, screen_content), offset_of!(hvc::EncoderSettings, screen_content));
        assert_eq!(offset_of!(LkEncoderSettings, max_framerate), offset_of!(hvc::EncoderSettings, max_framerate));
        assert_eq!(size_of::<LkEncodedInfo>(), size_of::<hvc::EncodedInfo>());
        assert_eq!(offset_of!(LkEncodedInfo, qp), offset_of!(hvc::EncodedInfo, qp));
        assert_eq!(offset_of!(LkEncodedInfo, capture_time_us), offset_of!(hvc::EncodedInfo, capture_time_us));
        assert_eq!(size_of::<LkEncoderInfo>(), size_of::<hvc::EncoderInfo>());
        assert_eq!(offset_of!(LkEncoderInfo, implementation_name), offset_of!(hvc::EncoderInfo, implementation_name));
        assert_eq!(size_of::<LkVideoEncoderCallbacks>(), size_of::<hvc::EncoderCallbacks>());
        assert_eq!(offset_of!(LkVideoEncoderCallbacks, release_native), offset_of!(hvc::EncoderCallbacks, release_native));
        assert_eq!(offset_of!(LkVideoEncoderCallbacks, set_rates), offset_of!(hvc::EncoderCallbacks, set_rates));
        assert_eq!(size_of::<LkVideoDecoderCallbacks>(), size_of::<hvc::DecoderCallbacks>());
        assert_eq!(offset_of!(LkVideoDecoderCallbacks, destroy), offset_of!(hvc::DecoderCallbacks, destroy));
    }

    /// Counters shared by one registration's callbacks (its `user` pointer).
    #[derive(Default)]
    struct HostStats {
        creates: AtomicU32,
        destroys: AtomicU32,
        encodes: AtomicU32,
        native_encodes: AtomicU32,
        keyframe_requests: AtomicU32,
        rate_updates: AtomicU32,
        last_bitrate: AtomicU64,
        created_width: AtomicU32,
        delivered: AtomicU32,
        delivered_inactive: AtomicU32,
        to_i420: AtomicU32,
        released: AtomicU32,
        decoder_creates: AtomicU32,
        decoder_destroys: AtomicU32,
        decodes: AtomicU32,
        decode_matches: AtomicU32,
        decode_mismatches: AtomicU32,
        fail_decode_at: AtomicU32,
    }

    /// A fake hardware encoder: it ignores the pixels and replays a pre-encoded clip
    /// (tests/fixtures), restarting at the clip's keyframe whenever libwebrtc asks for one.
    struct TestHost {
        stats: HostStats,
        clip: Vec<(Vec<u8>, bool)>,
        /// Deliver from a worker thread instead of inside encode.
        deliver_async: bool,
    }

    struct SendPtr(*mut c_void);
    unsafe impl Send for SendPtr {}

    struct TestEncoder {
        host: &'static TestHost,
        sink: *mut c_void,
        next: usize,
        width: u32,
        height: u32,
        worker: Option<(std::sync::mpsc::Sender<(usize, u32, i64)>, std::thread::JoinHandle<()>)>,
    }

    unsafe fn deliver_clip_frame(host: &TestHost, sink: *mut c_void, idx: usize, rtp: u32, capture_us: i64, w: u32, h: u32) {
        let (au, key) = &host.clip[idx];
        let info = LkEncodedInfo {
            struct_size: std::mem::size_of::<LkEncodedInfo>() as u32,
            rtp_timestamp: rtp,
            capture_time_us: capture_us,
            width: w,
            height: h,
            keyframe: *key as c_int,
            qp: -1,
        };
        match lk_encoder_deliver(sink, au.as_ptr(), au.len(), &info) {
            0 => host.stats.delivered.fetch_add(1, Ordering::Relaxed),
            VIDEO_ERR_INACTIVE => host.stats.delivered_inactive.fetch_add(1, Ordering::Relaxed),
            other => panic!("lk_encoder_deliver returned {other}"),
        };
    }

    unsafe extern "C" fn enc_create(user: *mut c_void, s: *const LkEncoderSettings, sink: *mut LkEncoderSink, out: *mut *mut c_void) -> c_int {
        let host = &*(user as *const TestHost);
        let s = &*s;
        host.stats.creates.fetch_add(1, Ordering::Relaxed);
        host.stats.created_width.store(s.width, Ordering::Relaxed);
        let worker = host.deliver_async.then(|| {
            let (tx, rx) = std::sync::mpsc::channel::<(usize, u32, i64)>();
            let (sink, (w, h)) = (SendPtr(sink), (s.width, s.height));
            let host_ptr = SendPtr(user);
            let join = std::thread::spawn(move || {
                let (sink, host) = (sink, host_ptr);
                let host = &*(host.0 as *const TestHost);
                while let Ok((idx, rtp, cap)) = rx.recv() {
                    deliver_clip_frame(host, sink.0, idx, rtp, cap, w, h);
                }
            });
            (tx, join)
        });
        let enc = Box::new(TestEncoder { host, sink, next: 0, width: s.width, height: s.height, worker });
        *out = Box::into_raw(enc) as *mut c_void;
        0
    }

    unsafe extern "C" fn enc_encode(enc: *mut c_void, native: *mut c_void, i420: *const LkI420Planes, rtp: u32, capture_us: i64, key: c_int) -> c_int {
        let e = &mut *(enc as *mut TestEncoder);
        let stats = &e.host.stats;
        stats.encodes.fetch_add(1, Ordering::Relaxed);
        assert!(native.is_null() != i420.is_null(), "exactly one of native / i420");
        if !native.is_null() {
            stats.native_encodes.fetch_add(1, Ordering::Relaxed);
        } else {
            assert_eq!(((*i420).width, (*i420).height), (e.width, e.height));
        }
        if key != 0 {
            stats.keyframe_requests.fetch_add(1, Ordering::Relaxed);
            e.next = 0;
        }
        let idx = e.next;
        e.next = (e.next + 1) % e.host.clip.len();
        match &e.worker {
            Some((tx, _)) => tx.send((idx, rtp, capture_us)).unwrap(),
            None => deliver_clip_frame(e.host, e.sink, idx, rtp, capture_us, e.width, e.height),
        }
        0
    }

    unsafe extern "C" fn enc_set_rates(enc: *mut c_void, bps: u64, _fps: f64) {
        let e = &*(enc as *const TestEncoder);
        e.host.stats.rate_updates.fetch_add(1, Ordering::Relaxed);
        e.host.stats.last_bitrate.store(bps, Ordering::Relaxed);
    }

    unsafe extern "C" fn enc_destroy(enc: *mut c_void) {
        let e = Box::from_raw(enc as *mut TestEncoder);
        if let Some((tx, join)) = e.worker {
            drop(tx);
            join.join().unwrap();
        }
        e.host.stats.destroys.fetch_add(1, Ordering::Relaxed);
    }

    /// Native frames in these tests are a boxed luma value.
    unsafe extern "C" fn enc_native_to_i420(user: *mut c_void, frame: *mut c_void, dst: *const LkI420PlanesMut) -> c_int {
        let host = &*(user as *const TestHost);
        host.stats.to_i420.fetch_add(1, Ordering::Relaxed);
        let d = &*dst;
        let luma = *(frame as *const u8);
        let (cw, ch) = ((d.width + 1) / 2, (d.height + 1) / 2);
        for r in 0..d.height as usize {
            std::ptr::write_bytes(d.y.add(r * d.stride_y as usize), luma, d.width as usize);
        }
        for r in 0..ch as usize {
            std::ptr::write_bytes(d.u.add(r * d.stride_u as usize), 128, cw as usize);
            std::ptr::write_bytes(d.v.add(r * d.stride_v as usize), 128, cw as usize);
        }
        0
    }

    unsafe extern "C" fn enc_release_native(user: *mut c_void, frame: *mut c_void) {
        let host = &*(user as *const TestHost);
        host.stats.released.fetch_add(1, Ordering::Relaxed);
        drop(Box::from_raw(frame as *mut u8));
    }

    struct TestDecoder {
        host: &'static TestHost,
        sink: *mut c_void,
    }

    /// Luma of the pictures the fake decoder returns, so the receiver can tell them apart.
    const DECODED_LUMA: u8 = 99;

    unsafe extern "C" fn dec_create(user: *mut c_void, codec: c_int, sink: *mut LkDecoderSink, out: *mut *mut c_void) -> c_int {
        let host = &*(user as *const TestHost);
        assert_eq!(codec, LK_VIDEO_CODEC_H264);
        host.stats.decoder_creates.fetch_add(1, Ordering::Relaxed);
        *out = Box::into_raw(Box::new(TestDecoder { host, sink })) as *mut c_void;
        0
    }

    /// Checks the access unit is one the encoder sent (NAL units compared without start
    /// codes, which the depacketizer rewrites) and returns a flat grey picture.
    unsafe extern "C" fn dec_decode(dec: *mut c_void, data: *const u8, len: usize, rtp: u32, _key: c_int) -> c_int {
        let d = &*(dec as *const TestDecoder);
        let stats = &d.host.stats;
        let n = stats.decodes.fetch_add(1, Ordering::Relaxed) + 1;
        if n == stats.fail_decode_at.load(Ordering::Relaxed) {
            return -1;
        }
        let got = nal_units(std::slice::from_raw_parts(data, len));
        if d.host.clip.iter().any(|(au, _)| nal_units(au) == got) {
            stats.decode_matches.fetch_add(1, Ordering::Relaxed);
        } else {
            stats.decode_mismatches.fetch_add(1, Ordering::Relaxed);
        }
        let (w, h) = (320u32, 240u32);
        let y = vec![DECODED_LUMA; (w * h) as usize];
        let uv = vec![128u8; (w / 2 * h / 2) as usize];
        let planes = LkI420Planes {
            struct_size: std::mem::size_of::<LkI420Planes>() as u32,
            width: w,
            height: h,
            y: y.as_ptr(),
            u: uv.as_ptr(),
            v: uv.as_ptr(),
            stride_y: w,
            stride_u: w / 2,
            stride_v: w / 2,
        };
        assert_eq!(lk_decoder_deliver(d.sink, &planes, rtp), 0);
        0
    }

    unsafe extern "C" fn dec_destroy(dec: *mut c_void) {
        let d = Box::from_raw(dec as *mut TestDecoder);
        d.host.stats.decoder_destroys.fetch_add(1, Ordering::Relaxed);
    }

    /// Frames of an IVF file (VP8).
    fn ivf_frames(data: &[u8]) -> Vec<(Vec<u8>, bool)> {
        assert_eq!(&data[..4], b"DKIF");
        let mut pos = u16::from_le_bytes([data[6], data[7]]) as usize;
        let mut out = Vec::new();
        while pos + 12 <= data.len() {
            let size = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
            let frame = data[pos + 12..pos + 12 + size].to_vec();
            let key = frame[0] & 1 == 0; // VP8 frame tag: bit 0 clear on a keyframe
            out.push((frame, key));
            pos += 12 + size;
        }
        out
    }

    /// Temporal units of an AV1 low-overhead OBU stream (each starts with a temporal
    /// delimiter); a unit with a sequence header holds the keyframe.
    fn av1_temporal_units(data: &[u8]) -> Vec<(Vec<u8>, bool)> {
        let leb128 = |pos: &mut usize| {
            let mut v = 0usize;
            for k in 0..8 {
                let b = data[*pos];
                *pos += 1;
                v |= ((b & 0x7f) as usize) << (7 * k);
                if b & 0x80 == 0 {
                    break;
                }
            }
            v
        };
        let mut out: Vec<(Vec<u8>, bool)> = Vec::new();
        let mut pos = 0;
        while pos < data.len() {
            let start = pos;
            let header = data[pos];
            let obu_type = (header >> 3) & 0xf;
            assert!(header & 0x02 != 0, "OBUs carry a size field");
            pos += 1 + ((header >> 2) & 1) as usize;
            let size = leb128(&mut pos);
            pos += size;
            if obu_type == 2 {
                out.push((Vec::new(), false));
            }
            let tu = out.last_mut().expect("stream starts with a temporal delimiter");
            tu.0.extend_from_slice(&data[start..pos]);
            tu.1 |= obu_type == 1;
        }
        out
    }

    /// NAL unit payloads of an Annex B byte stream, start codes removed.
    fn nal_units(data: &[u8]) -> Vec<&[u8]> {
        let mut starts = Vec::new();
        let mut i = 0;
        while i + 3 <= data.len() {
            if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
                starts.push(i + 3);
                i += 3;
            } else {
                i += 1;
            }
        }
        starts
            .iter()
            .enumerate()
            .map(|(k, &s)| {
                let mut e = starts.get(k + 1).map_or(data.len(), |&n| n - 3);
                while e > s && data[e - 1] == 0 {
                    e -= 1; // the zero of a 4-byte start code (or trailing zeros)
                }
                &data[s..e]
            })
            .collect()
    }

    /// Access units of an Annex B stream with one slice per picture: each ends at a slice NAL.
    fn h264_access_units(data: &[u8]) -> Vec<(Vec<u8>, bool)> {
        let mut out = Vec::new();
        let mut au = Vec::new();
        let mut key = false;
        for nal in nal_units(data) {
            au.extend_from_slice(&[0, 0, 0, 1]);
            au.extend_from_slice(nal);
            match nal[0] & 0x1f {
                5 => key = true,
                1 => {}
                _ => continue,
            }
            out.push((std::mem::take(&mut au), key));
            key = false;
        }
        out
    }

    fn leak_host(clip: Vec<(Vec<u8>, bool)>, deliver_async: bool) -> &'static TestHost {
        Box::leak(Box::new(TestHost { stats: HostStats::default(), clip, deliver_async }))
    }

    fn encoder_callbacks(host: &'static TestHost, native: bool) -> LkVideoEncoderCallbacks {
        LkVideoEncoderCallbacks {
            struct_size: std::mem::size_of::<LkVideoEncoderCallbacks>() as u32,
            user: host as *const TestHost as *mut c_void,
            create: Some(enc_create),
            encode: Some(enc_encode),
            set_rates: Some(enc_set_rates),
            destroy: Some(enc_destroy),
            native_to_i420: native.then_some(enc_native_to_i420 as _),
            release_native: native.then_some(enc_release_native as _),
        }
    }

    fn encoder_info(native: bool, name: &CStr) -> LkEncoderInfo {
        LkEncoderInfo {
            struct_size: std::mem::size_of::<LkEncoderInfo>() as u32,
            is_hardware_accelerated: 1,
            supports_native_handle: native as c_int,
            requested_resolution_alignment: 2,
            implementation_name: name.as_ptr(),
        }
    }

    fn boxed_frame(luma: u8) -> *mut c_void {
        Box::into_raw(Box::new(luma)) as *mut c_void
    }

    /// A native frame wraps the host handle: libwebrtc's ToI420 goes through native_to_i420,
    /// and the last reference calls release_native exactly once. No server needed.
    #[test]
    fn native_buffer_converts_and_releases_through_the_host() {
        let _lock = HOST_CODEC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_all_host_codecs();
        let host = leak_host(Vec::new(), false);
        let name = CString::new("test-native").unwrap();
        unsafe {
            assert_eq!(code(lk_register_video_encoder(LK_VIDEO_CODEC_H264, &encoder_callbacks(host, true), &encoder_info(true, &name))), 0);
            assert!(NativeBuffer::from_host_frame(LK_VIDEO_CODEC_AV1, boxed_frame(1), 8, 4).is_none(), "no AV1 host encoder");
            let frame = boxed_frame(77);
            let buffer = NativeBuffer::from_host_frame(LK_VIDEO_CODEC_H264, frame, 8, 4).expect("native buffer");
            assert_eq!(buffer.buffer_type(), livekit::webrtc::video_frame::VideoBufferType::Native);
            assert_eq!((buffer.width(), buffer.height()), (8, 4));
            let i420 = buffer.to_i420();
            let (y, u, _) = i420.data();
            assert_eq!((y[0], y[(3 * i420.strides().0 + 7) as usize], u[0]), (77, 77, 128));
            assert_eq!(host.stats.to_i420.load(Ordering::Relaxed), 1);
            assert_eq!(host.stats.released.load(Ordering::Relaxed), 0);
            drop(buffer);
            assert_eq!(host.stats.released.load(Ordering::Relaxed), 1);
        }
        // The frame passed for AV1 above was refused and stays ours (leaked here on purpose).
        reset_all_host_codecs();
    }

    /// H.264 is offered only when the host provides it, with the fmtp hardware encoders
    /// accept (Constrained Baseline 3.1, packetization-mode=1). libwebrtc's own H.264 is
    /// switched off first, as in the shipped rtc_use_h264=false build. No server needed.
    #[test]
    fn h264_is_negotiable_only_with_a_host_codec() {
        use livekit::webrtc::peer_connection_factory::PeerConnectionFactory;
        use livekit::webrtc::MediaType;
        let _lock = HOST_CODEC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_all_host_codecs();
        unsafe { hvc::lkw_disable_builtin_h264() };
        let h264_fmtps = |send: bool| {
            let pcf = PeerConnectionFactory::default();
            let caps = if send {
                pcf.get_rtp_sender_capabilities(MediaType::Video)
            } else {
                pcf.get_rtp_receiver_capabilities(MediaType::Video)
            };
            caps.codecs
                .into_iter()
                .filter(|c| c.mime_type.eq_ignore_ascii_case("video/H264"))
                .map(|c| c.sdp_fmtp_line.unwrap_or_default())
                .collect::<Vec<_>>()
        };
        assert_eq!(h264_fmtps(true), Vec::<String>::new(), "no host codec: no H.264 to send");
        assert_eq!(h264_fmtps(false), Vec::<String>::new(), "no host codec: no H.264 to receive");

        let host = leak_host(Vec::new(), false);
        let name = CString::new("test-h264").unwrap();
        let dec = LkVideoDecoderCallbacks {
            struct_size: std::mem::size_of::<LkVideoDecoderCallbacks>() as u32,
            user: host as *const TestHost as *mut c_void,
            create: Some(dec_create),
            decode: Some(dec_decode),
            destroy: Some(dec_destroy),
        };
        unsafe {
            assert_eq!(code(lk_register_video_encoder(LK_VIDEO_CODEC_H264, &encoder_callbacks(host, false), &encoder_info(false, &name))), 0);
            assert_eq!(code(lk_register_video_decoder(LK_VIDEO_CODEC_H264, &dec)), 0);
        }
        let send = h264_fmtps(true);
        println!("H.264 send fmtp: {send:?}");
        assert_eq!(send.len(), 1, "one H.264 send format");
        for param in ["profile-level-id=42e01f", "packetization-mode=1", "level-asymmetry-allowed=1"] {
            assert!(send[0].contains(param), "send fmtp {:?} lacks {param}", send[0]);
        }
        let recv = h264_fmtps(false);
        println!("H.264 receive fmtp: {recv:?}");
        assert!(recv.iter().any(|f| f.contains("profile-level-id=42e01f") && f.contains("packetization-mode=1")));
        reset_all_host_codecs();
    }

    struct HostReceived {
        vp8_frames: AtomicU32,
        vp8_luma: AtomicU32,
        av1_frames: AtomicU32,
        av1_luma: AtomicU32,
        h264_frames: AtomicU32,
        h264_luma: AtomicU32,
        width: AtomicU32,
    }

    extern "C" fn on_host_video(user: *mut c_void, _p: *const c_char, track: *const c_char, frame: *const LkVideoFrameI420) {
        let r = unsafe { &*(user as *const HostReceived) };
        let f = unsafe { &*frame };
        let track = unsafe { CStr::from_ptr(track) }.to_str().unwrap_or("");
        let y = unsafe { *f.y.add((f.height / 2 * f.stride_y + f.width / 2) as usize) } as u32;
        r.width.store(f.width, Ordering::Relaxed);
        match track {
            "host-vp8" => {
                r.vp8_luma.store(y, Ordering::Relaxed);
                r.vp8_frames.fetch_add(1, Ordering::Relaxed);
            }
            "host-av1" => {
                r.av1_luma.store(y, Ordering::Relaxed);
                r.av1_frames.fetch_add(1, Ordering::Relaxed);
            }
            "host-h264" => {
                r.h264_luma.store(y, Ordering::Relaxed);
                r.h264_frames.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
    }

    fn wait_for(secs: u64, mut pred: impl FnMut() -> bool, mut tick: impl FnMut()) -> bool {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            tick();
            std::thread::sleep(Duration::from_millis(33));
        }
        pred()
    }

    /// Path B end to end against a LiveKit server. The publisher captures green frames;
    /// what arrives proves whose codec ran:
    /// - VP8: a host encoder replays a real VP8 clip of red frames (made with libvpx, see
    ///   tests/fixtures/README.md); libwebrtc's own VP8 decoder on the subscriber decodes
    ///   it, so red arriving means our bitstream was packetized, sent and decoded.
    /// - AV1: the same with a real libaom clip of white frames, sent with the L1T1
    ///   dependency descriptor the host encoder wrapper writes.
    /// - H.264: with libwebrtc's built-in H.264 switched off (as in the shipped
    ///   rtc_use_h264=false build), a host encoder replays a real Constrained Baseline clip
    ///   and a host decoder checks each access unit against it and returns flat grey
    ///   (luma 99) pictures, which reach the ordinary video callback.
    /// One failed decode makes the subscriber ask for a keyframe (PLI through the SFU),
    /// which must reach the host encoder as keyframe_requested.
    /// Needs LK_TEST_SERVER_URL, LK_TEST_API_KEY and LK_TEST_API_SECRET.
    /// Run it in its own process (`cargo test e2e_host_codecs`): the WebRTC factory keeps the
    /// codec list it had when the process first connected, so after another end-to-end test
    /// it does not offer the host H.264 codec.
    #[test]
    fn e2e_host_codecs() {
        let _lock = HOST_CODEC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_all_host_codecs();
        let Some((url, key, secret)) = server() else {
            eprintln!("e2e_host_codecs skipped: set LK_TEST_SERVER_URL, LK_TEST_API_KEY, LK_TEST_API_SECRET");
            return;
        };
        unsafe { hvc::lkw_disable_builtin_h264() };

        let vp8 = leak_host(ivf_frames(include_bytes!("../tests/fixtures/red_320x240_vp8.ivf")), false);
        let av1 = leak_host(av1_temporal_units(include_bytes!("../tests/fixtures/white_320x240_av1.obu")), false);
        let h264 = leak_host(h264_access_units(include_bytes!("../tests/fixtures/blue_320x240_cb.h264")), true);
        assert_eq!(vp8.clip.len(), 60);
        assert_eq!(h264.clip.len(), 60);
        assert_eq!(av1.clip.len(), 60);
        assert!(av1.clip[0].1 && !av1.clip[1].1);
        assert!(vp8.clip[0].1 && h264.clip[0].1 && h264.clip[30].1);
        h264.stats.fail_decode_at.store(45, Ordering::Relaxed);

        let vp8_name = CString::new("test-vp8-clip").unwrap();
        let h264_name = CString::new("test-h264-clip").unwrap();
        let av1_name = CString::new("test-av1-clip").unwrap();
        let dec = LkVideoDecoderCallbacks {
            struct_size: std::mem::size_of::<LkVideoDecoderCallbacks>() as u32,
            user: h264 as *const TestHost as *mut c_void,
            create: Some(dec_create),
            decode: Some(dec_decode),
            destroy: Some(dec_destroy),
        };
        unsafe {
            assert_eq!(code(lk_register_video_encoder(LK_VIDEO_CODEC_VP8, &encoder_callbacks(vp8, false), &encoder_info(false, &vp8_name))), 0);
            assert_eq!(code(lk_register_video_encoder(LK_VIDEO_CODEC_H264, &encoder_callbacks(h264, true), &encoder_info(true, &h264_name))), 0);
            assert_eq!(code(lk_register_video_encoder(LK_VIDEO_CODEC_AV1, &encoder_callbacks(av1, false), &encoder_info(false, &av1_name))), 0);
            assert_eq!(code(lk_register_video_decoder(LK_VIDEO_CODEC_H264, &dec)), 0);
        }

        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let room = format!("ffi-host-{}-{}", std::process::id(), nanos);
        let url_c = CString::new(url.as_str()).unwrap();
        let received = Box::new(HostReceived {
            vp8_frames: AtomicU32::new(0),
            vp8_luma: AtomicU32::new(0),
            av1_frames: AtomicU32::new(0),
            av1_luma: AtomicU32::new(0),
            h264_frames: AtomicU32::new(0),
            h264_luma: AtomicU32::new(0),
            width: AtomicU32::new(0),
        });
        let sub = lk_client_create();
        let publ = lk_client_create();
        let (w, h) = (320u32, 240u32);
        let green = solid_bgra(w, h, [0, 255, 0, 255]);
        let t0 = Instant::now();
        unsafe {
            assert_eq!(code(lk_client_set_video_callback(sub, Some(on_host_video), &*received as *const HostReceived as *mut c_void)), 0);
            let t = token(&key, &secret, &room, "host-sub");
            assert_eq!(code(lk_connect_with_role(sub, url_c.as_ptr(), t.as_ptr(), LkRole::Subscriber)), 0);
            let t = token(&key, &secret, &room, "host-pub");
            assert_eq!(code(lk_connect_with_role(publ, url_c.as_ptr(), t.as_ptr(), LkRole::Publisher)), 0);
            assert_eq!(
                code(lk_register_video_encoder(LK_VIDEO_CODEC_VP8, &encoder_callbacks(vp8, false), &encoder_info(false, &vp8_name))),
                VIDEO_ERR_TOO_LATE
            );

            let cfg = |name: &CString, codec, simulcast| LkVideoTrackConfig {
                struct_size: std::mem::size_of::<LkVideoTrackConfig>() as u32,
                track_name: name.as_ptr(),
                width: w,
                height: h,
                max_fps: 30.0,
                max_bitrate_bps: 0,
                codec,
                simulcast,
                source: LK_VIDEO_SOURCE_CAMERA,
            };
            let capture = |track| {
                let ts = t0.elapsed().as_micros() as i64;
                assert_eq!(code(lk_video_track_capture_bgra(track, green.as_ptr(), w * 4, w, h, ts)), 0);
            };
            let stats_of = |track| {
                let mut s = LkVideoStats { struct_size: std::mem::size_of::<LkVideoStats>() as u32, ..Default::default() };
                assert_eq!(code(lk_get_video_stats(track, &mut s)), 0);
                s
            };

            // --- VP8 through the host encoder, decoded by libwebrtc ---
            let vp8_track_name = CString::new("host-vp8").unwrap();
            let mut vp8_track: *mut LkVideoTrackHandle = ptr::null_mut();
            assert_eq!(code(lk_video_track_create(publ, &cfg(&vp8_track_name, LK_VIDEO_CODEC_VP8, 1), &mut vp8_track)), VIDEO_ERR_INVALID);
            assert_eq!(code(lk_video_track_create(publ, &cfg(&vp8_track_name, LK_VIDEO_CODEC_VP8, 0), &mut vp8_track)), 0);
            let mut boxed = boxed_frame(1);
            assert_eq!(code(lk_video_track_capture_native(vp8_track, boxed, w, h, 0)), VIDEO_ERR_CODEC, "VP8 host encoder has no native callbacks");
            drop(Box::from_raw(boxed as *mut u8));
            assert!(
                wait_for(20, || received.vp8_frames.load(Ordering::Relaxed) >= 30, || capture(vp8_track)),
                "VP8: only {} frames arrived",
                received.vp8_frames.load(Ordering::Relaxed)
            );
            let luma = received.vp8_luma.load(Ordering::Relaxed);
            assert!(luma.abs_diff(81) <= 6, "VP8: centre luma {luma}, expected the clip's red (81), not the captured green");
            assert!(wait_for(10, || stats_of(vp8_track).encoder_stats_valid == 1, || capture(vp8_track)));
            let s = stats_of(vp8_track);
            println!("host VP8: {s:?}");
            assert_eq!(s.codec, LK_VIDEO_CODEC_VP8);
            assert!(s.frames_encoded > 0);
            let st = &vp8.stats;
            assert!(st.creates.load(Ordering::Relaxed) >= 1 && st.created_width.load(Ordering::Relaxed) == w);
            assert!(st.encodes.load(Ordering::Relaxed) >= 30);
            assert!(st.keyframe_requests.load(Ordering::Relaxed) >= 1);
            assert!(st.rate_updates.load(Ordering::Relaxed) >= 1 && st.last_bitrate.load(Ordering::Relaxed) > 0);
            assert_eq!(code(lk_video_track_destroy(vp8_track)), 0);

            // --- AV1 through the host encoder (L1T1 dependency descriptor), decoded by libwebrtc ---
            let av1_track_name = CString::new("host-av1").unwrap();
            let mut av1_track: *mut LkVideoTrackHandle = ptr::null_mut();
            assert_eq!(code(lk_video_track_create(publ, &cfg(&av1_track_name, LK_VIDEO_CODEC_AV1, 0), &mut av1_track)), 0);
            assert!(
                wait_for(20, || received.av1_frames.load(Ordering::Relaxed) >= 30, || capture(av1_track)),
                "AV1: only {} frames arrived",
                received.av1_frames.load(Ordering::Relaxed)
            );
            let luma = received.av1_luma.load(Ordering::Relaxed);
            assert!(luma.abs_diff(235) <= 6, "AV1: centre luma {luma}, expected the clip's white (235), not the captured green");
            assert!(wait_for(10, || stats_of(av1_track).encoder_stats_valid == 1, || capture(av1_track)));
            let s = stats_of(av1_track);
            println!("host AV1: {s:?}");
            assert_eq!(s.codec, LK_VIDEO_CODEC_AV1);
            assert!(av1.stats.encodes.load(Ordering::Relaxed) >= 30 && av1.stats.keyframe_requests.load(Ordering::Relaxed) >= 1);
            assert_eq!(code(lk_video_track_destroy(av1_track)), 0);

            // --- H.264 through host encoder and host decoder ---
            let h264_track_name = CString::new("host-h264").unwrap();
            let mut h264_track: *mut LkVideoTrackHandle = ptr::null_mut();
            assert_eq!(code(lk_video_track_create(publ, &cfg(&h264_track_name, LK_VIDEO_CODEC_H264, 0), &mut h264_track)), 0);
            assert!(
                wait_for(20, || received.h264_frames.load(Ordering::Relaxed) >= 30, || capture(h264_track)),
                "H.264: only {} frames arrived (decodes {})",
                received.h264_frames.load(Ordering::Relaxed),
                h264.stats.decodes.load(Ordering::Relaxed)
            );
            assert_eq!(received.h264_luma.load(Ordering::Relaxed), DECODED_LUMA as u32);
            let st = &h264.stats;
            assert!(st.decoder_creates.load(Ordering::Relaxed) >= 1);
            assert!(st.decode_matches.load(Ordering::Relaxed) >= 30);
            assert_eq!(st.decode_mismatches.load(Ordering::Relaxed), 0, "an access unit changed in transit");
            // The failed decode (number 45) must come back as a keyframe request.
            let requests_before = st.keyframe_requests.load(Ordering::Relaxed);
            assert!(
                wait_for(15, || st.decodes.load(Ordering::Relaxed) > 45 && st.keyframe_requests.load(Ordering::Relaxed) > requests_before, || capture(h264_track)),
                "no keyframe request after the failed decode (requests {})",
                st.keyframe_requests.load(Ordering::Relaxed)
            );
            assert!(wait_for(10, || stats_of(h264_track).encoder_stats_valid == 1, || capture(h264_track)));
            let s = stats_of(h264_track);
            println!("host H.264: {s:?}");
            assert_eq!(s.codec, LK_VIDEO_CODEC_H264);

            // Native frames reach the host encoder as handles and are all released.
            boxed = boxed_frame(5);
            assert_eq!(code(lk_video_track_capture_native(h264_track, boxed, w, h + 2, 0)), VIDEO_ERR_INVALID);
            drop(Box::from_raw(boxed as *mut u8));
            let frames_before = received.h264_frames.load(Ordering::Relaxed);
            let mut accepted = 0u32;
            assert!(wait_for(
                10,
                || st.native_encodes.load(Ordering::Relaxed) >= 10,
                || {
                    assert_eq!(code(lk_video_track_capture_native(h264_track, boxed_frame(5), w, h, t0.elapsed().as_micros() as i64)), 0);
                    accepted += 1;
                }
            ));
            assert!(wait_for(5, || received.h264_frames.load(Ordering::Relaxed) >= frames_before + 5, || {}), "native frames were not delivered");

            assert_eq!(code(lk_video_track_destroy(h264_track)), 0);
            assert_eq!(code(lk_disconnect(publ)), 0);
            assert_eq!(code(lk_disconnect(sub)), 0);
            println!(
                "host H.264 encoder: creates {} encodes {} native {} keyframe requests {} delivered {} (inactive {}), rates {} last {} bps; \
                 decoder: decodes {} matched {}; native accepted {} released {} to_i420 {}",
                st.creates.load(Ordering::Relaxed),
                st.encodes.load(Ordering::Relaxed),
                st.native_encodes.load(Ordering::Relaxed),
                st.keyframe_requests.load(Ordering::Relaxed),
                st.delivered.load(Ordering::Relaxed),
                st.delivered_inactive.load(Ordering::Relaxed),
                st.rate_updates.load(Ordering::Relaxed),
                st.last_bitrate.load(Ordering::Relaxed),
                st.decodes.load(Ordering::Relaxed),
                st.decode_matches.load(Ordering::Relaxed),
                accepted,
                st.released.load(Ordering::Relaxed),
                st.to_i420.load(Ordering::Relaxed),
            );
            assert_eq!(st.released.load(Ordering::Relaxed), accepted, "every accepted native frame is released once");
        }
        lk_client_destroy(publ);
        lk_client_destroy(sub);
        // Encoders and decoders are destroyed when the peer connections close.
        for (name, st) in [("VP8", &vp8.stats), ("AV1", &av1.stats), ("H.264", &h264.stats)] {
            assert!(
                wait_for(5, || st.destroys.load(Ordering::Relaxed) == st.creates.load(Ordering::Relaxed), || {}),
                "{name}: {} encoders created, {} destroyed",
                st.creates.load(Ordering::Relaxed),
                st.destroys.load(Ordering::Relaxed)
            );
        }
        let st = &h264.stats;
        assert_eq!(st.decoder_destroys.load(Ordering::Relaxed), st.decoder_creates.load(Ordering::Relaxed));
        drop(received);
        reset_all_host_codecs();
    }
}
