# Test fixtures

Short real bitstreams that the host-codec tests (`backend_livekit.rs`, `e2e_host_codecs`) replay
through a fake host encoder. Each clip is a solid colour that differs from the frames the test
captures, so the colour that arrives shows which encoder's output was sent.

| File | Content | Decoded centre luma |
| --- | --- | --- |
| `red_320x240_vp8.ivf` | VP8, 60 frames, one keyframe, IVF container | 81 |
| `white_320x240_av1.obu` | AV1 (libaom), 60 temporal units, low-overhead OBU stream, one keyframe | 235 |
| `blue_320x240_cb.h264` | H.264 Constrained Baseline 3.1, Annex B, 60 pictures, IDR every 30, SPS/PPS before each IDR, no SEI | 41 |

They were made with ffmpeg 6 (libvpx, libaom, libx264). The H.264 clip is test data only. It is
never linked into `livekit_ffi`, and no H.264 encoder or decoder code ships in the library.

```sh
ffmpeg -f lavfi -i color=c=red:s=320x240:r=30 -frames:v 60 -pix_fmt yuv420p \
  -c:v libvpx -deadline realtime -cpu-used 8 -auto-alt-ref 0 -lag-in-frames 0 -g 1000 -b:v 200k \
  -f ivf red_320x240_vp8.ivf

ffmpeg -f lavfi -i color=c=white:s=320x240:r=30 -frames:v 60 -pix_fmt yuv420p \
  -c:v libaom-av1 -usage realtime -cpu-used 8 -lag-in-frames 0 -g 1000 -b:v 200k -row-mt 0 -tiles 1x1 \
  -f obu white_320x240_av1.obu

ffmpeg -f lavfi -i color=c=blue:s=320x240:r=30 -frames:v 60 -pix_fmt yuv420p \
  -c:v libx264 -profile:v baseline -level 3.1 -preset ultrafast -tune zerolatency -bf 0 -g 30 -threads 1 \
  -x264-params repeat-headers=1:sliced-threads=0 -bsf:v filter_units=remove_types=6 \
  -f h264 blue_320x240_cb.h264
```
