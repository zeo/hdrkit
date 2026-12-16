# hdrkit

D3D11 pixel shaders and display queries for capturing an HDR Windows desktop. For an example of handling a display that switches between SDR and HDR mid-recording, see [Clip’s capture pipeline](https://github.com/zeo/clip/blob/6a935e4ca196c783a33dc92b3e0bdcd511cfe5f9/src/capture.rs#L300-L371).

With HDR on, the compositor hands you scRGB FP16: linear light where 1.0 is 80 nits and SDR white sits wherever the "SDR content brightness" slider put it. At 240 nits that's 3.0. Clip it straight to 8-bit and every SDR window comes out blown out. hdrkit reads the slider and the panel peak for one monitor, then turns frames into something an encoder or a PNG can take.

- `display(monitor)` gives `Display { hdr, sdr_white, peak }`. HDR means the output's color space is `RGB_FULL_G2084_NONE_P2020`. SDR white comes from `DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL`, and the peak is the driver's `MaxLuminance`.
- `Tonemap` maps scRGB to sRGB `B8G8R8A8_UNORM`. SDR content up to sRGB 231 (linear 0.8) comes back at its own 8-bit value. Above that, one gain per pixel bends the panel peak onto white, which keeps the hue of bright colors. Parameters come from the display and not the frame, so brightness never pumps between frames.
- `Pq` writes HDR10 into `P010`: BT.2020 primaries, the PQ curve in absolute nits, limited range, left chroma siting. Input is scRGB, or 8-bit sRGB placed at a white level you choose (BT.2408's reference white is 203 nits). It exists because the D3D11 video processor is allowed to refuse PQ output, and NVIDIA's does.
- `mastering(monitor)` gives the panel's primaries and luminance range for an HDR10 file's `mdcv` and `clli` boxes. If the driver's primaries are zero or out of range, it falls back to P3 D65.
- `Scaler` resamples into a letterboxed target with bilinear, area, Catmull-Rom bicubic or Lanczos-3. Full-frame 1:1 copies of matching BGRA8/RGBA8 UNORM or scRGB FP16 textures reuse the scaler’s own output without a shader pass or an intermediate allocation. Unscaled matching BGRA8/RGBA8 UNORM windows can also skip both passes when cropped to their content, clipped at the target edges or padded with black. At 1:1, BGRA8 and RGBA8 UNORM can convert to each other in one shader pass, preserving alpha. When converting these formats to FP16, bilinear and area can use one pass if the height stays the same, and bicubic can do so at 1:1. Bilinear can also shrink 8-bit UNORM in one pass when both steps are odd integers (for example 3840x2160 to 1280x720), because each output pixel lands on a source pixel center. For FP16 output only the vertical step must be an odd integer. Bilinear and Area can halve both dimensions of an 8-bit UNORM frame in one pass (for example 3840x2160 to 1920x1080), keeping the horizontal FP16 rounding inside the shader. Area also handles uniform 3:2 reductions on 8-bit UNORM in one pass. Bilinear can use one pass whenever both axes shrink and all four taps stay inside the content, including nonuniform steps like 1366×768 to 1280×720. This works on 8-bit UNORM and FP16-to-FP16, keeping the two-pass tap order and horizontal FP16 rounding. Very small reductions that need edge clamping after rounding (such as 4096 to 4095) keep both passes. Lanczos retains both passes for FP16 conversion to preserve its rounding. Other resizes and format conversions run as two separable passes through an FP16 texture. Every kernel except bilinear widens with the downscale ratio, so a 4:1 shrink averages detail where a fixed kernel would alias it.

When a capture window grows taller or its letterbox widens, the scaler can reserve a few extra rows or columns. Both axes share one 64 KiB pixel allowance, and compact portrait crops get no extra padding. A failed reserve retries at the required size. Fixed-size sessions start without that extra space.

Tall portrait crops can use a shorter intermediate when it saves at least half the rows. Panning keeps the same allocation. If a later frame needs more rows without otherwise changing the intermediate size, the scaler expands once and keeps full-height intermediates until scratch is released. Resuming a portrait crop can use a compact window again, at the cost of one more allocation if it stretches again.

A two-pass resize whose intermediate would pass 4 MiB (512Ki FP16 pixels) draws both passes in up to four bands of output rows when that at least halves the intermediate, which then holds one band's source rows plus the filter's margins. Pixels are identical. A 2560×1440 to 1920×1080 resize keeps 377 of 1440 intermediate rows (5.5 MiB instead of 21.1 MiB), 1280×720 to 1920×1080 keeps 273 of 720 (4.0 instead of 10.5 MiB) and Lanczos from 3840×2160 to 1920×1080 keeps 561 of 2160 (8.2 instead of 31.6 MiB). Each extra band costs two draws and a wait before the intermediate is written again. Above that size, a frame that needs more rows draws in bands instead of expanding. A frame drawn from the scaler's own output keeps one full-height pass, because bands reread the source after the output is cleared.

For a smaller window in a larger capture texture, `tonemap.apply_content(&frame, (width, height))` converts just the top-left content without scaling. A 1920×1080 window in a 3840×2160 pool needs a quarter of the output pixels and BGRA storage. Each dimension is clamped to the source with a minimum of one pixel. Changing output dimensions reallocates the target; use `tonemap.apply(&frame)` for a fixed full-frame output during continuous resizing.

When capture pauses, `scaler.release_scratch()` drops the intermediate texture and both views without invalidating the current output. The next two-pass resize allocates scratch on demand. For a longer pause, `scaler.release_output()` also drops the output texture; a caller that still holds the last frame keeps it, and the next `apply` allocates a new output and returns that one from then on. A new scaler checks its size and format but allocates its output on the first frame, so constructing one ahead of time costs no texture. A fully offscreen pan or a destination rounded down to zero width or height clears the output to opaque black without drawing. One-pixel destinations still render. Reversed edges, coordinates outside D3D11 viewport bounds and widths over 16384 return `E_INVALIDARG` without changing the previous output. The scaler also releases unused scratch after 60 consecutive frames that only need a copy, a single pass or a clear. The driver may retain storage while submitted draws finish.

If you keep both converters across long output-mode switches, call `pq.release_targets()` when leaving HDR or `tonemap.release_target()` when leaving SDR. Both retain their shaders. At 3840×2160 the tightly packed payload is 24,883,200 bytes per P010 target and 33,177,600 bytes for BGRA. Encoder-held textures remain valid and still take space. Resuming allocates one target per call until the original ring is full, so skip this tradeoff for rapid switches or when you need allocation-free resume. A new `Pq` fills its ring the same way: it checks its size and that the device can draw P010, but allocates each target on the first conversion that reaches it, so a ring of six costs nothing until frames arrive and the first six conversions each allocate one target.

Shaders are compiled while the crate builds: `build.rs` calls the `d3dcompiler_47.dll` that ships with Windows and embeds the stripped DXBC, one fullscreen vertex shader plus separate pixel shaders for tonemapping, PQ and each filter. The library therefore neither imports nor loads the compiler, and creating a converter compiles nothing. Building on a non-Windows host falls back to compiling the same bytes on first use: unused reflection tables are stripped, concurrent first users share one successful compilation per program, and failed builds can retry. Either way, each object creates its own shaders and textures on the supplied device.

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

Shader draws set pipeline state on the device’s immediate context, including disabling any previous geometry shader. They do not save and restore the caller’s state. Rebind the state your own renderer needs before drawing again.

The API uses `windows` 0.62 types, and the crate re-exports that version as `hdrkit::windows`. Code on another `windows` version can share one device by passing it across with `Interface::into_raw` and `from_raw`. Or it can do its capture entirely in `hdrkit::windows` types.

## test

```
cargo test
```

The shader tests run on WARP, so they need no GPU and pass on a headless CI runner. They check that SDR grey 128 survives the tonemap, the panel peak reaches 255, and a followed display draws the same as a tonemap built for it. They compare the PQ codes at 203 and 1000 nits against a separate ST 2084 implementation, require every filter to leave a frame untouched at 1:1, and require area to average one white column in four to a flat 64.

To report process memory, Rust heap use and program creation time from a fresh process on Windows:

```
cargo test --release --test footprint -- --nocapture
```

To report the memory of Clip's HDR10 and H.264 pipelines at 1080p and 4K (constructed, first frame, steady state, paused, output released and dropped) on Windows:

```
cargo test --release --test frame_footprint -- --nocapture
```

WARP keeps textures in system memory, so these private bytes include every target. A hardware driver places most of them in video memory instead: set `HDRKIT_FOOTPRINT_ADAPTER=hardware` to run on the default GPU, and read the video memory figure printed after each slash.

To compare warm FP16 bilinear sessions on Windows:

```
cargo test --release --test warp bilinear_1440p_to_1080p -- --nocapture --test-threads=1
cargo test --release --test warp benchmark_bilinear_4k -- --ignored --nocapture --test-threads=1
```

The benchmark alternates direct and two-pass scaling to 1080p. An unused extra input mip forces the reference path; both sample the same mip-zero pixels. Each result is the median of seven four-frame batches, in microseconds. Submission measures the four calls alone. Completion includes submission and waiting for a D3D11 event. Upload, shader warmup, readback and byte comparison are outside both timers. The test checks scratch use and every output pixel, not a speed threshold. These are software-renderer wall times, not GPU timings.

To compare banded and full-height two-pass scaling of a 1440p scRGB capture into 1080p, and check every output pixel of both across filters, letterboxes, zoomed pans and upscales:

```
cargo test --release --lib bands_match -- --nocapture --test-threads=1
```

To compare retaining vs. releasing targets across SDR/HDR switches on Windows:

```
cargo test --release --test warp mixed_outputs_match -- --nocapture --test-threads=1
cargo test --release --test warp benchmark_mixed_outputs_4k -- --ignored --nocapture --test-threads=1
```

The regular 720p test and opt-in 4K run alternate policy order over five trials. Each warm session switches to SDR for eight scRGB frames, then to HDR for eight alternating sRGB and scRGB inputs. The medians include retirement and reallocation where applicable. Submission stops after the eighth frame; completion waits for a D3D11 event. Readback and byte comparisons of the final BGRA frame and both P010 input cases are outside the timers. These are WARP wall times, not hardware GPU measurements or performance thresholds.

At 1280×720, retaining the BGRA target and all four P010 targets needs 14,745,600 bytes of tightly packed output pixels. Releasing inactive targets leaves 3,686,400 in SDR or 11,059,200 in HDR after refill. This counts only the converter outputs, not the capture textures, driver overhead or any frames a caller keeps.

## limits

- Only an NVIDIA GPU and WARP have run it so far. AMD and Intel drivers are untested.
- Mastering values are whatever the driver reports. Some panels report BT.709 primaries, or a full-frame luminance equal to their peak.
- The tonemap clips wide-gamut colors channel by channel. It doesn't map them into the sRGB gamut.

## license

MIT or Apache-2.0, at your option.
