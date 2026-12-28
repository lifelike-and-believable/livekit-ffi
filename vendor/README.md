# Vendored LiveKit SDK crates

`livekit_ffi/Cargo.toml` replaces two crates of the LiveKit Rust SDK with the copies in this
directory through `[patch.crates-io]`:

| Directory | Crate | Version | crates.io checksum (sha256 of the `.crate`) |
| --- | --- | --- | --- |
| `webrtc-sys/` | `webrtc-sys` | 0.3.16 | `96fa109636ee0a2aeb84988208f266335ab7480dcdd2881234d795866773e529` |
| `libwebrtc/` | `libwebrtc` | 0.3.19 | `2621fee81c55f30be507744b6220b14fdbf5bf78f8f35919a77b66f5ab31a9dd` |

Both are the versions `livekit 0.7.24` pins. The first commit that added this directory holds
the published crate contents byte for byte (only cargo's `.cargo-ok` marker left out), so
`git diff <that commit> -- vendor/` shows exactly what we changed. Upstream source:
<https://github.com/livekit/rust-sdks> (`webrtc-sys/`, `libwebrtc/`, commit
`5556e98760b565844d831b18f628a206aa808716` per `.cargo_vcs_info.json`).

Both crates are Apache-2.0 (`license` in their `Cargo.toml`). The crates do not ship the licence
text, so it is in [`LICENSE-APACHE`](LICENSE-APACHE); `webrtc-sys/NOTICE.md` is upstream's notice.
Files we changed carry a "Modified by" note where the file has a licence header.

The prebuilt libwebrtc itself is not rebuilt or changed: these patches only add C++ and Rust code
around it.

## Patches

Each patch is one commit on top of the pristine import, so the series can be re-applied to a newer
SDK release with `git format-patch` / `git am`.

| # | Crate | Change | Why |
| --- | --- | --- | --- |
| 1 | webrtc-sys | `video_encoder_factory.cpp`: `QueryCodecSupport` asks the factory that would create the encoder before the built-in one. | Upstream asked only the built-in factory, so a codec only an added factory provides was reported unsupported. |
| 2 | webrtc-sys | New `host_video_codec.{h,cpp,rs}`: registry, `HostVideoEncoderFactory`/`HostVideoDecoderFactory` (first in `factories_`), encoder/decoder wrappers, host native buffer, `lkw_*` C interface. | Path B: encoders and decoders provided by the application (hardware encoders), including H.264 with no H.264 code in the library. |
| 3 | webrtc-sys | `video_track.cpp`: host native frames skip `NativeVideoSource`'s crop/scale. | The crop would convert the native frame to I420 on the capture thread instead of handing it to the host encoder. |
| 4 | libwebrtc | `NativeBuffer::from_host_frame`; `native::host_video_codec` re-export. | Lets `livekit_ffi` create host native frames and call the `lkw_*` interface. |
| 5 | webrtc-sys | `rtp_transceiver.{h,cpp}`, `peer_connection.cpp`: `set_codec_preferences` on a video transceiver lists the sender's other video codecs after the ones the caller gave. | The SDK offers only the requested codec. The LiveKit SFU takes its codec list for a connection from the first video m-section, so a second track with another codec was answered with, and sent as, the first track's codec. |
| 6 | webrtc-sys | `peer_connection.cpp`: the session description getters clone on the signaling thread. | Upstream cloned on the calling thread, where WebRTC may free the description at the same moment. The SDK reads descriptions whenever a connection resumes, so a network interruption could crash the process. |

## Updating

1. Replace the directory contents with the new published crate (`cargo download` or the
   extracted `.crate` from `~/.cargo/registry/src`), commit that alone.
2. Re-apply the patch series on top, resolving conflicts.
3. Update the table above and the version pins in `livekit_ffi/Cargo.toml`.
