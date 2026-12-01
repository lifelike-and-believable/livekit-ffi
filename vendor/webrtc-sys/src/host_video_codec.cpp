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

#include "livekit/host_video_codec.h"

#include <algorithm>
#include <map>
#include <mutex>
#include <string>

#include "api/make_ref_counted.h"
#include "api/video/encoded_image.h"
#include "api/video/i420_buffer.h"
#include "api/video/video_content_type.h"
#include "api/video/video_frame.h"
#include "api/video/video_timing.h"
#include "api/video_codecs/scalability_mode.h"
#include "api/video_codecs/sdp_video_format.h"
#include "api/video_codecs/video_codec.h"
#include "api/video_codecs/video_decoder.h"
#include "api/video_codecs/video_encoder.h"
#include "livekit/video_frame_buffer.h"
#include "media/base/media_constants.h"
#include "modules/video_coding/codecs/h264/include/h264.h"
#include "modules/video_coding/codecs/interface/common_constants.h"
#include "modules/video_coding/include/video_codec_interface.h"
#include "modules/video_coding/include/video_error_codes.h"
#include "modules/video_coding/svc/create_scalability_structure.h"
#include "modules/video_coding/svc/scalable_video_controller.h"
#include "rtc_base/logging.h"

// The structs are passed through livekit_ffi unchanged; its tests check the
// same sizes for livekit_ffi.h and src/host_video_codec.rs.
static_assert(sizeof(void*) != 8 || sizeof(LkwI420Planes) == 56, "layout");
static_assert(sizeof(void*) != 8 || sizeof(LkwI420PlanesMut) == 56, "layout");
static_assert(sizeof(void*) != 8 || sizeof(LkwEncoderSettings) == 56, "layout");
static_assert(sizeof(LkwEncodedInfo) == 32, "layout");
static_assert(sizeof(void*) != 8 || sizeof(LkwEncoderInfo) == 24, "layout");
static_assert(sizeof(void*) != 8 || sizeof(LkwEncoderCallbacks) == 64, "layout");
static_assert(sizeof(void*) != 8 || sizeof(LkwDecoderCallbacks) == 40, "layout");

namespace livekit {
namespace {

// Hosts produce one spatial and one temporal layer; anything else would need
// codec-specific layer information the C ABI does not carry.
constexpr webrtc::ScalabilityMode kHostScalabilityMode =
    webrtc::ScalabilityMode::kL1T1;
constexpr char kHostNativeRepresentation[] = "livekit.HostNativeBuffer";
constexpr int kMaxDimension = 16384;

struct EncoderEntry {
  LkwEncoderCallbacks callbacks;
  bool hardware = false;
  bool native = false;
  uint32_t alignment = 1;
  std::string name;
};

class Registry {
 public:
  static Registry& Get() {
    // Never destroyed: encoders may still look entries up during static
    // destruction at process exit.
    static Registry* registry = new Registry();
    return *registry;
  }

  void SetEncoder(int codec, EncoderEntry entry) {
    std::lock_guard<std::mutex> lock(mutex_);
    encoders_[codec] = std::move(entry);
  }
  void SetDecoder(int codec, const LkwDecoderCallbacks& callbacks) {
    std::lock_guard<std::mutex> lock(mutex_);
    decoders_[codec] = callbacks;
  }
  void Clear() {
    std::lock_guard<std::mutex> lock(mutex_);
    encoders_.clear();
    decoders_.clear();
  }
  std::optional<EncoderEntry> Encoder(int codec) {
    std::lock_guard<std::mutex> lock(mutex_);
    auto it = encoders_.find(codec);
    if (it == encoders_.end())
      return std::nullopt;
    return it->second;
  }
  std::optional<LkwDecoderCallbacks> Decoder(int codec) {
    std::lock_guard<std::mutex> lock(mutex_);
    auto it = decoders_.find(codec);
    if (it == decoders_.end())
      return std::nullopt;
    return it->second;
  }
  std::vector<int> EncoderCodecs() {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<int> codecs;
    for (const auto& e : encoders_)
      codecs.push_back(e.first);
    return codecs;
  }
  std::vector<int> DecoderCodecs() {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<int> codecs;
    for (const auto& d : decoders_)
      codecs.push_back(d.first);
    return codecs;
  }

 private:
  std::mutex mutex_;
  std::map<int, EncoderEntry> encoders_;
  std::map<int, LkwDecoderCallbacks> decoders_;
};

bool IsHostCodec(int codec) {
  return codec == LKW_CODEC_VP8 || codec == LKW_CODEC_AV1 ||
         codec == LKW_CODEC_H264;
}

webrtc::VideoCodecType CodecType(int codec) {
  switch (codec) {
    case LKW_CODEC_VP8:
      return webrtc::kVideoCodecVP8;
    case LKW_CODEC_AV1:
      return webrtc::kVideoCodecAV1;
    case LKW_CODEC_H264:
      return webrtc::kVideoCodecH264;
    default:
      return webrtc::kVideoCodecGeneric;
  }
}

int CodecFromFormat(const webrtc::SdpVideoFormat& format) {
  switch (webrtc::PayloadStringToCodecType(format.name)) {
    case webrtc::kVideoCodecVP8:
      return LKW_CODEC_VP8;
    case webrtc::kVideoCodecAV1:
      return LKW_CODEC_AV1;
    case webrtc::kVideoCodecH264:
      return LKW_CODEC_H264;
    default:
      return 0;
  }
}

webrtc::SdpVideoFormat H264Format(webrtc::H264Profile profile) {
  // packetization-mode=1 (non-interleaved, FU-A/STAP-A) with
  // level-asymmetry-allowed=1, level 3.1.
  return webrtc::CreateH264Format(profile, webrtc::H264Level::kLevel3_1, "1");
}

std::vector<webrtc::SdpVideoFormat> EncoderFormats(int codec) {
  std::vector<webrtc::SdpVideoFormat> formats;
  switch (codec) {
    case LKW_CODEC_VP8:
      formats.emplace_back(webrtc::kVp8CodecName);
      break;
    case LKW_CODEC_AV1:
      formats.push_back(webrtc::SdpVideoFormat::AV1Profile0());
      break;
    case LKW_CODEC_H264:
      // Constrained Baseline (42e01f) is the profile every H.264 decoder and
      // every hardware encoder supports.
      formats.push_back(
          H264Format(webrtc::H264Profile::kProfileConstrainedBaseline));
      break;
  }
  for (auto& f : formats)
    f.scalability_modes = {kHostScalabilityMode};
  return formats;
}

std::vector<webrtc::SdpVideoFormat> DecoderFormats(int codec) {
  std::vector<webrtc::SdpVideoFormat> formats;
  switch (codec) {
    case LKW_CODEC_VP8:
      formats.emplace_back(webrtc::kVp8CodecName);
      break;
    case LKW_CODEC_AV1:
      formats.push_back(webrtc::SdpVideoFormat::AV1Profile0());
      break;
    case LKW_CODEC_H264:
      formats.push_back(
          H264Format(webrtc::H264Profile::kProfileConstrainedBaseline));
      formats.push_back(H264Format(webrtc::H264Profile::kProfileMain));
      formats.push_back(H264Format(webrtc::H264Profile::kProfileHigh));
      break;
  }
  return formats;
}

class HostNativeBuffer : public webrtc::VideoFrameBuffer {
 public:
  HostNativeBuffer(const LkwEncoderCallbacks& callbacks,
                   void* frame,
                   int width,
                   int height)
      : callbacks_(callbacks), frame_(frame), width_(width), height_(height) {}

  ~HostNativeBuffer() override {
    callbacks_.release_native(callbacks_.user, frame_);
  }

  Type type() const override { return Type::kNative; }
  int width() const override { return width_; }
  int height() const override { return height_; }
  std::string storage_representation() const override {
    return kHostNativeRepresentation;
  }

  // Called by libwebrtc whenever it needs pixels: a software encoder, a
  // host encoder without native support, cropping or scaling.
  webrtc::scoped_refptr<webrtc::I420BufferInterface> ToI420() override {
    webrtc::scoped_refptr<webrtc::I420Buffer> buffer =
        webrtc::I420Buffer::Create(width_, height_);
    LkwI420PlanesMut dst{};
    dst.struct_size = sizeof(dst);
    dst.width = width_;
    dst.height = height_;
    dst.y = buffer->MutableDataY();
    dst.u = buffer->MutableDataU();
    dst.v = buffer->MutableDataV();
    dst.stride_y = buffer->StrideY();
    dst.stride_u = buffer->StrideU();
    dst.stride_v = buffer->StrideV();
    if (callbacks_.native_to_i420(callbacks_.user, frame_, &dst) != 0) {
      RTC_LOG(LS_ERROR) << "Host native_to_i420 failed; sending black";
      webrtc::I420Buffer::SetBlack(buffer.get());
    }
    return buffer;
  }

  void* frame() const { return frame_; }

 private:
  const LkwEncoderCallbacks callbacks_;
  void* const frame_;
  const int width_;
  const int height_;
};

class HostVideoEncoder : public webrtc::VideoEncoder {
 public:
  HostVideoEncoder(int codec,
                   EncoderEntry entry,
                   webrtc::H264PacketizationMode packetization_mode)
      : codec_(codec),
        entry_(std::move(entry)),
        packetization_mode_(packetization_mode) {}

  ~HostVideoEncoder() override { Release(); }

  int InitEncode(const webrtc::VideoCodec* codec_settings,
                 const Settings& /* settings */) override {
    if (!codec_settings)
      return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
    if (codec_settings->numberOfSimulcastStreams > 1) {
      RTC_LOG(LS_ERROR) << "Host encoder supports one stream, got "
                        << int(codec_settings->numberOfSimulcastStreams);
      return WEBRTC_VIDEO_CODEC_ERR_SIMULCAST_PARAMETERS_NOT_SUPPORTED;
    }
    Release();

    LkwEncoderSettings s{};
    s.struct_size = sizeof(s);
    s.codec = codec_;
    s.width = codec_settings->width;
    s.height = codec_settings->height;
    s.max_framerate = codec_settings->maxFramerate;
    s.start_bitrate_bps = uint64_t(codec_settings->startBitrate) * 1000;
    s.min_bitrate_bps = uint64_t(codec_settings->minBitrate) * 1000;
    s.max_bitrate_bps = uint64_t(codec_settings->maxBitrate) * 1000;
    s.screen_content =
        codec_settings->mode == webrtc::VideoCodecMode::kScreensharing;

    void* host = nullptr;
    int32_t rc = entry_.callbacks.create(entry_.callbacks.user, &s,
                                         static_cast<void*>(this), &host);
    if (rc != 0 || host == nullptr) {
      RTC_LOG(LS_ERROR) << "Host encoder create failed (" << rc << ")";
      return WEBRTC_VIDEO_CODEC_ERROR;
    }
    std::lock_guard<std::mutex> lock(mutex_);
    host_ = host;
    width_ = s.width;
    height_ = s.height;
    screen_ = s.screen_content != 0;
    svc_ = webrtc::CreateScalabilityStructure(kHostScalabilityMode);
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t RegisterEncodeCompleteCallback(
      webrtc::EncodedImageCallback* callback) override {
    std::lock_guard<std::mutex> lock(mutex_);
    callback_ = callback;
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Release() override {
    void* host;
    {
      // From here on lk_encoder_deliver returns "inactive"; destroy runs
      // outside the lock so a host thread blocked in deliver can finish.
      std::lock_guard<std::mutex> lock(mutex_);
      host = host_;
      host_ = nullptr;
    }
    if (host)
      entry_.callbacks.destroy(host);
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Encode(
      const webrtc::VideoFrame& frame,
      const std::vector<webrtc::VideoFrameType>* frame_types) override {
    void* host;
    {
      std::lock_guard<std::mutex> lock(mutex_);
      host = host_;
    }
    if (!host)
      return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
    const bool keyframe = frame_types && !frame_types->empty() &&
                          (*frame_types)[0] == webrtc::VideoFrameType::kVideoFrameKey;

    webrtc::scoped_refptr<webrtc::VideoFrameBuffer> buffer =
        frame.video_frame_buffer();
    void* native = nullptr;
    webrtc::scoped_refptr<webrtc::I420BufferInterface> i420;
    LkwI420Planes planes{};
    if (entry_.native && IsHostNativeBuffer(*buffer)) {
      native = static_cast<HostNativeBuffer*>(buffer.get())->frame();
    } else {
      i420 = buffer->ToI420();
      if (!i420)
        return WEBRTC_VIDEO_CODEC_ERROR;
      planes.struct_size = sizeof(planes);
      planes.width = i420->width();
      planes.height = i420->height();
      planes.y = i420->DataY();
      planes.u = i420->DataU();
      planes.v = i420->DataV();
      planes.stride_y = i420->StrideY();
      planes.stride_u = i420->StrideU();
      planes.stride_v = i420->StrideV();
    }
    int32_t rc = entry_.callbacks.encode(host, native, native ? nullptr : &planes,
                                         frame.rtp_timestamp(),
                                         frame.timestamp_us(), keyframe);
    return rc == 0 ? WEBRTC_VIDEO_CODEC_OK : WEBRTC_VIDEO_CODEC_ERROR;
  }

  void SetRates(const RateControlParameters& parameters) override {
    // InitEncode, Encode, SetRates and Release all run on the encoder queue,
    // so host_ cannot be destroyed while the host is in set_rates.
    void* host;
    {
      std::lock_guard<std::mutex> lock(mutex_);
      host = host_;
    }
    if (host) {
      entry_.callbacks.set_rates(host, parameters.bitrate.get_sum_bps(),
                                 parameters.framerate_fps);
    }
  }

  EncoderInfo GetEncoderInfo() const override {
    EncoderInfo info;
    info.implementation_name = entry_.name;
    info.is_hardware_accelerated = entry_.hardware;
    info.supports_native_handle = entry_.native;
    info.requested_resolution_alignment = std::max<uint32_t>(1, entry_.alignment);
    info.supports_simulcast = false;
    info.has_trusted_rate_controller = false;
    // No QP-driven downscaling: the host may not report QP, and scaling a
    // native frame would read it back through ToI420.
    info.scaling_settings = ScalingSettings::kOff;
    return info;
  }

  int32_t Deliver(const uint8_t* data, size_t len, const LkwEncodedInfo& in) {
    std::lock_guard<std::mutex> lock(mutex_);
    if (!host_ || !callback_)
      return LKW_ERR_INACTIVE;
    const bool keyframe = in.keyframe != 0;
    const uint32_t width = in.width ? in.width : width_;
    const uint32_t height = in.height ? in.height : height_;

    webrtc::EncodedImage image;
    image.SetEncodedData(webrtc::EncodedImageBuffer::Create(data, len));
    image.SetRtpTimestamp(in.rtp_timestamp);
    image.capture_time_ms_ = in.capture_time_us / 1000;
    image._encodedWidth = width;
    image._encodedHeight = height;
    image._frameType = keyframe ? webrtc::VideoFrameType::kVideoFrameKey
                                : webrtc::VideoFrameType::kVideoFrameDelta;
    image.qp_ = in.qp;
    image.rotation_ = webrtc::kVideoRotation_0;
    image.content_type_ = screen_ ? webrtc::VideoContentType::SCREENSHARE
                                  : webrtc::VideoContentType::UNSPECIFIED;
    image.timing_.flags = webrtc::VideoSendTiming::kInvalid;

    webrtc::CodecSpecificInfo info;
    info.codecType = CodecType(codec_);
    info.end_of_picture = true;
    info.scalability_mode = kHostScalabilityMode;
    if (codec_ == LKW_CODEC_VP8) {
      auto& vp8 = info.codecSpecific.VP8;
      vp8.nonReference = false;
      vp8.temporalIdx = webrtc::kNoTemporalIdx;
      vp8.layerSync = false;
      vp8.keyIdx = webrtc::kNoKeyIdx;
      vp8.useExplicitDependencies = false;
    } else if (codec_ == LKW_CODEC_H264) {
      auto& h264 = info.codecSpecific.H264;
      h264.packetization_mode = packetization_mode_;
      h264.temporal_idx = webrtc::kNoTemporalIdx;
      h264.base_layer_sync = false;
      h264.idr_frame = keyframe;
    }
    // A single-layer dependency structure, as libaom's AV1 wrapper produces
    // for L1T1: AV1 has no other way to describe frame dependencies, and it
    // gives VP8 and H.264 a valid dependency descriptor too.
    if (svc_) {
      std::vector<webrtc::ScalableVideoController::LayerFrameConfig> layers =
          svc_->NextFrameConfig(keyframe);
      if (!layers.empty()) {
        info.generic_frame_info = svc_->OnEncodeDone(layers.front());
        if (keyframe) {
          info.template_structure = svc_->DependencyStructure();
          info.template_structure->resolutions = {
              webrtc::RenderResolution(width, height)};
        }
      }
    }
    callback_->OnEncodedImage(image, &info);
    return LKW_OK;
  }

 private:
  const int codec_;
  const EncoderEntry entry_;
  const webrtc::H264PacketizationMode packetization_mode_;

  // Guards everything below; lk_encoder_deliver may come from any thread.
  std::mutex mutex_;
  void* host_ = nullptr;
  webrtc::EncodedImageCallback* callback_ = nullptr;
  std::unique_ptr<webrtc::ScalableVideoController> svc_;
  uint32_t width_ = 0;
  uint32_t height_ = 0;
  bool screen_ = false;
};

class HostVideoDecoder : public webrtc::VideoDecoder {
 public:
  HostVideoDecoder(int codec, const LkwDecoderCallbacks& callbacks)
      : codec_(codec), callbacks_(callbacks) {}

  ~HostVideoDecoder() override { Release(); }

  bool Configure(const Settings& /* settings */) override {
    Release();
    void* host = nullptr;
    int32_t rc = callbacks_.create(callbacks_.user, codec_,
                                   static_cast<void*>(this), &host);
    if (rc != 0 || host == nullptr) {
      RTC_LOG(LS_ERROR) << "Host decoder create failed (" << rc << ")";
      return false;
    }
    std::lock_guard<std::mutex> lock(mutex_);
    host_ = host;
    return true;
  }

  int32_t Decode(const webrtc::EncodedImage& image,
                 int64_t /* render_time_ms */) override {
    void* host;
    {
      std::lock_guard<std::mutex> lock(mutex_);
      host = host_;
    }
    if (!host)
      return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
    int32_t rc = callbacks_.decode(
        host, image.data(), image.size(), image.RtpTimestamp(),
        image.FrameType() == webrtc::VideoFrameType::kVideoFrameKey);
    return rc == 0 ? WEBRTC_VIDEO_CODEC_OK : WEBRTC_VIDEO_CODEC_ERROR;
  }

  int32_t RegisterDecodeCompleteCallback(
      webrtc::DecodedImageCallback* callback) override {
    std::lock_guard<std::mutex> lock(mutex_);
    callback_ = callback;
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Release() override {
    void* host;
    {
      std::lock_guard<std::mutex> lock(mutex_);
      host = host_;
      host_ = nullptr;
    }
    if (host)
      callbacks_.destroy(host);
    return WEBRTC_VIDEO_CODEC_OK;
  }

  DecoderInfo GetDecoderInfo() const override {
    DecoderInfo info;
    info.implementation_name = "HostVideoDecoder";
    return info;
  }

  const char* ImplementationName() const override { return "HostVideoDecoder"; }

  int32_t Deliver(const LkwI420Planes& p, uint32_t rtp_timestamp) {
    if (p.width == 0 || p.height == 0 || p.width > kMaxDimension ||
        p.height > kMaxDimension || !p.y || !p.u || !p.v ||
        p.stride_y < p.width || p.stride_u < (p.width + 1) / 2 ||
        p.stride_v < (p.width + 1) / 2) {
      return LKW_ERR_INVALID;
    }
    std::lock_guard<std::mutex> lock(mutex_);
    if (!host_ || !callback_)
      return LKW_ERR_INACTIVE;
    webrtc::scoped_refptr<webrtc::I420Buffer> buffer = webrtc::I420Buffer::Copy(
        p.width, p.height, p.y, p.stride_y, p.u, p.stride_u, p.v, p.stride_v);
    webrtc::VideoFrame frame = webrtc::VideoFrame::Builder()
                                   .set_video_frame_buffer(buffer)
                                   .set_rtp_timestamp(rtp_timestamp)
                                   .build();
    callback_->Decoded(frame, std::nullopt, std::nullopt);
    return LKW_OK;
  }

 private:
  const int codec_;
  const LkwDecoderCallbacks callbacks_;

  std::mutex mutex_;
  void* host_ = nullptr;
  webrtc::DecodedImageCallback* callback_ = nullptr;
};

}  // namespace

bool IsHostNativeBuffer(const webrtc::VideoFrameBuffer& buffer) {
  return buffer.type() == webrtc::VideoFrameBuffer::Type::kNative &&
         buffer.storage_representation() == kHostNativeRepresentation;
}

std::vector<webrtc::SdpVideoFormat>
HostVideoEncoderFactory::GetSupportedFormats() const {
  std::vector<webrtc::SdpVideoFormat> formats;
  for (int codec : Registry::Get().EncoderCodecs()) {
    auto f = EncoderFormats(codec);
    formats.insert(formats.end(), f.begin(), f.end());
  }
  return formats;
}

webrtc::VideoEncoderFactory::CodecSupport
HostVideoEncoderFactory::QueryCodecSupport(
    const webrtc::SdpVideoFormat& format,
    std::optional<std::string> scalability_mode) const {
  CodecSupport support;
  support.is_supported =
      format.IsCodecInList(GetSupportedFormats()) &&
      (!scalability_mode ||
       *scalability_mode == webrtc::ScalabilityModeToString(kHostScalabilityMode));
  return support;
}

std::unique_ptr<webrtc::VideoEncoder> HostVideoEncoderFactory::Create(
    const webrtc::Environment& /* env */,
    const webrtc::SdpVideoFormat& format) {
  const int codec = CodecFromFormat(format);
  std::optional<EncoderEntry> entry = Registry::Get().Encoder(codec);
  if (!entry)
    return nullptr;
  webrtc::H264PacketizationMode mode =
      webrtc::H264EncoderSettings::Parse(format).packetization_mode;
  RTC_LOG(LS_INFO) << "Creating host encoder " << entry->name << " for "
                   << format.ToString();
  return std::make_unique<HostVideoEncoder>(codec, std::move(*entry), mode);
}

std::vector<webrtc::SdpVideoFormat>
HostVideoDecoderFactory::GetSupportedFormats() const {
  std::vector<webrtc::SdpVideoFormat> formats;
  for (int codec : Registry::Get().DecoderCodecs()) {
    auto f = DecoderFormats(codec);
    formats.insert(formats.end(), f.begin(), f.end());
  }
  return formats;
}

std::unique_ptr<webrtc::VideoDecoder> HostVideoDecoderFactory::Create(
    const webrtc::Environment& /* env */,
    const webrtc::SdpVideoFormat& format) {
  const int codec = CodecFromFormat(format);
  std::optional<LkwDecoderCallbacks> callbacks = Registry::Get().Decoder(codec);
  if (!callbacks)
    return nullptr;
  RTC_LOG(LS_INFO) << "Creating host decoder for " << format.ToString();
  return std::make_unique<HostVideoDecoder>(codec, *callbacks);
}

}  // namespace livekit

using livekit::EncoderEntry;
using livekit::Registry;

extern "C" {

int32_t lkw_register_host_video_encoder(int32_t codec,
                                        const LkwEncoderCallbacks* callbacks,
                                        const LkwEncoderInfo* info) {
  if (!callbacks || !info || !callbacks->create || !callbacks->encode ||
      !callbacks->set_rates || !callbacks->destroy) {
    return LKW_ERR_INVALID;
  }
  if (!livekit::IsHostCodec(codec))
    return LKW_ERR_CODEC;
  EncoderEntry entry;
  entry.callbacks = *callbacks;
  entry.hardware = info->is_hardware_accelerated != 0;
  entry.native = info->supports_native_handle != 0;
  entry.alignment = info->requested_resolution_alignment;
  entry.name = info->implementation_name ? info->implementation_name
                                         : "HostVideoEncoder";
  Registry::Get().SetEncoder(codec, std::move(entry));
  return LKW_OK;
}

int32_t lkw_register_host_video_decoder(int32_t codec,
                                        const LkwDecoderCallbacks* callbacks) {
  if (!callbacks || !callbacks->create || !callbacks->decode ||
      !callbacks->destroy) {
    return LKW_ERR_INVALID;
  }
  if (!livekit::IsHostCodec(codec))
    return LKW_ERR_CODEC;
  Registry::Get().SetDecoder(codec, *callbacks);
  return LKW_OK;
}

void lkw_clear_host_video_codecs(void) {
  Registry::Get().Clear();
}

int32_t lkw_has_host_video_encoder(int32_t codec) {
  return Registry::Get().Encoder(codec).has_value() ? 1 : 0;
}

int32_t lkw_host_encoder_deliver(void* sink,
                                 const uint8_t* data,
                                 size_t len,
                                 const LkwEncodedInfo* info) {
  if (!sink || !data || len == 0 || !info)
    return LKW_ERR_INVALID;
  return static_cast<livekit::HostVideoEncoder*>(sink)->Deliver(data, len,
                                                                *info);
}

int32_t lkw_host_decoder_deliver(void* sink,
                                 const LkwI420Planes* frame,
                                 uint32_t rtp_timestamp) {
  if (!sink || !frame)
    return LKW_ERR_INVALID;
  return static_cast<livekit::HostVideoDecoder*>(sink)->Deliver(*frame,
                                                                rtp_timestamp);
}

void* lkw_new_host_native_buffer(int32_t codec,
                                 void* native_frame,
                                 uint32_t width,
                                 uint32_t height) {
  std::optional<EncoderEntry> entry = Registry::Get().Encoder(codec);
  if (!entry || !entry->callbacks.native_to_i420 ||
      !entry->callbacks.release_native || !native_frame || width == 0 ||
      height == 0 || width > livekit::kMaxDimension ||
      height > livekit::kMaxDimension) {
    return nullptr;
  }
  return new livekit::VideoFrameBuffer(
      webrtc::make_ref_counted<livekit::HostNativeBuffer>(
          entry->callbacks, native_frame, int(width), int(height)));
}

void lkw_disable_builtin_h264(void) {
  webrtc::DisableRtcUseH264();
}

}  // extern "C"
