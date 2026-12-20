# Windows GPU-resident video playback

With libmpv 0.42 (client API 2.6) or newer supporting the Direct3D 11 render
API, RustTube can render video to a GPU texture and draw that texture in GPUI.
With hardware decoding enabled, it requests native d3d11va. Unsupported
codecs can still use software decoding in libmpv.

The playback device is created on GPUI's DXGI adapter. A separate immediate
context isolates libmpv from GUI rendering state. Each reusable BGRA texture has
a keyed mutex and shader-resource views on the playback and compositor devices.
Reference counts prevent reuse while the picture is retained by a scene, the
player, or a Shorts transition. The keyed mutex synchronizes GPU access between
devices. The pool is bounded, so an unavailable texture causes a missed frame
instead of an unbounded allocation or a blocked UI.

GPUI paints the shared resource with the existing image shader, preserving
clipping, scaling, rounded corners, opacity and overlays. Hardware-decoded
surfaces remain on the GPU; the display-sized BGRA frame is never read back to
the CPU or uploaded to the sprite atlas. GPU rendering and composition still
require GPU reads/writes. Decoder internals depend on drivers and libmpv.

Ambient mode and automatic aspect detection optionally use a GPU compute shader
to sample at most 256 pixels along the longer edge. Only that small BGRA
thumbnail is copied to staging memory, sampled asynchronously without waiting
on the GPU. With those features off, the playback path maps no video pixels.
Screenshots requested by the user continue to use mpv's screenshot commands.

If the D3D11 backend, shared textures or libmpv API are unavailable at startup,
RustTube keeps the existing software-rendering path. A running player's graphics failure switches to that path and resumes its stream
(or attempts to reconnect to live media). If a preview's GPU renderer fails,
the next preview uses software rendering. Other operating systems retain their
current render paths.

## Hardware smoke test

This ignored test requires Windows, libmpv 0.42+ in third_party/mpv, a working
D3D11 device and hardware support for the supplied codecs. From the repository
root, generate several six-second red 720p test clips with FFmpeg (such as
H.264, VP9 and AV1). Set RUSTTUBE_D3D11_TEST_CLIPS to their absolute paths
separated by semicolons.

    cargo test --release --locked native_decode_shared_texture -- --ignored --nocapture

The test verifies native decoding, GPU-backed RenderImage storage, correct
shared texture color on the compositor device, absence of CPU pixel buffers
with analysis off, the optional thumbnail, and preservation of old pictures
across a paused resize. The test deliberately reads one pixel to check rendering
correctness.

Also try normal playback, captions, ambient glow, aspect cropping, seek/pause,
fullscreen, PiP, Shorts transitions, hover previews and the hardware decoding
switch. For energy comparisons use the same video, codec, resolution, viewport,
display brightness, and battery-only power policy. Compare average watts over
multiple runs after playback stabilizes. Use Stats for nerds to verify the
decoder remains d3d11va.
