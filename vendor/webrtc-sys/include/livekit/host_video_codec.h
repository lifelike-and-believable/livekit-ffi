/*
 * Copyright 2026 Lifelike & Believable.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

// Host video codecs: video encoders and decoders implemented by the
// application through C callbacks (for example an OS or GPU vendor hardware
// encoder). libwebrtc still negotiates, packetizes, paces and handles
// bandwidth estimation, NACK and keyframe requests; only the codec itself is
// the host's.
//
// The C structs below are the in-library mirror of the livekit_ffi C ABI
// (livekit_ffi.h: LkVideoEncoderCallbacks, LkEncoderSettings, ...): same
// layout, other names. livekit_ffi validates the host's structs and hands
// them over unchanged.

#pragma once

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// Codec ids, equal to livekit_ffi's LkVideoCodec values.
#define LKW_CODEC_VP8 1
#define LKW_CODEC_VP9 2
#define LKW_CODEC_AV1 3
#define LKW_CODEC_H264 4

// Return codes of the lkw_* functions.
#define LKW_OK 0
#define LKW_ERR_INVALID 1    // NULL pointer or missing callback
#define LKW_ERR_CODEC 2      // codec cannot be provided by the host
#define LKW_ERR_INACTIVE 3   // the encoder/decoder was released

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
} LkwI420Planes;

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
} LkwI420PlanesMut;

typedef struct {
  uint32_t struct_size;
  int32_t codec;
  uint32_t width;
  uint32_t height;
  double max_framerate;
  uint64_t start_bitrate_bps;
  uint64_t min_bitrate_bps;
  uint64_t max_bitrate_bps;
  int32_t screen_content;
} LkwEncoderSettings;

typedef struct {
  uint32_t struct_size;
  uint32_t rtp_timestamp;
  int64_t capture_time_us;
  uint32_t width;
  uint32_t height;
  int32_t keyframe;
  int32_t qp;
} LkwEncodedInfo;

typedef struct {
  uint32_t struct_size;
  int32_t is_hardware_accelerated;
  int32_t supports_native_handle;
  uint32_t requested_resolution_alignment;
  const char* implementation_name;
} LkwEncoderInfo;

typedef struct {
  uint32_t struct_size;
  void* user;
  int32_t (*create)(void* user,
                    const LkwEncoderSettings* settings,
                    void* sink,
                    void** out_encoder);
  int32_t (*encode)(void* encoder,
                    void* native_frame,
                    const LkwI420Planes* i420,
                    uint32_t rtp_timestamp,
                    int64_t capture_time_us,
                    int32_t keyframe_requested);
  void (*set_rates)(void* encoder, uint64_t bitrate_bps, double framerate_fps);
  void (*destroy)(void* encoder);
  int32_t (*native_to_i420)(void* user,
                            void* native_frame,
                            const LkwI420PlanesMut* dst);
  void (*release_native)(void* user, void* native_frame);
} LkwEncoderCallbacks;

typedef struct {
  uint32_t struct_size;
  void* user;
  int32_t (*create)(void* user, int32_t codec, void* sink, void** out_decoder);
  int32_t (*decode)(void* decoder,
                    const uint8_t* data,
                    size_t len,
                    uint32_t rtp_timestamp,
                    int32_t keyframe);
  void (*destroy)(void* decoder);
} LkwDecoderCallbacks;

// Registers (or replaces) the host encoder for `codec` (VP8, AV1 or H264).
// The callbacks and info are copied. Takes effect for encoders created after
// the call.
int32_t lkw_register_host_video_encoder(int32_t codec,
                                        const LkwEncoderCallbacks* callbacks,
                                        const LkwEncoderInfo* info);

// Registers (or replaces) the host decoder for `codec` (VP8, AV1 or H264).
int32_t lkw_register_host_video_decoder(int32_t codec,
                                        const LkwDecoderCallbacks* callbacks);

// Removes every registration. Encoders and decoders already created keep
// their callbacks.
void lkw_clear_host_video_codecs(void);

// 1 when a host encoder is registered for `codec`.
int32_t lkw_has_host_video_encoder(int32_t codec);

// Hands an encoded access unit to libwebrtc. `sink` is the value passed to
// the encoder's create callback. Any thread; the data is copied.
int32_t lkw_host_encoder_deliver(void* sink,
                                 const uint8_t* data,
                                 size_t len,
                                 const LkwEncodedInfo* info);

// Hands a decoded I420 frame to libwebrtc. `sink` is the value passed to the
// decoder's create callback. Any thread; the planes are copied.
int32_t lkw_host_decoder_deliver(void* sink,
                                 const LkwI420Planes* frame,
                                 uint32_t rtp_timestamp);

// Wraps a host frame in a kNative webrtc::VideoFrameBuffer that converts with
// and releases through the native_to_i420 / release_native callbacks of the
// host encoder registered for `codec`. Returns a heap-allocated
// livekit::VideoFrameBuffer (owned by the caller), or NULL if no host encoder
// with both callbacks is registered for `codec`.
void* lkw_new_host_native_buffer(int32_t codec,
                                 void* native_frame,
                                 uint32_t width,
                                 uint32_t height);

// Makes libwebrtc's own H.264 (OpenH264 / ffmpeg) unavailable, as in a build
// with rtc_use_h264=false. For tests that check H.264 comes only from the host
// on a prebuilt libwebrtc that has H.264 compiled in.
void lkw_disable_builtin_h264(void);

#ifdef __cplusplus
}  // extern "C"

#include <memory>
#include <vector>

#include "api/video/video_frame_buffer.h"
#include "api/video_codecs/video_decoder_factory.h"
#include "api/video_codecs/video_encoder_factory.h"

namespace livekit {

// Offers the registered host encoders. Pushed first into
// VideoEncoderFactory::InternalFactory::factories_.
class HostVideoEncoderFactory : public webrtc::VideoEncoderFactory {
 public:
  std::vector<webrtc::SdpVideoFormat> GetSupportedFormats() const override;
  CodecSupport QueryCodecSupport(
      const webrtc::SdpVideoFormat& format,
      std::optional<std::string> scalability_mode) const override;
  std::unique_ptr<webrtc::VideoEncoder> Create(
      const webrtc::Environment& env,
      const webrtc::SdpVideoFormat& format) override;
};

// Offers the registered host decoders. Pushed first into
// VideoDecoderFactory::factories_.
class HostVideoDecoderFactory : public webrtc::VideoDecoderFactory {
 public:
  std::vector<webrtc::SdpVideoFormat> GetSupportedFormats() const override;
  std::unique_ptr<webrtc::VideoDecoder> Create(
      const webrtc::Environment& env,
      const webrtc::SdpVideoFormat& format) override;
};

// True for buffers made by lkw_new_host_native_buffer.
bool IsHostNativeBuffer(const webrtc::VideoFrameBuffer& buffer);

}  // namespace livekit

#endif  // __cplusplus
