# hdrkit

D3D11 pixel shaders and display queries for capturing an HDR Windows desktop. For an example of handling a display that switches between SDR and HDR mid-recording, see [clip's capture pipeline](https://github.com/zeo/clip/blob/6a935e4ca196c783a33dc92b3e0bdcd511cfe5f9/src/capture.rs#L300-L371).

With HDR on, the compositor hands you scRGB FP16: linear light where 1.0 is 80 nits and SDR white sits wherever the "SDR content brightness" slider put it. At 240 nits that's 3.0. Clip it straight to 8-bit and every SDR window comes out blown out. hdrkit reads the slider and the panel peak for one monitor, then turns frames into something an encoder or a PNG can take.

- `display(monitor)` gives `Display { hdr, sdr_white, peak }`. HDR means the output's color space is `RGB_FULL_G2084_NONE_P2020`. SDR white comes from `DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL`, and the peak is the driver's `MaxLuminance`.
- `Tonemap` maps scRGB to sRGB `B8G8R8A8_UNORM`. SDR content up to sRGB 231 (linear 0.8) comes back at its own 8-bit value. Above that, one gain per pixel bends the panel peak onto white, which keeps the hue of bright colors. Parameters come from the display and not the frame, so brightness never pumps between frames.
- `Pq` writes HDR10 into `P010`: BT.2020 primaries, the PQ curve in absolute nits, limited range, left chroma siting. Input is scRGB, or 8-bit sRGB placed at a white level you choose (BT.2408's reference white is 203 nits). It exists because the D3D11 video processor is allowed to refuse PQ output, and NVIDIA's does.
- `mastering(monitor)` gives the panel's primaries and luminance range for an HDR10 file's `mdcv` and `clli` boxes. If the driver's primaries are zero or out of range, it falls back to P3 D65.
- `Scaler` resamples into a letterboxed target with bilinear, area, Catmull-Rom bicubic or Lanczos-3. Every kernel except bilinear widens with the downscale ratio, so a 4:1 shrink averages detail where a fixed kernel would alias it.

`build.rs` compiles the shaders with the `d3dcompiler_47.dll` that ships with Windows and embeds the bytecode, so the library doesn't load the compiler and creating a converter compiles nothing. When the crate is built on another host, the shaders compile on first use instead.

## use

```toml
[dependencies]
hdrkit = { git = "https://github.com/zeo/hdrkit", rev = "<commit>" }
```

```rust
let display = hdrkit::display(monitor)?;
let mut tonemap = hdrkit::Tonemap::new(&device, display)?;
let sdr = tonemap.apply(&frame)?; // B8G8R8A8_UNORM, the size of frame, reused by the next call
```

When `display` returns something different, say after the SDR brightness slider moves, pass it to `tonemap.follow`. The curve lives in a constant buffer, so following a change compiles nothing and costs no frame.

Draws set pipeline state on the device's immediate context, including turning off any geometry shader, and don't restore it. Rebind what your own renderer needs before drawing again.

The API uses `windows` 0.62 types, and the crate re-exports that version as `hdrkit::windows`. Code on another `windows` version can share one device by passing it across with `Interface::into_raw` and `from_raw`, or do its capture in `hdrkit::windows` types.

## scaling passes

A resize normally runs as two separable passes through an FP16 texture. The scaler uses fewer where the result is the same:

- a 1:1 full-frame copy between matching BGRA8, RGBA8 or FP16 textures skips the shaders, as does an unscaled BGRA8 or RGBA8 window that is cropped, clipped or padded
- converting between BGRA8 and RGBA8 at 1:1 takes one pass and keeps alpha
- converting those formats to FP16 can take one pass with bilinear and area when the height stays the same, and with bicubic at 1:1
- halving both dimensions of an 8-bit frame takes one pass with bilinear or area
- a uniform 3:2 reduction of an 8-bit frame takes one pass with area
- bilinear takes one pass when both axes shrink and all four taps stay inside the content, for 8-bit input and FP16 to FP16

## memory

Textures are allocated on first use, so building a `Scaler` or a `Pq` ahead of time costs no texture memory. These calls give memory back, and the next `apply` allocates again:

| Call | Drops |
|---|---|
| `scaler.release_scratch()` | the texture between the two passes, for a short pause |
| `scaler.release_output()` | the output texture as well, for a longer one |
| `pq.release_targets()` | the P010 ring, when leaving HDR |
| `tonemap.release_target()` | the BGRA target, when leaving SDR |

At 3840×2160 a P010 target is 24,883,200 bytes and a BGRA target 33,177,600. Textures the encoder or caller still holds stay valid and still take space. Skip the last two calls if you switch modes rapidly or can't afford an allocation on resume.

The scaler also drops its scratch texture after 60 consecutive frames that didn't need it. When that texture would pass 4 MiB, it draws in up to four bands if that at least halves the size, with identical pixels. A 2560×1440 to 1920×1080 resize then needs 5.5 MiB instead of 21.1 MiB. Each extra band costs two draws and a wait.

For a small window in a larger capture texture, `tonemap.apply_content(&frame, (width, height))` converts only the top-left content. Changing the output size reallocates the target, so use `tonemap.apply(&frame)` during a continuous resize.

## edge cases

- A window panned fully offscreen, or a destination rounded down to zero, clears the output to opaque black.
- Reversed edges, coordinates outside D3D11 viewport bounds and widths over 16384 return `E_INVALIDARG` and leave the previous output as it was.

## test

```
cargo test
```

The shader tests run on WARP, so they need no GPU and pass on a headless CI runner. They check that SDR grey 128 survives the tonemap, the panel peak reaches 255, and a followed display draws the same as a tonemap built for it. They compare the PQ codes at 203 and 1000 nits against a separate ST 2084 implementation, require every filter to leave a frame untouched at 1:1, and require area to average one white column in four to a flat 64.

These print measurements on Windows:

| Command | Reports |
|---|---|
| `cargo test --release --test footprint -- --nocapture` | process memory, heap use and program creation time |
| `cargo test --release --test frame_footprint -- --nocapture` | memory of clip's HDR10 and H.264 pipelines at 1080p and 4K |
| `cargo test --release --test warp bilinear_1440p_to_1080p -- --nocapture --test-threads=1` | one-pass against two-pass FP16 bilinear |
| `cargo test --release --test warp benchmark_bilinear_4k -- --ignored --nocapture --test-threads=1` | the same from 4K |
| `cargo test --release --lib bands_match -- --nocapture --test-threads=1` | banded against full-height scaling |
| `cargo test --release --test warp mixed_outputs_match -- --nocapture --test-threads=1` | keeping against releasing targets across SDR and HDR switches |
| `cargo test --release --test warp benchmark_mixed_outputs_4k -- --ignored --nocapture --test-threads=1` | the same at 4K |

The comparisons also check that both paths give the same pixels. Times are wall times on WARP, not GPU timings, and no test fails for being slow. WARP keeps textures in system memory, so the private bytes include every target. For `frame_footprint`, set `HDRKIT_FOOTPRINT_ADAPTER=hardware` to run on the default GPU and read the video memory figure after each slash.

## limits

- Only an NVIDIA GPU and WARP have run it so far. AMD and Intel drivers are untested.
- Mastering values are whatever the driver reports. Some panels report BT.709 primaries, or a full-frame luminance equal to their peak.
- The tonemap clips wide-gamut colors channel by channel. It doesn't map them into the sRGB gamut.

## license

MIT or Apache-2.0, at your option.
