# LiveKit FFI API Guide

This guide documents the enhanced LiveKit FFI C API for Unreal Engine and O3DS integration.

## Table of Contents
1. [Quick Start](#quick-start)
2. [Audio Configuration](#audio-configuration)
3. [Data Channel Usage](#data-channel-usage)
   - [Participant Events](#participant-events)
4. [Video](#video)
   - [Host codecs (Path B)](#host-codecs-path-b)
5. [Connection Lifecycle](#connection-lifecycle)
6. [Diagnostics and Monitoring](#diagnostics-and-monitoring)
7. [Error Handling](#error-handling)
8. [Threading Model](#threading-model)

## Quick Start

### Basic Connection (No Changes Required)

```c
// Existing code continues to work unchanged
LkClientHandle* client = lk_client_create();

LkResult result = lk_connect(client, "wss://your-server.com", "your-token");
if (result.code != 0) {
    printf("Connection failed: %s\n", result.message);
    lk_free_str((char*)result.message);
}

// ... use client ...

lk_disconnect(client);
lk_client_destroy(client);
```

## Audio Configuration

### Configure Audio Publishing

Control encoder bitrate and DTX (Discontinuous Transmission). The `stereo` argument has no effect: the SDK does not negotiate stereo Opus, so audio is encoded as mono.

```c
LkClientHandle* client = lk_client_create();

// Set audio publish options before connecting
lk_set_audio_publish_options(client, 
    32000,  // bitrate in bps (24000-48000 typical)
    1,      // enable DTX (0=off, 1=on)
    0       // stereo: no effect
);

// Now connect and publish audio as usual
lk_connect(client, url, token);
lk_publish_audio_pcm_i16(client, pcm_data, frames, channels, sample_rate);
```

### Configure Audio Subscription Format

Request a specific output format for subscribed audio:

```c
// Set desired output format before subscribing
lk_set_audio_output_format(client, 48000, 1);  // 48kHz mono

// Set audio callback
lk_client_set_audio_callback(client, on_audio_frame, user_data);

// Audio frames will be resampled/downmixed to the requested format
```

### Audio Format Change Notifications

Get notified when the source audio format changes:

```c
void on_format_change(void* user, int32_t sample_rate, int32_t channels) {
    printf("Audio format changed: %dHz, %d channels\n", sample_rate, channels);
}

lk_set_audio_format_change_callback(client, on_format_change, user_data);
```

## Data Channel Usage

### Basic Data Sending (No Changes Required)

```c
// Existing code works unchanged
uint8_t data[] = { 0x01, 0x02, 0x03 };
lk_send_data(client, data, sizeof(data), LkReliable);
```

### Extended Data Sending with Labels

```c
// Send with custom label
uint8_t pose_data[512];
lk_send_data_ex(client, pose_data, sizeof(pose_data), 
    LkReliable,    // reliability
    1,             // ordered: no effect, kept for ABI compatibility
    "pose-update"  // custom label (or NULL for default)
);

// Size limits:
// - Lossy: payloads over 1300 bytes are sent as reliable data instead
// - Reliable: max 15 KiB (returns error 202 if exceeded)
```

### Sends Never Stall the Caller for Long

`lk_send_data` / `lk_send_data_ex` wait only until the data is handed to the
transport, and never hold up other FFI calls on the client:

- While the connection is reconnecting they return **204** at once, without sending.
  Drop or queue the data and resend after `LkConnConnected`.
- Otherwise the send is bounded by `lk_set_send_timeout_ms` (default 1000 ms;
  `0` = unbounded, the pre-0.4 behaviour) and returns **205** on timeout. The first
  sends after connecting also wait for the publisher connection to come up.

After **205** (or **203**, send failed) the outcome is unknown: the data may still
have arrived. Never resend the same delta; send full state instead.

```c
lk_set_send_timeout_ms(client, 250);   // tighter bound for a game thread

LkResult r = lk_send_data_ex(client, frame, len, LkReliable, 1, "pose");
if (r.code == 204 || r.code == 205) {
    need_full_sync = true;   // resend full state once reconnected
}
```

### Lossy Data

By default `LkLossy` data travels exactly like `LkReliable` data: as a byte stream
on the reliable, ordered channel. Every receiver version gets it, but it pays the
reliable channel's retransmission and head-of-line blocking.

To send `LkLossy` as truly unreliable packets (unordered, no retransmission), opt in:

```c
lk_set_lossy_unreliable(client, 1);
lk_send_data_ex(client, mocap, len, LkLossy, 0, "mocap-live");
```

Receivers report these packets with `reliability == LkLossy`. **Receivers built
from livekit_ffi older than 0.4 do not deliver them**, so enable this only when
every receiver is on 0.4 or newer.

### Data Delivery Contract

| | Reliable (`LkReliable`, and `LkLossy` by default) | Unreliable (`LkLossy` + `lk_set_lossy_unreliable`) |
|---|---|---|
| Transport | One byte stream per send, reliable ordered channel | One data packet, lossy channel |
| Order | Send order, per sender | None |
| Loss | None while the session stays up, except: a stream that arrives incomplete or does not finish within 2 s is dropped at the receiver, and neither side is told | Any packet may be lost |
| Integrity | Whole payloads only, never delivered truncated | Whole packets |

A send that returns `0` has been handed to the transport. That is not an
acknowledgement that any receiver has it. `204` means not sent; `203` and `205`
mean the outcome is unknown.

**Reconnects.** The connection callback reports `LkConnReconnecting`, then
`LkConnConnected` when the session is back (or `LkConnDisconnected`).

- Sends made while reconnecting return 204 and are not sent.
- Data already in flight when the reconnect started is not reported to either side
  and may be lost.
- The SDK either resumes the session or replaces it (a full reconnect). The FFI
  cannot tell which happened, and across a full reconnect in-flight data is lost.

**So treat every `LkConnReconnecting` → `LkConnConnected` as a possible gap.** A
sender whose frames depend on earlier frames (for example deltas) should send a full
state after `LkConnConnected` before resuming deltas. A full reconnect also reports
every remote participant Left and then Joined (see
[Participant Events](#participant-events)), the same signal as a new peer joining.

### Custom Default Labels

```c
// Set custom default labels for reliable/lossy channels
lk_set_default_data_labels(client, "my-reliable-channel", "my-lossy-channel");

// Now lk_send_data uses these labels
lk_send_data(client, data, len, LkReliable);  // Uses "my-reliable-channel"
```

### Extended Data Callback

Receive label and reliability information:

```c
void on_data_ex(void* user, const char* label, LkReliability reliability, 
                const uint8_t* bytes, size_t len) {
    printf("Received %zu bytes on '%s' (%s)\n", 
        len, label, reliability == LkReliable ? "reliable" : "lossy");
}

lk_client_set_data_callback_ex(client, on_data_ex, user_data);
```

`label` is never NULL (`""` if the sender gave none), and `reliability` is the
channel the packet actually arrived on. The callback behaves the same after
`lk_connect*` and `lk_connect*_async`. If both data callbacks are set, only the
extended one is called.

## Participant Events

Get told when remote participants join or leave, for example to send a full state
to a late joiner right away:

```c
void on_participant(void* user, LkParticipantEvent ev,
                    const char* identity, const char* name) {
    // identity/name are valid only during this call: copy them.
    // Don't call lk_* here: hand the work to your own thread.
    enqueue_peer_event(user, ev == LkParticipantJoined, identity);
}

lk_set_participant_callback(client, on_participant, user_data);  // before connecting
lk_connect(client, url, token);
```

- Only remote participants are reported, never the local one.
- Participants already in the room at connect are each reported as
  `LkParticipantJoined`, right after `LkConnConnected`.
- Each identity strictly alternates Joined / Left, with no duplicates.
- `name` may be `""`.
- A full reconnect reports every remote participant Left and then Joined.

## Video

The host pushes raw frames; libwebrtc encodes them in software with VP8, VP9 or
AV1. The host can instead provide the encoder and decoder itself, for example a
hardware encoder ([Host codecs](#host-codecs-path-b)). H.264 is compiled out of the
shipped libwebrtc ([WEBRTC_CODEC_REMOVAL.md](WEBRTC_CODEC_REMOVAL.md)): it is available
only from a host encoder, and is refused with 602 without one.

### Check the Library Version First

Every video struct starts with `struct_size`, so later versions can append fields.
Before using any of it, check that the loaded library speaks the ABI your header
describes:

```c
uint32_t abi = lk_get_abi_version();   // (major << 16) | minor
if ((abi >> 16) != LK_ABI_VERSION_MAJOR || (abi & 0xFFFF) < LK_ABI_VERSION_MINOR) {
    // refuse this DLL
}
```

Host codecs need ABI 1.1 (library 0.6.0). Libraries older than 0.5.0 do not export
`lk_get_abi_version` at all; a host that
loads the DLL dynamically should treat a missing export as "too old".

### Publish a Video Track

```c
LkVideoTrackConfig cfg = {0};
cfg.struct_size     = sizeof(cfg);
cfg.track_name      = "viewport";
cfg.width           = 1280;
cfg.height          = 720;
cfg.max_fps         = 30.0;      // 0 = SDK default for the resolution
cfg.max_bitrate_bps = 0;         // 0 = SDK default for the resolution
cfg.codec           = LkVideoCodecVP8;
cfg.simulcast       = 0;
cfg.source          = LkVideoSourceCamera;   // or LkVideoSourceScreen

LkVideoTrackHandle* video = NULL;
LkResult r = lk_video_track_create(client, &cfg, &video);   // client must be connected
```

`lk_video_track_create` blocks for one signalling round trip while the track is
published. Call it (and `lk_video_track_destroy`) from your own thread, never from an
FFI callback (606).

### Capture Frames

```c
// 32-bit frames, bytes in memory order B, G, R, A (Unreal's PF_B8G8R8A8 / FColor):
lk_video_track_capture_bgra(video, pixels, row_pitch, 1280, 720, capture_time_us);

// or I420 planes:
LkI420Planes planes = { sizeof(LkI420Planes), 1280, 720, y, u, v, stride_y, stride_u, stride_v };
lk_video_track_capture_i420(video, &planes, capture_time_us);
```

- Every frame must have the size the track was created with (601 otherwise). To
  change the size, destroy the track and create a new one.
- The data is copied (BGRA is converted to I420 with libyuv) on the calling thread
  before the call returns; encoding happens elsewhere. The call never waits for the
  encoder: if the previous frame has not been picked up yet, it is replaced and
  counted in `LkVideoStats.frames_dropped`, and the call still returns 0.
- `capture_time_us` only sets the spacing between frames. libwebrtc re-bases it onto
  its own clock, and receivers do not get it back. Pass a monotonic time for every
  frame, or 0 for every frame (0 means "now"); do not mix the two. To correlate a
  video frame with other data, send that correlation over the data channel.
- Until the first frame is captured nothing is sent on the track.

### Receive Video

```c
void on_video(void* user, const char* participant, const char* track,
              const LkVideoFrameI420* f) {
    // Background thread. f->y/u/v are valid only during this call: copy, then return.
    copy_i420(f->y, f->stride_y, f->u, f->stride_u, f->v, f->stride_v,
              f->width, f->height);
}

lk_client_set_video_callback(client, on_video, my_context);   // before connecting
```

Each subscribed remote video track gets its own stream. Frames are always delivered
as I420; other decoded formats are converted first. If your callback falls behind,
older queued frames of that track are skipped rather than queued. `timestamp_us`
is the receiver's clock, not the sender's `capture_time_us`.

### Video Statistics

```c
LkVideoStats st = {0};
st.struct_size = sizeof(st);
lk_get_video_stats(video, &st);   // does not block
// st.frames_captured, st.frames_dropped: FFI counters, always current
// if st.encoder_stats_valid: st.codec (negotiated), st.frames_encoded,
//   st.key_frames_encoded, st.frames_sent, st.target_bitrate_bps,
//   st.encode_width/height/fps, st.quality_limitation (CPU / bandwidth)
```

The encoder fields come from WebRTC's outbound-rtp statistics, sampled about once a
second in the background. `codec` is what was actually negotiated: the configured
codec is a preference, and libwebrtc falls back to its default list when the
preferred one is not available.

### Video and Reconnects

- While the SDK reconnects on its own, the track stays published; when the SDK has
  to rebuild the session it republishes the same track. Captures keep returning 0;
  frames captured meanwhile may be lost.
- `lk_disconnect` closes every video track: captures then return 605. Call
  `lk_video_track_destroy` for each handle, then create new tracks after
  reconnecting.

### Host codecs (Path B)

The host can register its own video encoder and decoder for VP8, AV1 or H.264,
for example a Media Foundation H.264 MFT, NVENC or AMF. libwebrtc still negotiates
the codec, packetizes, paces, estimates bandwidth and answers NACK and keyframe
requests (PLI). It only calls the host to encode and decode. This is the only way to
send or receive H.264: the shipped library contains no H.264 code. VP9 cannot be a
host codec. `livekit_ffi.h` ("Host codecs (Path B)") has the full contract.

```c
LkVideoEncoderCallbacks enc = {0};
enc.struct_size = sizeof(enc);
enc.user        = my_hw;
enc.create      = hw_create;     // (user, settings, sink, &encoder): keep sink
enc.encode      = hw_encode;     // (encoder, native_frame, i420, rtp_ts, capture_us, keyframe_requested)
enc.set_rates   = hw_set_rates;  // (encoder, bitrate_bps, fps)
enc.destroy     = hw_destroy;
LkEncoderInfo info = { sizeof(info), /*hw*/ 1, /*native*/ 0, /*alignment*/ 2, "MF H.264" };

// Before the first lk_connect* of the process (607 afterwards):
lk_register_video_encoder(LkVideoCodecH264, &enc, &info);
lk_register_video_decoder(LkVideoCodecH264, &dec);   // to receive H.264

// When the encoder has produced an access unit (inside encode or later, any thread):
LkEncodedInfo out = { sizeof(out), rtp_ts, capture_us, 0, 0, is_idr, -1 };
lk_encoder_deliver(sink, annexb, annexb_len, &out);
```

What the host has to know:

- **Registration** is process-wide and allowed only until the first `lk_connect*`, so
  every connection sees the same codecs. It replaces libwebrtc's own encoder or decoder
  for that codec. Once a host H.264 encoder is registered, `LkVideoCodecH264` tracks
  are accepted.
- **One stream per encoder.** A host-encoded codec is offered with one spatial and one
  temporal layer (L1T1), so tracks using it must have `simulcast = 0` (601 otherwise).
- **H.264 format.** It is offered as Constrained Baseline `profile-level-id=42e01f`,
  `packetization-mode=1`, `level-asymmetry-allowed=1`, which hardware encoders and
  browsers accept. Decoders also accept Main and High. Deliver Annex B (with start
  codes), one access unit per call, with SPS and PPS before every IDR. Mark IDRs with
  `keyframe = 1`.
- **AV1 / VP8 format.** AV1: one temporal unit of OBUs (low-overhead format, with size
  fields). VP8: one frame. The library writes the RTP dependency descriptor (L1T1)
  itself.
- **Timestamps.** Pass back the `rtp_timestamp` and `capture_time_us` that `encode`
  received; libwebrtc matches output to input by `rtp_timestamp`.
- **Keyframes.** `keyframe_requested = 1` means the next delivered frame must be a
  keyframe: at start, and when a receiver sends PLI or FIR. A host decoder that returns
  an error makes the receiver request one.
- **Rates.** `set_rates` gives the target bitrate from bandwidth estimation. Follow it:
  overshooting fills the pacer and adds latency. 0 bps pauses the stream.
- **Threads.** The callbacks run on libwebrtc's encoder (or decoder) queue, one at a
  time per instance. They must not block for long or call other `lk_*` functions.
  `lk_encoder_deliver` and `lk_decoder_deliver` work from any thread until `destroy`;
  afterwards they return 608.
- **Decoded frames** given to `lk_decoder_deliver` reach `lk_client_set_video_callback`
  like any others.

#### Native frames (zero copy)

A host encoder registered with `supports_native_handle = 1`, `native_to_i420` and
`release_native` can receive the host's own frame object (a D3D11 texture, a CUDA
buffer) instead of I420 pixels:

```c
lk_video_track_capture_native(video, my_texture_ref, 1280, 720, capture_us);
```

- The library does not copy the frame. It holds the pointer until it calls
  `release_native(user, frame)`, exactly once per accepted frame, on any thread. On an
  error return the frame is still yours.
- `encode` gets it as `native_frame` only if nothing has to change its pixels: no
  rotation, no scaling. The library skips libwebrtc's resolution adaptation for native
  frames, so capture at the size you want encoded (a multiple of
  `requested_resolution_alignment`). Frame-rate adaptation still applies.
- Whenever libwebrtc needs pixels instead, it calls `native_to_i420` (any thread, until
  the frame is released). This happens, for example, when the negotiated codec has no
  host encoder.
- The track's codec needs a host encoder with the native callbacks (602 otherwise),
  and the frame size must equal the track's (601).

## Connection Lifecycle

### Monitor Connection State

```c
void on_connection_state(void* user, LkConnectionState state, 
                         int32_t reason_code, const char* message) {
    switch (state) {
        case LkConnConnecting:
            printf("Connecting...\n");
            break;
        case LkConnConnected:
            printf("Connected!\n");
            break;
        case LkConnReconnecting:
            printf("Reconnecting...\n");
            break;
        case LkConnDisconnected:
            printf("Disconnected: %s\n", message ? message : "normal");
            break;
        case LkConnFailed:
            printf("Connection failed (code %d): %s\n", 
                reason_code, message ? message : "unknown");
            break;
    }
}

lk_set_connection_callback(client, on_connection_state, user_data);
lk_connect(client, url, token);
```

### Connection State Management

```c
// Check if connected
if (lk_client_is_ready(client)) {
    // Client is connected and ready
}

// Graceful disconnect (waits for callbacks to complete)
lk_disconnect(client);
// If a room was connected, on_connection_state has now received
// LkConnDisconnected ("ClientInitiated") on this thread; nothing fires after.
```

## Diagnostics and Monitoring

### Audio Statistics

Monitor audio ring buffer health:

```c
LkAudioStats audio_stats;
lk_get_audio_stats(client, &audio_stats);

printf("Audio: %dHz, %dch\n", audio_stats.sample_rate, audio_stats.channels);
printf("Ring: %d/%d frames queued\n", 
    audio_stats.ring_queued_frames, 
    audio_stats.ring_capacity_frames);
printf("Underruns: %d, Overruns: %d\n", 
    audio_stats.underruns, 
    audio_stats.overruns);

// High underruns: audio thread not feeding fast enough
// High overruns: ring buffer too small or audio thread too fast
```

### Data Statistics

Track data channel performance:

```c
LkDataStats data_stats;
lk_get_data_stats(client, &data_stats);

printf("Reliable: %lld bytes sent, %lld dropped\n",
    data_stats.reliable_sent_bytes,
    data_stats.reliable_dropped);
printf("Lossy: %lld bytes sent, %lld dropped\n",
    data_stats.lossy_sent_bytes,
    data_stats.lossy_dropped);
```

### Logging

Control log verbosity:

```c
lk_set_log_level(client, LkLogDebug);  // Error, Warn, Info, Debug, Trace
```

## Error Handling

### Error Code Taxonomy

```c
LkResult result = lk_send_data(client, data, size, LkReliable);
if (result.code != 0) {
    // Error code ranges:
    // 1xx: Connection/Token errors (e.g., not connected)
    // 2xx: Data send errors
    //   202: Reliable data too large (> 15 KiB)
    //   203: Send operation failed
    //   204: Not sent: connection is reconnecting (returned immediately)
    //   205: Send timeout elapsed (lk_set_send_timeout_ms); may have been delivered
    //   206: Called from an FFI callback thread
    // 3xx: Audio publish errors
    // 4xx: Lifecycle errors
    //   403: lk_disconnect called from an FFI callback thread
    // 5xx: Internal/unsupported errors (e.g., 501 = not supported)
    // 6xx: Video errors
    //   601: Invalid argument (NULL, struct_size, dimensions, frame size, stride)
    //   602: Codec not available (H.264 without a host encoder; VP9 as host codec)
    //   603: Not connected
    //   604: Publishing the track failed
    //   605: Track closed by lk_disconnect (destroy it, create a new one)
    //   606: lk_video_track_create / _destroy called from an FFI callback thread
    //   607: Host codec registered after the first lk_connect*
    //   608: lk_encoder_deliver / lk_decoder_deliver after the encoder/decoder was released
    
    printf("Error %d: %s\n", result.code, result.message);
    lk_free_str((char*)result.message);  // Always free error messages
}
```

### Best Practices

1. **Always check return codes**:
   ```c
   LkResult r = lk_connect(client, url, token);
   if (r.code != 0) { /* handle error */ }
   ```

2. **Free error messages**:
   ```c
   if (result.message) {
       lk_free_str((char*)result.message);
   }
   ```

3. **Respect size limits**:
   ```c
   // Lossy payloads over 1300 bytes silently become reliable data
   if (size > 1300 && reliability == LkLossy) {
       // Split if it must stay lossy
   }
   ```

## Threading Model

### Callback Threading

**All callbacks may be invoked on background threads:**

```c
void on_audio_frame(void* user, const int16_t* pcm, size_t frames, 
                    int32_t channels, int32_t sample_rate) {
    // ⚠️ This runs on a background thread!
    // - Do NOT block or perform long operations
    // - Do NOT call sleep(), wait for locks, or do heavy processing
    // - Copy data quickly and return
    
    // ✅ Good: Quick copy and signal
    memcpy(my_buffer, pcm, frames * channels * sizeof(int16_t));
    signal_event();
    
    // ❌ Bad: Blocking operations
    // pthread_mutex_lock(&slow_lock);  // DON'T DO THIS
    // process_heavy_dsp(pcm);          // DON'T DO THIS
}
```

**Don't call `lk_*` functions from inside a callback.** Queue the work to your own
thread. `lk_send_data*`, `lk_disconnect`, `lk_video_track_create` and
`lk_video_track_destroy` detect a callback thread and return 206 / 403 / 606
instead of blocking.

### API Thread Safety

**All API functions are thread-safe:**

```c
// Safe to call from any thread, even concurrently
void audio_thread() {
    lk_publish_audio_pcm_i16(client, pcm, frames, ch, sr);
}

void data_thread() {
    lk_send_data(client, data, len, LkReliable);
}

void ui_thread() {
    LkAudioStats stats;
    lk_get_audio_stats(client, &stats);
}
```

### Shutdown Guarantees

```c
// After disconnect/destroy returns, NO callbacks will fire
lk_disconnect(client);       // Blocks until callbacks quiesced
// NOW SAFE: No more callbacks

lk_client_destroy(client);   // Also blocks until callbacks quiesced, and closes the room
```

## Advanced Features

### Token Refresh

**Note:** Token refresh at runtime is not currently supported by the underlying LiveKit SDK.

```c
// This will return error 501 (not supported)
LkResult r = lk_refresh_token(client, new_token);
if (r.code == 501) {
    // Fallback: disconnect and reconnect with new token
    lk_disconnect(client);
    lk_connect(client, url, new_token);
}
```

### Dynamic Role Switching

**Note:** Role switching without reconnect is not currently supported.

```c
// This will return error 501 (not supported)
LkResult r = lk_set_role(client, LkRolePublisher, 0);
if (r.code == 501) {
    // Fallback: disconnect and reconnect with new role
    lk_disconnect(client);
    lk_connect_with_role(client, url, token, LkRolePublisher);
}
```

### Reconnection Backoff

**Note:** This is a placeholder for future SDK support.

```c
// Currently a no-op; SDK manages reconnection internally
lk_set_reconnect_backoff(client, 100, 5000, 1.5);
```

## Migration Guide

### From Original API

**No changes required!** All original functions work unchanged:

```c
// All of this continues to work exactly as before:
LkClientHandle* client = lk_client_create();
lk_client_set_data_callback(client, on_data, user);
lk_client_set_audio_callback(client, on_audio, user);
lk_connect(client, url, token);
lk_publish_audio_pcm_i16(client, pcm, frames, ch, sr);
lk_send_data(client, data, len, LkReliable);
lk_disconnect(client);
lk_client_destroy(client);
```

### Adding New Features

Simply add calls to new functions as needed:

```c
LkClientHandle* client = lk_client_create();

// NEW: Configure before connecting
lk_set_audio_publish_options(client, 32000, 1, 0);
lk_set_connection_callback(client, on_connection, user);

// Original workflow continues unchanged
lk_connect(client, url, token);
lk_publish_audio_pcm_i16(client, pcm, frames, ch, sr);

// NEW: Monitor statistics periodically
LkAudioStats stats;
lk_get_audio_stats(client, &stats);
```

## Complete Example

```c
#include "livekit_ffi.h"
#include <stdio.h>
#include <string.h>

void on_connection(void* user, LkConnectionState state, int32_t code, const char* msg) {
    printf("Connection state: %d\n", state);
}

void on_audio(void* user, const int16_t* pcm, size_t frames, int32_t ch, int32_t sr) {
    // Process audio quickly - we're on a background thread
    // Copy to ring buffer or process with minimal latency
}

void on_data_ex(void* user, const char* label, LkReliability rel, 
                const uint8_t* bytes, size_t len) {
    printf("Received %zu bytes on '%s'\n", len, label);
}

int main() {
    LkClientHandle* client = lk_client_create();
    
    // Configure
    lk_set_audio_publish_options(client, 32000, 1, 0);
    lk_set_audio_output_format(client, 48000, 1);
    lk_set_log_level(client, LkLogInfo);
    
    // Set callbacks
    lk_set_connection_callback(client, on_connection, NULL);
    lk_client_set_audio_callback(client, on_audio, NULL);
    lk_client_set_data_callback_ex(client, on_data_ex, NULL);
    
    // Connect
    LkResult result = lk_connect(client, "wss://server.com", "token");
    if (result.code != 0) {
        printf("Connect failed: %s\n", result.message);
        lk_free_str((char*)result.message);
        lk_client_destroy(client);
        return 1;
    }
    
    // Main loop
    while (lk_client_is_ready(client)) {
        // Publish audio
        int16_t audio[480];  // 10ms @ 48kHz
        // ... fill audio ...
        lk_publish_audio_pcm_i16(client, audio, 480, 1, 48000);
        
        // Send data
        uint8_t mocap[256];
        // ... fill mocap ...
        lk_send_data_ex(client, mocap, sizeof(mocap), LkLossy, 1, "mocap");
        
        // Check stats periodically
        LkAudioStats stats;
        lk_get_audio_stats(client, &stats);
        if (stats.underruns > 0 || stats.overruns > 0) {
            printf("Audio issues: underruns=%d, overruns=%d\n", 
                stats.underruns, stats.overruns);
        }
        
        // Sleep or yield
        usleep(10000);  // 10ms
    }
    
    // Cleanup
    lk_disconnect(client);
    lk_client_destroy(client);
    return 0;
}
```

## Troubleshooting

### Audio Underruns

**Symptom:** `lk_get_audio_stats` shows high underrun count

**Causes:**
- Not calling `lk_publish_audio_pcm_i16` frequently enough
- Network issues causing frame drops

**Solutions:**
- Call publish every 10-20ms consistently
- Increase buffer size if needed

### Audio Overruns

**Symptom:** `lk_get_audio_stats` shows high overrun count

**Causes:**
- Publishing audio faster than consumer can process
- Ring buffer too small

**Solutions:**
- Reduce publish frequency
- Increase ring buffer capacity (rebuild required)

### Data Drops

**Symptom:** `lk_get_data_stats` shows dropped packets

**Causes:**
- Network congestion
- Sending too much data
- Exceeding size limits

**Solutions:**
- Reduce data rate for lossy channel
- Use reliable channel for important data
- Split large payloads into smaller chunks

### Connection Issues

**Symptom:** Connection callback shows Reconnecting/Failed states

**Causes:**
- Network interruption
- Invalid token
- Server unavailable

**Solutions:**
- Check network connectivity
- Verify token is valid and not expired
- Monitor connection callback for state transitions
- Implement reconnection logic in your app

## Performance Tips

1. **Audio**: Publish 10-20ms chunks @ 48kHz for optimal latency/throughput balance
2. **Data**: Keep lossy packets ≤ 1000 bytes for best reliability
3. **Statistics**: Query stats every 1-5 seconds, not every frame
4. **Callbacks**: Copy data quickly and process off the callback thread
5. **Threading**: Don't block in callbacks - use lock-free queues if possible

## Further Reading

- [LiveKit Documentation](https://docs.livekit.io/)
- [Original FFI README](../README.md)
- [Local Server Setup](LOCAL_LIVEKIT_QUICKSTART.md)
