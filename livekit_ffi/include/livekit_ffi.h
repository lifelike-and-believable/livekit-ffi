#pragma once
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// ═══════════════════════════════════════════════════════════════════════════
// ABI Version
// ═══════════════════════════════════════════════════════════════════════════

/**
 * ABI version of this header, packed as (major << 16) | minor.
 * - major changes when an existing function, struct layout or enum value changes
 *   incompatibly; minor changes when declarations are only added.
 * - A host built against this header can use a DLL when
 *   (dll >> 16) == LK_ABI_VERSION_MAJOR and (dll & 0xFFFF) >= LK_ABI_VERSION_MINOR,
 *   where dll = lk_get_abi_version(). Refuse any other DLL.
 * - DLLs older than livekit_ffi 0.5.0 do not export lk_get_abi_version at all.
 */
#define LK_ABI_VERSION_MAJOR 1
#define LK_ABI_VERSION_MINOR 1
#define LK_ABI_VERSION ((LK_ABI_VERSION_MAJOR << 16) | LK_ABI_VERSION_MINOR)

/**
 * ABI version of the loaded library, packed like LK_ABI_VERSION.
 */
uint32_t lk_get_abi_version(void);

// ═══════════════════════════════════════════════════════════════════════════
// Core Types
// ═══════════════════════════════════════════════════════════════════════════

/**
 * Result type for FFI functions.
 * - code: 0 = success; non-zero = error
 * - message: allocated error string (caller must free via lk_free_str), or NULL
 *
 * Error code ranges:
 * - 1xx: Connection/Token errors
 * - 2xx: Data send errors
 *     202 reliable payload larger than 15 KiB
 *     203 send failed; outcome unknown (may have been delivered)
 *     204 not sent: the connection is reconnecting (returned at once, see lk_send_data_ex)
 *     205 send did not finish within the send timeout (lk_set_send_timeout_ms);
 *         outcome unknown (may have been delivered)
 *     206 called from an FFI callback thread (queue the send to your own thread)
 * - 3xx: Audio publish errors
 * - 4xx: Lifecycle errors
 * - 5xx: Internal errors
 * - 6xx: Video errors (see "Video" below)
 */
typedef struct { int32_t code; const char* message; } LkResult;

/**
 * Free a string allocated by the FFI layer.
 * Safe to call with NULL.
 */
void lk_free_str(char* p);

/**
 * Opaque client handle.
 */
typedef struct LkClientHandle LkClientHandle;

/**
 * Opaque audio track handle for publisher-created tracks.
 */
typedef struct LkAudioTrackHandle LkAudioTrackHandle;

/**
 * Data channel reliability mode.
 */
typedef enum { LkReliable = 0, LkLossy = 1 } LkReliability;

/**
 * Client role for connection.
 */
typedef enum {
  LkRoleAuto = 0,
  LkRolePublisher = 1,
  LkRoleSubscriber = 2,
  LkRoleBoth = 3
} LkRole;

/**
 * Connection state enum for lifecycle tracking.
 */
typedef enum {
  LkConnConnecting = 0,
  LkConnConnected = 1,
  LkConnReconnecting = 2,
  LkConnDisconnected = 3,
  LkConnFailed = 4
} LkConnectionState;

/**
 * Remote participant presence change (lk_set_participant_callback).
 */
typedef enum {
  LkParticipantJoined = 0,
  LkParticipantLeft = 1
} LkParticipantEvent;

/**
 * Log level for diagnostics.
 */
typedef enum {
  LkLogError = 0,
  LkLogWarn = 1,
  LkLogInfo = 2,
  LkLogDebug = 3,
  LkLogTrace = 4
} LkLogLevel;

// ═══════════════════════════════════════════════════════════════════════════
// Callbacks
// ═══════════════════════════════════════════════════════════════════════════

/**
 * Data callback (original, no label/reliability info).
 * If both data callbacks are set, only the extended one is called; no packet reaches both.
 * NOTE: Callbacks may be invoked on background threads. Never block internally.
 */
typedef void (*LkDataCallback)(void* user, const uint8_t* bytes, size_t len);

/**
 * Extended data callback with label and reliability.
 * - label: the sender's label (topic); "" if the sender gave none. Never NULL.
 * - reliability: the channel the packet actually arrived on. LkLossy only for packets
 *   sent unreliably (see lk_set_lossy_unreliable); everything else is LkReliable.
 * Delivered the same way after lk_connect* and lk_connect*_async.
 * NOTE: Callbacks may be invoked on background threads. Never block internally.
 */
typedef void (*LkDataCallbackEx)(void* user, const char* label, LkReliability reliability, const uint8_t* bytes, size_t len);

/**
 * Audio callback (PCM i16 interleaved).
 * NOTE: Callbacks may be invoked on background threads. Never block internally.
 */
typedef void (*LkAudioCallback)(void* user, const int16_t* pcm_interleaved, size_t frames_per_channel, int32_t channels, int32_t sample_rate);

/**
 * Extended audio callback with per-subject identification.
 * Provides participant name and track name for each audio frame.
 * - participant_name: name of the participant (never NULL)
 * - track_name: name of the audio track (never NULL)
 * NOTE: Callbacks may be invoked on background threads. Never block internally.
 */
typedef void (*LkAudioCallbackEx)(void* user, const int16_t* pcm_interleaved, size_t frames_per_channel, int32_t channels, int32_t sample_rate, const char* participant_name, const char* track_name);

/**
 * Audio format change notification callback.
 * Called when the incoming audio format changes.
 * NOTE: Callbacks may be invoked on background threads. Never block internally.
 */
typedef void (*LkAudioFormatChangeCallback)(void* user, int32_t sample_rate, int32_t channels);

/**
 * Connection state change callback.
 * - state: new connection state
 * - reason_code: error/disconnect reason (0 if normal)
 * - message: optional human-readable message (may be NULL)
 * NOTE: Callbacks may be invoked on background threads. Never block internally.
 */
typedef void (*LkConnectionCallback)(void* user, LkConnectionState state, int32_t reason_code, const char* message);

/**
 * Remote participant joined / left callback.
 * - identity: participant identity (never NULL)
 * - name: participant display name; may be "" (never NULL)
 * Both strings are valid only for the duration of the call; copy them if needed.
 * Only remote participants are reported, never the local one. Participants already in
 * the room when the connection is established are each reported as LkParticipantJoined
 * right after LkConnConnected. Each identity alternates strictly Joined / Left.
 * During a full reconnect the SDK drops and re-adds every remote participant, so each
 * one is reported Left and then Joined again.
 * NOTE: Callbacks may be invoked on background threads. Never block internally.
 */
typedef void (*LkParticipantCallback)(void* user, LkParticipantEvent event, const char* identity, const char* name);

// ═══════════════════════════════════════════════════════════════════════════
// Diagnostic Structures
// ═══════════════════════════════════════════════════════════════════════════

/**
 * Audio statistics for diagnostics.
 */
typedef struct {
  int32_t sample_rate;
  int32_t channels;
  int32_t ring_capacity_frames;
  int32_t ring_queued_frames;
  int32_t underruns;
  int32_t overruns;
} LkAudioStats;

/**
 * Data channel statistics for diagnostics.
 */
typedef struct {
  int64_t reliable_sent_bytes;
  int64_t reliable_dropped;
  int64_t lossy_sent_bytes;
  int64_t lossy_dropped;
} LkDataStats;

// ═══════════════════════════════════════════════════════════════════════════
// Client Lifecycle
// ═══════════════════════════════════════════════════════════════════════════

/**
 * Create a new client handle.
 */
LkClientHandle* lk_client_create(void);

/**
 * Destroy a client handle and free resources.
 * After this call returns, no callbacks will fire.
 */
void lk_client_destroy(LkClientHandle*);

/**
 * Set data callback (original).
 */
LkResult lk_client_set_data_callback(LkClientHandle*, LkDataCallback cb, void* user);

/**
 * Set extended data callback (with label and reliability).
 */
LkResult lk_client_set_data_callback_ex(LkClientHandle*, LkDataCallbackEx cb, void* user);

/**
 * Set audio callback.
 */
LkResult lk_client_set_audio_callback(LkClientHandle*, LkAudioCallback cb, void* user);

/**
 * Set extended audio callback with per-subject identification.
 * Provides participant and track names for each audio frame.
 * Overrides any previously set standard audio callback.
 */
LkResult lk_client_set_audio_callback_ex(LkClientHandle*, LkAudioCallbackEx cb, void* user);

/**
 * Set audio format change callback.
 * Called when incoming audio format changes.
 */
LkResult lk_set_audio_format_change_callback(LkClientHandle*, LkAudioFormatChangeCallback cb, void* user);

/**
 * Set connection state callback.
 */
LkResult lk_set_connection_callback(LkClientHandle*, LkConnectionCallback cb, void* user);

/**
 * Set remote participant joined/left callback.
 * Set it before connecting: participants already in the room are announced once,
 * immediately after the connection is established.
 */
LkResult lk_set_participant_callback(LkClientHandle*, LkParticipantCallback cb, void* user);

/**
 * Connect to LiveKit room (defaults to LkRoleBoth).
 */
LkResult lk_connect(LkClientHandle*, const char* url, const char* token);

/**
 * Connect to LiveKit room with specified role.
 */
LkResult lk_connect_with_role(LkClientHandle*, const char* url, const char* token, LkRole role);

/**
 * Asynchronously connect to LiveKit room (defaults to LkRoleBoth).
 * Returns immediately; connection result will be delivered via lk_set_connection_callback.
 */
LkResult lk_connect_async(LkClientHandle*, const char* url, const char* token);

/**
 * Asynchronously connect to LiveKit room with specified role.
 * Returns immediately; connection result will be delivered via lk_set_connection_callback.
 */
LkResult lk_connect_with_role_async(LkClientHandle*, const char* url, const char* token, LkRole role);

/**
 * Disconnect from LiveKit room.
 * Blocks until disconnect is complete and callbacks are quiesced. If a room was
 * connected, the connection callback receives LkConnDisconnected (message
 * "ClientInitiated") on the calling thread before this returns; no callback fires after.
 * Must not be called from inside an FFI callback (returns code 403).
 */
LkResult lk_disconnect(LkClientHandle*);

/**
 * Check if client is connected and ready.
 * Returns 1 if ready, 0 otherwise.
 */
int32_t lk_client_is_ready(LkClientHandle*);

// ═══════════════════════════════════════════════════════════════════════════
// Audio Configuration
// ═══════════════════════════════════════════════════════════════════════════

/**
 * Configure audio publish options.
 * - bitrate_bps: maximum Opus bitrate in bits per second (e.g., 24000-48000); 0 or less
 *   uses the SDK default
 * - enable_dtx: 1 to enable Discontinuous Transmission, 0 to disable
 * - stereo: has no effect. The SDK does not negotiate stereo Opus, so a track published
 *   with two channels is mixed to mono by the encoder.
 *
 * Applies to audio tracks created after the call; without it a track uses the SDK defaults
 * (48 kbps, DTX on).
 */
LkResult lk_set_audio_publish_options(LkClientHandle*, int32_t bitrate_bps, int32_t enable_dtx, int32_t stereo);

/**
 * Set desired audio output format for subscribed audio.
 * The FFI layer will resample/downmix incoming audio to this format.
 * - sample_rate: desired sample rate (e.g., 48000)
 * - channels: desired channel count (1 or 2)
 *
 * Call before connecting or subscribing to audio.
 */
LkResult lk_set_audio_output_format(LkClientHandle*, int32_t sample_rate, int32_t channels);

// ═══════════════════════════════════════════════════════════════════════════
// Audio Publishing
// ═══════════════════════════════════════════════════════════════════════════

/**
 * Publish PCM i16 audio frame.
 * - pcm_interleaved: interleaved i16 samples
 * - frames_per_channel: number of frames per channel
 * - channels: channel count
 * - sample_rate: sample rate in Hz
 */
LkResult lk_publish_audio_pcm_i16(
  LkClientHandle*,
  const int16_t* pcm_interleaved,
  size_t frames_per_channel,
  int32_t channels,
  int32_t sample_rate);

/**
 * Audio track configuration for dedicated publisher tracks.
 * - track_name: optional track label (NULL uses default)
 * - sample_rate / channels: format for the track
 * - buffer_ms: desired ring buffer depth in milliseconds (0 = default)
 */
typedef struct {
  const char* track_name;
  int32_t sample_rate;
  int32_t channels;
  int32_t buffer_ms;
} LkAudioTrackConfig;

/**
 * Create a dedicated audio track for publishing.
 * Returns the track handle via out param on success.
 *
 * Waits until the server has accepted the track (at most about 10 seconds), so call it from a
 * thread that may block. Other calls on the client keep working meanwhile. From an FFI callback
 * it returns 403.
 */
LkResult lk_audio_track_create(
  LkClientHandle*,
  const LkAudioTrackConfig* config,
  LkAudioTrackHandle** out_track);

/**
 * Destroy a dedicated audio track handle and stop publishing it: the track is unpublished, so
 * subscribers see it end. Called from an FFI callback, the unpublish finishes after it returns.
 *
 * Safe to call with NULL (no-op).
 */
LkResult lk_audio_track_destroy(LkAudioTrackHandle*);

/**
 * Publish PCM audio to a dedicated audio track handle.
 * Format is determined by the track's configuration.
 */
LkResult lk_audio_track_publish_pcm_i16(
  LkAudioTrackHandle*,
  const int16_t* pcm_interleaved,
  size_t frames_per_channel);

// ═══════════════════════════════════════════════════════════════════════════
// Data Channel
// ═══════════════════════════════════════════════════════════════════════════

/**
 * Send data (original API). Same as lk_send_data_ex(..., ordered = 1, label = NULL).
 * Size guidance: lossy ≤ ~1300 bytes, reliable ≤ ~15 KiB.
 */
LkResult lk_send_data(
  LkClientHandle*,
  const uint8_t* bytes,
  size_t len,
  LkReliability reliability);

/**
 * Send data with extended options.
 * - ordered: has no effect; it is kept for ABI compatibility. Ordering follows from
 *   the transport (see "Data delivery contract" below).
 * - label: optional label (topic) delivered to receivers (NULL uses the default label)
 *
 * Size guidance: lossy ≤ ~1300 bytes, reliable ≤ ~15 KiB. A lossy payload over
 * ~1300 bytes is sent as reliable data instead; a reliable payload over 15 KiB
 * returns 202.
 *
 * Blocking: the call waits until the data is handed to the transport, bounded by the
 * send timeout (lk_set_send_timeout_ms, default 1000 ms, then code 205). It never
 * holds up other FFI calls on the client. While the connection is reconnecting it
 * returns 204 at once without sending; drop or queue the data and resend after
 * LkConnConnected. After 203 or 205 the data may or may not have arrived: never
 * resend the same delta, send full state instead. Must not be called from inside an
 * FFI callback (returns 206).
 */
LkResult lk_send_data_ex(
  LkClientHandle*,
  const uint8_t* bytes,
  size_t len,
  LkReliability reliability,
  int32_t ordered,
  const char* label);

/**
 * Set default labels for reliable and lossy data channels.
 * If NULL, uses built-in defaults.
 */
LkResult lk_set_default_data_labels(LkClientHandle*, const char* reliable_label, const char* lossy_label);

/**
 * Choose how LkLossy data is sent.
 * - enable = 0 (default): LkLossy data goes out like LkReliable data, as a byte stream
 *   on the reliable, ordered channel. Every receiver version gets it.
 * - enable = 1: LkLossy data is sent as unreliable, unordered data packets with no
 *   retransmission, so a lost packet is never waited for. Receivers see it with
 *   reliability LkLossy. Receivers built from livekit_ffi older than 0.4 do not
 *   deliver these packets, so enable it only when every receiver is 0.4 or newer.
 */
LkResult lk_set_lossy_unreliable(LkClientHandle*, int32_t enable);

/**
 * Bound how long lk_send_data / lk_send_data_ex may block, in milliseconds.
 * Default 1000. 0 means no bound (the pre-0.4 behaviour, under which a reconnect that
 * starts mid-send blocks the caller until it ends). On timeout the send returns 205;
 * the data may or may not have been delivered.
 * The first sends after connecting also wait for the publisher connection to come up.
 */
LkResult lk_set_send_timeout_ms(LkClientHandle*, int32_t timeout_ms);

// ───────────────────────────────────────────────────────────────────────────
// Data delivery contract
// ───────────────────────────────────────────────────────────────────────────
//
// Reliable data (LkReliable, and LkLossy unless lk_set_lossy_unreliable is on):
// - Each send is one byte stream on the publisher's reliable, ordered data channel.
// - While the session stays up, data from one sender reaches each receiver once, in
//   send order. Receivers read streams in arrival order and deliver each payload
//   whole. One exception: a stream that arrives incomplete, or does not finish within
//   2 s of opening, is dropped at the receiver, and neither side is told (the sender
//   already got 0). Payloads are never delivered truncated.
// - 0 means the data was handed to the transport, not that a receiver has it.
//   204 means it was not sent. 203 and 205 mean the outcome is unknown: it may have
//   arrived, so never resend the same delta; send full state instead.
//
// Unreliable data (LkLossy with lk_set_lossy_unreliable(client, 1)):
// - Single packets on the lossy channel: unordered, no retransmission. Any packet
//   may be lost or reordered.
//
// Reconnects. The connection callback reports LkConnReconnecting, then
// LkConnConnected when the session is back (or LkConnDisconnected if it is not).
// - Sends during LkConnReconnecting return 204 and are not sent.
// - Data in flight when the reconnect started is not reported to either side and may
//   be lost. The SDK can either resume the existing session or replace it (a full
//   reconnect); the FFI cannot tell these apart, and across a full reconnect in-flight
//   data is lost.
// - So treat every LkConnReconnecting -> LkConnConnected as a possible gap: a sender
//   whose data depends on earlier data (e.g. deltas) should send a full state after
//   LkConnConnected. A full reconnect also reports every remote participant Left and
//   then Joined (lk_set_participant_callback), the same signal as a new peer joining.
//
// ───────────────────────────────────────────────────────────────────────────

// ═══════════════════════════════════════════════════════════════════════════
// Reconnection and Token Management
// ═══════════════════════════════════════════════════════════════════════════

/**
 * Set reconnection backoff parameters.
 * - initial_ms: initial backoff in milliseconds
 * - max_ms: maximum backoff in milliseconds
 * - multiplier: backoff multiplier (e.g., 1.5)
 *
 * Call before connecting.
 */
LkResult lk_set_reconnect_backoff(LkClientHandle*, int32_t initial_ms, int32_t max_ms, float multiplier);

/**
 * Refresh JWT token at runtime (if SDK supports it).
 * If not supported, returns error; fallback is disconnect + reconnect.
 */
LkResult lk_refresh_token(LkClientHandle*, const char* token);

/**
 * Set client role dynamically (if SDK supports it).
 * - role: new role
 * - auto_subscribe: 1 to enable auto-subscribe, 0 to disable
 *
 * If not supported, returns error; fallback is disconnect + reconnect.
 */
LkResult lk_set_role(LkClientHandle*, LkRole role, int32_t auto_subscribe);

// ═══════════════════════════════════════════════════════════════════════════
// Diagnostics and Metrics
// ═══════════════════════════════════════════════════════════════════════════

/**
 * Set log level for diagnostics.
 */
LkResult lk_set_log_level(LkClientHandle*, LkLogLevel level);

/**
 * Get audio statistics.
 * Returns current audio ring buffer state and error counters.
 */
LkResult lk_get_audio_stats(LkClientHandle*, LkAudioStats* out_stats);

/**
 * Get data channel statistics.
 * Returns cumulative send/drop counters.
 */
LkResult lk_get_data_stats(LkClientHandle*, LkDataStats* out_stats);

// ═══════════════════════════════════════════════════════════════════════════
// Video
// ═══════════════════════════════════════════════════════════════════════════
//
// The host pushes raw frames; libwebrtc encodes them in software (VP8, VP9 or AV1)
// (Path A), or a host encoder registered with lk_register_video_encoder encodes them
// (Path B, see "Host codecs" below). H.264 is compiled out of the shipped libwebrtc:
// it is available only through a host encoder.
//
// Versioned structs: every struct below starts with struct_size. Set it to
// sizeof(the struct) from this header. The library rejects a smaller value (601) and
// ignores fields beyond the ones it knows, so later versions only append fields.
//
// Error codes (6xx):
//   601 invalid argument: NULL pointer, struct_size too small, zero or oversized
//       (> 16384) dimensions, negative or non-finite max_fps, unknown source kind,
//       frame size different from the track's, stride too small
//   602 codec not available: H.264 without a registered host H.264 encoder, an
//       unknown LkVideoCodec value, VP9 as a host codec, or a native frame for a
//       track whose codec has no host encoder with native callbacks
//   603 not connected
//   604 publishing the track failed
//   605 the track was closed by lk_disconnect; destroy the handle and create a new
//       track after reconnecting
//   606 called from an FFI callback thread (lk_video_track_create / _destroy)
//   607 lk_register_video_encoder / _decoder called after the first lk_connect*
//   608 lk_encoder_deliver / lk_decoder_deliver: the encoder or decoder was
//       released; the frame is dropped
//
// Reconnects: a published video track survives the SDK's own reconnects (it is
// republished automatically; frames captured meanwhile may be lost). lk_disconnect
// closes every video track: captures then return 605. lk_video_track_destroy still
// has to be called for each handle.
//
// ───────────────────────────────────────────────────────────────────────────

/**
 * Opaque video track handle for publisher-created tracks.
 */
typedef struct LkVideoTrackHandle LkVideoTrackHandle;

/**
 * Video codec. H264 needs a host encoder (lk_register_video_encoder);
 * lk_video_track_create returns 602 for it otherwise, because H.264 is compiled out of
 * this build. The value is a preference; the SFU and the subscribers can still
 * negotiate another codec (see lk_get_video_stats.codec).
 */
typedef enum {
  LkVideoCodecVP8 = 1,
  LkVideoCodecVP9 = 2,
  LkVideoCodecAV1 = 3,
  LkVideoCodecH264 = 4
} LkVideoCodec;

/**
 * What the track shows. Sent to the server as the track source, and picks the SDK's
 * default encodings when max_bitrate_bps or max_fps is 0: Camera uses LiveKit's
 * camera presets, Screen its screen-share presets (detail over frame rate).
 */
typedef enum {
  LkVideoSourceCamera = 0,
  LkVideoSourceScreen = 1
} LkVideoSourceKind;

/**
 * Why the encoder is currently reducing quality (WebRTC qualityLimitationReason).
 */
typedef enum {
  LkVideoQualityLimitationNone = 0,
  LkVideoQualityLimitationCpu = 1,
  LkVideoQualityLimitationBandwidth = 2,
  LkVideoQualityLimitationOther = 3
} LkVideoQualityLimitation;

/**
 * Video track configuration.
 * - struct_size: sizeof(LkVideoTrackConfig)
 * - track_name: track name subscribers see (NULL uses "ue-video-track"); UTF-8
 * - width, height: frame size; every captured frame must have exactly this size
 * - max_fps: encoder frame-rate cap; 0 uses the SDK default for the resolution
 * - max_bitrate_bps: encoder bitrate cap; 0 uses the SDK default for the resolution
 * - codec: preferred codec (see LkVideoCodec)
 * - simulcast: 1 publishes extra lower-resolution layers (SDK presets), 0 one layer;
 *   must be 0 when a host encoder is registered for the codec (601)
 * - source: LkVideoSourceKind (0 = camera)
 */
typedef struct {
  uint32_t struct_size;
  const char* track_name;
  uint32_t width;
  uint32_t height;
  double max_fps;
  uint64_t max_bitrate_bps;
  LkVideoCodec codec;
  int32_t simulcast;
  LkVideoSourceKind source;
} LkVideoTrackConfig;

/**
 * I420 planes for lk_video_track_capture_i420.
 * Y is width x height, U and V are ((width + 1) / 2) x ((height + 1) / 2).
 * Each plane must hold stride * rows bytes. The planes are copied before the call
 * returns.
 */
typedef struct {
  uint32_t struct_size;
  uint32_t width;
  uint32_t height;
  const uint8_t* y;
  const uint8_t* u;
  const uint8_t* v;
  uint32_t stride_y;
  uint32_t stride_u;
  uint32_t stride_v;
} LkI420Planes;

/**
 * Create a video track and publish it. Requires a connected client.
 * Blocks until the track is published (one signalling round trip). Nothing is sent on
 * the track until the first frame is captured.
 */
LkResult lk_video_track_create(
  LkClientHandle*,
  const LkVideoTrackConfig* config,
  LkVideoTrackHandle** out_track);

/**
 * Capture one I420 frame.
 * - capture_time_us: capture time in microseconds on any monotonic clock, or 0 for
 *   "now"; use one or the other for all frames of a track. Only the spacing between
 *   frames matters: libwebrtc re-bases it onto its own clock, and subscribers do not
 *   receive this value.
 *
 * Does not block on the encoder: the frame is copied and handed to a per-track
 * worker. If the previous frame is still waiting there, it is replaced and counted
 * in LkVideoStats.frames_dropped; the call still returns 0.
 */
LkResult lk_video_track_capture_i420(
  LkVideoTrackHandle*,
  const LkI420Planes* planes,
  int64_t capture_time_us);

/**
 * Capture one 32-bit frame with bytes in memory order B, G, R, A (Unreal's
 * PF_B8G8R8A8 / FColor, DXGI_FORMAT_B8G8R8A8_UNORM). Alpha is ignored.
 * data must hold stride * height bytes; stride >= width * 4.
 * Converted to I420 on the calling thread (libyuv), then handed off as in
 * lk_video_track_capture_i420.
 */
LkResult lk_video_track_capture_bgra(
  LkVideoTrackHandle*,
  const uint8_t* data,
  uint32_t stride,
  uint32_t width,
  uint32_t height,
  int64_t capture_time_us);

/**
 * Unpublish the track and free the handle. Safe to call with NULL (no-op).
 * Also required after lk_disconnect closed the track. Must not be called from inside
 * an FFI callback (returns 606 and keeps the handle).
 */
LkResult lk_video_track_destroy(LkVideoTrackHandle*);

/**
 * Publisher statistics for one video track.
 * - struct_size: set by the caller to sizeof(LkVideoStats)
 * - frames_captured: frames handed to the encoder pipeline
 * - frames_dropped: frames the FFI replaced because the previous one was still waiting
 * The remaining fields come from WebRTC's outbound-rtp statistics, refreshed about once
 * a second in the background; they are 0 while encoder_stats_valid is 0.
 * - codec: negotiated LkVideoCodec (0 if unknown)
 * - frames_encoded, key_frames_encoded, frames_sent, target_bitrate_bps: summed
 *   over simulcast layers
 * - encode_width, encode_height, encode_fps, quality_limitation: of the largest layer
 */
typedef struct {
  uint32_t struct_size;
  uint64_t frames_captured;
  uint64_t frames_dropped;
  int32_t encoder_stats_valid;
  int32_t codec;
  uint64_t frames_encoded;
  uint64_t key_frames_encoded;
  uint64_t frames_sent;
  double target_bitrate_bps;
  uint32_t encode_width;
  uint32_t encode_height;
  double encode_fps;
  int32_t quality_limitation;
} LkVideoStats;

/**
 * Get statistics for a video track. Does not block.
 */
LkResult lk_get_video_stats(LkVideoTrackHandle*, LkVideoStats* out_stats);

/**
 * A decoded remote video frame, always I420 (other formats are converted first).
 * The pointers are valid only during the callback; copy what you need.
 * - timestamp_us: the receiver's frame timestamp. It is not the sender's
 *   capture_time_us; use it only for spacing between frames of one track.
 */
typedef struct {
  uint32_t struct_size;
  uint32_t width;
  uint32_t height;
  const uint8_t* y;
  const uint8_t* u;
  const uint8_t* v;
  uint32_t stride_y;
  uint32_t stride_u;
  uint32_t stride_v;
  int64_t timestamp_us;
} LkVideoFrameI420;

/**
 * Remote video frame callback.
 * - participant: identity of the publishing participant (never NULL)
 * - track: name of the video track (never NULL)
 * Frames from each subscribed video track arrive on a background thread. If the
 * callback falls behind, older queued frames of that track are skipped.
 * NOTE: Callbacks may be invoked on background threads. Never block internally.
 */
typedef void (*LkVideoFrameCallback)(void* user, const char* participant, const char* track, const LkVideoFrameI420* frame);

/**
 * Set the remote video frame callback (NULL clears it). Every remote video track is
 * subscribed (unless connected as LkRolePublisher) and decoded either way; without a
 * callback the frames are discarded before conversion.
 */
LkResult lk_client_set_video_callback(LkClientHandle*, LkVideoFrameCallback cb, void* user);

// ═══════════════════════════════════════════════════════════════════════════
// Host codecs (Path B)  [ABI 1.1]
// ═══════════════════════════════════════════════════════════════════════════
//
// The host can provide the video encoder and decoder for VP8, AV1 and H.264 (for
// example a Media Foundation H.264 MFT, NVENC or AMF). libwebrtc then negotiates
// the codec, packetizes, paces, estimates bandwidth and answers NACK and PLI as
// usual, but calls the host to encode and decode. H.264 is available only this way.
// VP9 cannot be a host codec (602).
//
// - Register before the first lk_connect* of the process; later calls return 607.
//   A registration applies to every track and every client of the process: it
//   replaces libwebrtc's own encoder (or decoder) for that codec.
// - Formats offered: VP8; AV1 profile 0; H.264 Constrained Baseline 42e01f,
//   packetization-mode=1, level-asymmetry-allowed=1 (decoders also accept Main
//   4d001f and High 64001f). One spatial and one temporal layer (L1T1): a host
//   codec cannot be published with simulcast (601).
// - Threads: create, encode, set_rates and destroy run on libwebrtc's encoder
//   queue, one at a time per encoder; decoder callbacks on its decoder queue.
//   They must not block for long and must not call lk_* functions other than
//   lk_encoder_deliver / lk_decoder_deliver. Those two may be called from any thread,
//   inside encode / decode or later, until destroy is called: before destroy, the
//   library stops accepting deliveries (608) and waits for one in progress on another
//   thread to return.
// - Callbacks return 0 on success. A failed create stops the encoder (libwebrtc asks
//   to switch to another negotiated codec; LiveKit tracks negotiate only one). A failed
//   encode drops that frame. A failed decode makes libwebrtc request a keyframe.
//
// ───────────────────────────────────────────────────────────────────────────

/** Passed to the host's create callbacks; identifies the encoder / decoder in deliver. */
typedef struct LkEncoderSink LkEncoderSink;
typedef struct LkDecoderSink LkDecoderSink;

/**
 * Destination planes for native_to_i420: allocated by the library, written by the host.
 * Same layout as LkI420Planes with writable pointers.
 */
typedef struct {
  uint32_t struct_size;
  uint32_t width;
  uint32_t height;
  uint8_t* y;
  uint8_t* u;
  uint8_t* v;
  uint32_t stride_y;
  uint32_t stride_u;
  uint32_t stride_v;
} LkI420PlanesMut;

/**
 * What libwebrtc asks of a new encoder (filled by the library).
 * - width, height: frame size of this stream
 * - max_framerate: frame-rate cap
 * - start/min/max_bitrate_bps: initial target and limits; set_rates updates the target
 * - screen_content: 1 for a screen-share track (LkVideoSourceScreen)
 */
typedef struct {
  uint32_t struct_size;
  LkVideoCodec codec;
  uint32_t width;
  uint32_t height;
  double max_framerate;
  uint64_t start_bitrate_bps;
  uint64_t min_bitrate_bps;
  uint64_t max_bitrate_bps;
  int32_t screen_content;
} LkEncoderSettings;

/**
 * Describes one access unit given to lk_encoder_deliver.
 * - rtp_timestamp, capture_time_us: the values encode received for this frame
 *   (libwebrtc matches the output to its input by rtp_timestamp)
 * - width, height: encoded size (0 = the size from create)
 * - keyframe: 1 for a keyframe (H.264: IDR with SPS and PPS in the access unit)
 * - qp: average QP, or -1 if unknown
 */
typedef struct {
  uint32_t struct_size;
  uint32_t rtp_timestamp;
  int64_t capture_time_us;
  uint32_t width;
  uint32_t height;
  int32_t keyframe;
  int32_t qp;
} LkEncodedInfo;

/**
 * Static properties of a host encoder (copied at registration).
 * - is_hardware_accelerated: reported in stats; changes libwebrtc's CPU-overuse thresholds
 * - supports_native_handle: 1 to receive native frames (lk_video_track_capture_native)
 *   in encode instead of I420; needs native_to_i420 and release_native
 * - requested_resolution_alignment: frame sides must be a multiple of this (0 or 1 = any)
 * - implementation_name: shown in stats; UTF-8; may be NULL
 */
typedef struct {
  uint32_t struct_size;
  int32_t is_hardware_accelerated;
  int32_t supports_native_handle;
  uint32_t requested_resolution_alignment;
  const char* implementation_name;
} LkEncoderInfo;

/**
 * Host encoder callbacks (copied at registration; `user` is passed back).
 * - create: make an encoder for `settings`; store it in *out_encoder and keep `sink`
 *   for lk_encoder_deliver. Called again (after destroy) when the size or codec changes.
 * - encode: encode one frame. Exactly one of native_frame / i420 is non-NULL; both are
 *   valid only during the call (copy, or take your own reference to the native frame,
 *   if you encode asynchronously). keyframe_requested is 1 when libwebrtc needs a
 *   keyframe (start, PLI, FIR). Deliver the result now or later with lk_encoder_deliver,
 *   passing back rtp_timestamp and capture_time_us. Not delivering drops the frame.
 * - set_rates: new target bitrate (sum over the stream) and frame rate. 0 bps pauses.
 * - destroy: free the encoder. No lk_encoder_deliver for it after this returns.
 * - native_to_i420: optional; fill `dst` (sized like the native frame) from a native
 *   frame. libwebrtc calls it whenever it needs pixels: a software encoder for another
 *   negotiated codec, an encoder without native support, or a crop it cannot avoid.
 *   Any thread; must work until release_native.
 * - release_native: optional (set with native_to_i420); the library no longer
 *   references the native frame. Called exactly once per frame accepted by
 *   lk_video_track_capture_native, on any thread.
 */
typedef struct {
  uint32_t struct_size;
  void* user;
  int32_t (*create)(void* user, const LkEncoderSettings* settings, LkEncoderSink* sink, void** out_encoder);
  int32_t (*encode)(void* encoder, void* native_frame, const LkI420Planes* i420,
                    uint32_t rtp_timestamp, int64_t capture_time_us, int32_t keyframe_requested);
  void (*set_rates)(void* encoder, uint64_t bitrate_bps, double framerate_fps);
  void (*destroy)(void* encoder);
  int32_t (*native_to_i420)(void* user, void* native_frame, const LkI420PlanesMut* dst);
  void (*release_native)(void* user, void* native_frame);
} LkVideoEncoderCallbacks;

/**
 * Register (or replace) the host encoder for `codec` (VP8, AV1 or H264).
 * Errors: 601 (NULL, struct_size, missing callback, supports_native_handle without the
 * native callbacks), 602 (VP9 or unknown codec), 607 (after the first lk_connect*).
 */
LkResult lk_register_video_encoder(LkVideoCodec codec, const LkVideoEncoderCallbacks* callbacks, const LkEncoderInfo* info);

/**
 * Hand one encoded access unit to libwebrtc (copied before return). Any thread.
 * H.264: Annex B byte stream (start codes), one access unit per call.
 * VP8 / AV1: one frame (AV1: a temporal unit of OBUs, low-overhead format).
 * Returns 0, 601 (NULL, empty, struct_size) or 608 (the encoder was released).
 */
int32_t lk_encoder_deliver(LkEncoderSink* sink, const uint8_t* data, size_t len, const LkEncodedInfo* info);

/**
 * Host decoder callbacks (copied at registration; `user` is passed back).
 * - create: make a decoder for `codec`; keep `sink` for lk_decoder_deliver.
 * - decode: decode one complete access unit (H.264 Annex B). `data` is valid only
 *   during the call. Deliver the picture now or later with lk_decoder_deliver,
 *   passing back rtp_timestamp.
 * - destroy: free the decoder. No lk_decoder_deliver for it after this returns.
 * Decoded frames reach lk_client_set_video_callback like any other.
 */
typedef struct {
  uint32_t struct_size;
  void* user;
  int32_t (*create)(void* user, LkVideoCodec codec, LkDecoderSink* sink, void** out_decoder);
  int32_t (*decode)(void* decoder, const uint8_t* data, size_t len, uint32_t rtp_timestamp, int32_t keyframe);
  void (*destroy)(void* decoder);
} LkVideoDecoderCallbacks;

/**
 * Register (or replace) the host decoder for `codec` (VP8, AV1 or H264).
 * Errors as lk_register_video_encoder.
 */
LkResult lk_register_video_decoder(LkVideoCodec codec, const LkVideoDecoderCallbacks* callbacks);

/**
 * Hand one decoded I420 picture to libwebrtc (copied before return). Any thread.
 * Returns 0, 601 (NULL, struct_size, size, strides) or 608 (the decoder was released).
 */
int32_t lk_decoder_deliver(LkDecoderSink* sink, const LkI420Planes* frame, uint32_t rtp_timestamp);

/**
 * Capture a native host frame (for example a GPU texture) on a track whose codec has
 * a host encoder with native_to_i420 and release_native. The frame is not copied: the
 * library holds it until it calls release_native. width and height must equal the
 * track's. Frames replaced in the hand-off (see lk_video_track_capture_i420) are
 * released when replaced. A native frame reaches encode unchanged only if nothing has
 * to touch its pixels: rotation is always 0, and libwebrtc's resolution adaptation is
 * skipped for native frames (send them at the size you want encoded, a multiple of
 * requested_resolution_alignment); otherwise native_to_i420 is called.
 * On an error return the frame stays the caller's (release_native is not called).
 * Errors: 601 (NULL frame, size), 602 (no host encoder with native callbacks for the
 * track's codec), 605 (closed).
 */
LkResult lk_video_track_capture_native(
  LkVideoTrackHandle*,
  void* native_frame,
  uint32_t width,
  uint32_t height,
  int64_t capture_time_us);

// ═══════════════════════════════════════════════════════════════════════════
// Threading and Safety Guarantees
// ═══════════════════════════════════════════════════════════════════════════
//
// - All callbacks may be invoked on background threads.
// - Callbacks must not block or perform long-running operations.
// - Do not call lk_* functions from inside a callback. Queue the work to your own
//   thread instead (e.g. send a full sync from your game thread after a Joined).
//   lk_send_data*, lk_disconnect, lk_video_track_create and lk_video_track_destroy
//   detect this and return 206 / 403 / 606.
// - API calls are thread-safe and may be called from any thread.
// - After lk_disconnect() or lk_client_destroy() returns, no further callbacks
//   will be invoked.
// - Reentrancy: It is safe to call API functions from non-callback threads
//   while callbacks are in flight.
//
// ═══════════════════════════════════════════════════════════════════════════

#ifdef __cplusplus
}
#endif
