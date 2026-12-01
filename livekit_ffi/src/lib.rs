//! Dispatch to the real LiveKit backend or a stub based on the `with_livekit` feature.

#[cfg(feature = "with_livekit")]
mod backend { pub use super::backend_livekit::*; }
#[cfg(not(feature = "with_livekit"))]
mod backend { pub use super::backend_stub::*; }

#[cfg(feature = "with_livekit")]
mod backend_livekit;
#[cfg(not(feature = "with_livekit"))]
mod backend_stub;
mod video_common;

pub use backend::*;
pub use video_common::{
    LkEncodedInfo, LkEncoderInfo, LkEncoderSettings, LkI420Planes, LkI420PlanesMut, LkVideoDecoderCallbacks,
    LkVideoEncoderCallbacks, LkVideoFrameI420, LkVideoStats, LkVideoTrackConfig,
};

/// See LK_ABI_VERSION in livekit_ffi.h.
#[no_mangle]
pub extern "C" fn lk_get_abi_version() -> u32 {
    video_common::LK_ABI_VERSION
}
