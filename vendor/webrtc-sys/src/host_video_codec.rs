// Copyright 2026 Lifelike & Believable.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Host video codecs: the C interface of `include/livekit/host_video_codec.h`.
//! Plain `extern "C"` (no cxx bridge) because the callbacks are C function
//! pointers supplied by the application.

use std::os::raw::c_void;

pub const CODEC_VP8: i32 = 1;
pub const CODEC_VP9: i32 = 2;
pub const CODEC_AV1: i32 = 3;
pub const CODEC_H264: i32 = 4;

pub const OK: i32 = 0;
pub const ERR_INVALID: i32 = 1;
pub const ERR_CODEC: i32 = 2;
pub const ERR_INACTIVE: i32 = 3;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct I420Planes {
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
#[derive(Clone, Copy)]
pub struct I420PlanesMut {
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
pub struct EncoderSettings {
    pub struct_size: u32,
    pub codec: i32,
    pub width: u32,
    pub height: u32,
    pub max_framerate: f64,
    pub start_bitrate_bps: u64,
    pub min_bitrate_bps: u64,
    pub max_bitrate_bps: u64,
    pub screen_content: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EncodedInfo {
    pub struct_size: u32,
    pub rtp_timestamp: u32,
    pub capture_time_us: i64,
    pub width: u32,
    pub height: u32,
    pub keyframe: i32,
    pub qp: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EncoderInfo {
    pub struct_size: u32,
    pub is_hardware_accelerated: i32,
    pub supports_native_handle: i32,
    pub requested_resolution_alignment: u32,
    pub implementation_name: *const std::os::raw::c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EncoderCallbacks {
    pub struct_size: u32,
    pub user: *mut c_void,
    pub create: Option<
        unsafe extern "C" fn(*mut c_void, *const EncoderSettings, *mut c_void, *mut *mut c_void) -> i32,
    >,
    pub encode: Option<
        unsafe extern "C" fn(*mut c_void, *mut c_void, *const I420Planes, u32, i64, i32) -> i32,
    >,
    pub set_rates: Option<unsafe extern "C" fn(*mut c_void, u64, f64)>,
    pub destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    pub native_to_i420: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *const I420PlanesMut) -> i32>,
    pub release_native: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DecoderCallbacks {
    pub struct_size: u32,
    pub user: *mut c_void,
    pub create: Option<unsafe extern "C" fn(*mut c_void, i32, *mut c_void, *mut *mut c_void) -> i32>,
    pub decode: Option<unsafe extern "C" fn(*mut c_void, *const u8, usize, u32, i32) -> i32>,
    pub destroy: Option<unsafe extern "C" fn(*mut c_void)>,
}

extern "C" {
    pub fn lkw_register_host_video_encoder(
        codec: i32,
        callbacks: *const EncoderCallbacks,
        info: *const EncoderInfo,
    ) -> i32;
    pub fn lkw_register_host_video_decoder(codec: i32, callbacks: *const DecoderCallbacks) -> i32;
    pub fn lkw_clear_host_video_codecs();
    pub fn lkw_has_host_video_encoder(codec: i32) -> i32;
    pub fn lkw_host_encoder_deliver(
        sink: *mut c_void,
        data: *const u8,
        len: usize,
        info: *const EncodedInfo,
    ) -> i32;
    pub fn lkw_host_decoder_deliver(sink: *mut c_void, frame: *const I420Planes, rtp_timestamp: u32) -> i32;
    /// Returns a heap-allocated `livekit::VideoFrameBuffer` (see
    /// `video_frame_buffer::ffi::VideoFrameBuffer`) or NULL.
    pub fn lkw_new_host_native_buffer(
        codec: i32,
        native_frame: *mut c_void,
        width: u32,
        height: u32,
    ) -> *mut c_void;
    pub fn lkw_disable_builtin_h264();
}
