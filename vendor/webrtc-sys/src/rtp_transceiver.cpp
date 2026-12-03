/*
 * Copyright 2025 LiveKit, Inc.
 * Modified by Lifelike & Believable, 2026: see vendor/README.md.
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

#include "livekit/rtp_transceiver.h"

#include <algorithm>

#include "absl/strings/match.h"
#include "api/peer_connection_interface.h"
#include "api/scoped_refptr.h"

namespace livekit {

webrtc::RtpTransceiverInit to_native_rtp_transceiver_init(
    RtpTransceiverInit init) {
  {
    webrtc::RtpTransceiverInit native{};
    native.direction =
        static_cast<webrtc::RtpTransceiverDirection>(init.direction);
    native.stream_ids = std::vector<std::string>(init.stream_ids.begin(),
                                                 init.stream_ids.end());
    for (auto encoding : init.send_encodings)
      native.send_encodings.push_back(
          to_native_rtp_encoding_paramters(encoding));
    return native;
  }
}

RtpTransceiver::RtpTransceiver(
    std::shared_ptr<RtcRuntime> rtc_runtime,
    webrtc::scoped_refptr<webrtc::RtpTransceiverInterface> transceiver,
    webrtc::scoped_refptr<webrtc::PeerConnectionInterface> peer_connection,
    webrtc::scoped_refptr<webrtc::PeerConnectionFactoryInterface> pc_factory)
    : rtc_runtime_(rtc_runtime),
      transceiver_(std::move(transceiver)),
      peer_connection_(std::move(peer_connection)),
      pc_factory_(std::move(pc_factory)) {}

MediaType RtpTransceiver::media_type() const {
  return static_cast<MediaType>(transceiver_->media_type());
}

rust::String RtpTransceiver::mid() const {
  // The error/Result is converted into an Option in Rust (Wait for Option
  // suport in cxx.rs) (value throws an error if there's no value)
  return transceiver_->mid().value();
}

std::shared_ptr<RtpSender> RtpTransceiver::sender() const {
  return std::make_shared<RtpSender>(rtc_runtime_, transceiver_->sender(),
                                     peer_connection_);
}

std::shared_ptr<RtpReceiver> RtpTransceiver::receiver() const {
  return std::make_shared<RtpReceiver>(rtc_runtime_, transceiver_->receiver(),
                                       peer_connection_);
}

bool RtpTransceiver::stopped() const {
  return transceiver_->stopped();
}

bool RtpTransceiver::stopping() const {
  return transceiver_->stopping();
}

RtpTransceiverDirection RtpTransceiver::direction() const {
  return static_cast<RtpTransceiverDirection>(transceiver_->direction());
}

void RtpTransceiver::set_direction(RtpTransceiverDirection direction) const {
  auto error = transceiver_->SetDirectionWithError(
      static_cast<webrtc::RtpTransceiverDirection>(direction));

  if (!error.ok()) {
    throw std::runtime_error(serialize_error(to_error(error)));
  }
}

RtpTransceiverDirection RtpTransceiver::current_direction() const {
  return static_cast<RtpTransceiverDirection>(
      transceiver_->current_direction().value());
}

RtpTransceiverDirection RtpTransceiver::fired_direction() const {
  return static_cast<RtpTransceiverDirection>(
      transceiver_->fired_direction().value());
}

void RtpTransceiver::stop_standard() const {
  auto error = transceiver_->StopStandard();
  if (!error.ok())
    throw std::runtime_error(serialize_error(to_error(error)));
}

void RtpTransceiver::set_codec_preferences(
    rust::Vec<RtpCodecCapability> codecs) const {
  std::vector<webrtc::RtpCodecCapability> std_codecs;

  for (auto codec : codecs)
    std_codecs.push_back(to_native_rtp_codec_capability(codec));

  // The caller lists only the codec it wants to send. Offer the sender's other
  // video codecs after it, as the browser SDKs do: the LiveKit SFU takes its
  // codec list for the whole connection from the first video m-section it
  // sees, and answers every later one from that list. With one codec per
  // offer, a second track with a different codec was answered with the first
  // track's codec and sent with it. The preferred codec stays first, so it is
  // still the one negotiated.
  std::vector<webrtc::RtpCodecCapability> extra;
  if (pc_factory_ && !std_codecs.empty() &&
      transceiver_->media_type() == webrtc::MediaType::VIDEO) {
    auto same = [](const webrtc::RtpCodecCapability& a,
                   const webrtc::RtpCodecCapability& b) {
      return a.kind == b.kind && a.clock_rate == b.clock_rate &&
             absl::EqualsIgnoreCase(a.name, b.name) &&
             a.parameters == b.parameters;
    };
    for (const auto& codec :
         pc_factory_->GetRtpSenderCapabilities(webrtc::MediaType::VIDEO)
             .codecs) {
      if (std::none_of(std_codecs.begin(), std_codecs.end(),
                       [&](const auto& c) { return same(c, codec); }))
        extra.push_back(codec);
    }
  }

  if (!extra.empty()) {
    auto all = std_codecs;
    all.insert(all.end(), extra.begin(), extra.end());
    if (transceiver_->SetCodecPreferences(all).ok())
      return;
    // The factory listed a codec this connection does not have (the host
    // codec registry changed between the two). Keep the ones it accepts.
    for (const auto& codec : extra) {
      std_codecs.push_back(codec);
      if (!transceiver_->SetCodecPreferences(std_codecs).ok())
        std_codecs.pop_back();
    }
  }

  auto error = transceiver_->SetCodecPreferences(std_codecs);
  if (!error.ok())
    throw std::runtime_error(serialize_error(to_error(error)));
}

rust::Vec<RtpCodecCapability> RtpTransceiver::codec_preferences() const {
  rust::Vec<RtpCodecCapability> rust;
  for (auto codec : transceiver_->codec_preferences())
    rust.push_back(to_rust_rtp_codec_capability(codec));

  return rust;
}

rust::Vec<RtpHeaderExtensionCapability>
RtpTransceiver::header_extensions_to_negotiate() const {
  rust::Vec<RtpHeaderExtensionCapability> rust;
  for (auto header : transceiver_->GetHeaderExtensionsToNegotiate())
    rust.push_back(to_rust_rtp_header_extension_capability(header));

  return rust;
}

rust::Vec<RtpHeaderExtensionCapability>
RtpTransceiver::negotiated_header_extensions() const {
  rust::Vec<RtpHeaderExtensionCapability> rust;
  for (auto header : transceiver_->GetNegotiatedHeaderExtensions())
    rust.push_back(to_rust_rtp_header_extension_capability(header));

  return rust;
}

void RtpTransceiver::set_header_extensions_to_negotiate(
    rust::Vec<RtpHeaderExtensionCapability> header_extensions_to_offer) const {
  std::vector<webrtc::RtpHeaderExtensionCapability> headers;

  for (auto header : header_extensions_to_offer)
    headers.push_back(to_native_rtp_header_extension_capability(header));

  auto error = transceiver_->SetHeaderExtensionsToNegotiate(headers);
  if (!error.ok())
    throw std::runtime_error(serialize_error(to_error(error)));
}

}  // namespace livekit
