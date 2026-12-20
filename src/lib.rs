//! Pixel shaders for HDR screen capture on Windows: read a monitor's SDR white and peak, tonemap
//! scRGB frames to sRGB, write scRGB or sRGB frames as HDR10 P010, and resample with kernels that
//! widen with the downscale ratio.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(any(test, not(hdrkit_prebuilt)))]
use std::sync::Mutex;
use std::sync::OnceLock;

/// Every D3D11 type in this crate's API comes from this version of `windows`. Callers on another
/// version can pass interfaces across with `Interface::into_raw` and `from_raw`.
pub use windows;
#[cfg(any(test, not(hdrkit_prebuilt)))]
use windows::core::{s, PCSTR};
use windows::core::{Error, Interface, Result};
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, E_FAIL, E_INVALIDARG, E_OUTOFMEMORY, LUID, RECT, WIN32_ERROR,
};
#[cfg(any(test, not(hdrkit_prebuilt)))]
use windows::Win32::Graphics::Direct3D::Fxc::{
    D3DCompile, D3DStripShader, D3DCOMPILER_STRIP_REFLECTION_DATA, D3DCOMPILE_OPTIMIZATION_LEVEL3,
};
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
#[cfg(any(test, not(hdrkit_prebuilt)))]
use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D_SHADER_MACRO};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::HMONITOR;

/// scRGB 1.0 is defined as 80 nits
pub const SCRGB_WHITE: f32 = 80.0;

/// A monitor's brightness setup. The tonemap uses the fixed panel peak, so it never pumps with content.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Display {
    pub hdr: bool,
    /// nits that windows maps sdr white to, from the "sdr content brightness" slider
    pub sdr_white: f32,
    /// panel peak in nits as the driver reports it
    pub peak: f32,
}

/// Fails with `DXGI_ERROR_NOT_FOUND` when no adapter drives `monitor`. SDR white falls back to
/// 200 nits when the display config query fails, the panel peak to 1000 when the driver reports 0.
pub fn display(monitor: HMONITOR) -> Result<Display> {
    let desc = output(monitor)?;
    let hdr = desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
    let sdr_white = if hdr { sdr_white(&desc.DeviceName).unwrap_or(200.0) } else { SCRGB_WHITE };
    let peak = if desc.MaxLuminance > 0.0 { desc.MaxLuminance } else { 1000.0 };
    Ok(Display { hdr, sdr_white, peak: peak.max(sdr_white) })
}

/// What an hdr10 file states about the screen it was made on: the panel's own primaries, white
/// point and luminance range, with that peak standing in for the content light level too.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mastering {
    /// red, green, blue, then the white point, as CIE 1931 xy
    pub primaries: [[f32; 2]; 4],
    pub min: f32,
    pub max: f32,
    /// brightest frame average the panel holds, which stands in for MaxFALL
    pub average: f32,
}

/// DCI-P3 with a D65 white, what HDR10 is usually mastered on, for drivers that report no primaries
const P3_D65: [[f32; 2]; 4] = [[0.68, 0.32], [0.265, 0.69], [0.15, 0.06], [0.3127, 0.329]];

pub fn mastering(monitor: HMONITOR) -> Result<Mastering> {
    let desc = output(monitor)?;
    let reported = [desc.RedPrimary, desc.GreenPrimary, desc.BluePrimary, desc.WhitePoint];
    let primaries = if reported.iter().flatten().all(|&v| v > 0.0 && v < 1.0) { reported } else { P3_D65 };
    let max = if desc.MaxLuminance > 0.0 { desc.MaxLuminance } else { 1000.0 };
    let average = if desc.MaxFullFrameLuminance > 0.0 { desc.MaxFullFrameLuminance.min(max) } else { max };
    Ok(Mastering { primaries, min: desc.MinLuminance.clamp(0.0, max), max, average })
}

type OutputHint = Cell<Option<(HMONITOR, u32, u32)>>;

fn output(monitor: HMONITOR) -> Result<DXGI_OUTPUT_DESC1> {
    // Separate capture threads may follow different monitors. Retain no
    // DXGI interfaces or display settings between polls.
    thread_local! { static LAST: OutputHint = const { Cell::new(None) }; }
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        LAST.with(|hint| {
            find_output(
                monitor,
                hint,
                |a| factory.EnumAdapters1(a),
                |adapter, o| adapter.EnumOutputs(o),
                |output| output.cast::<IDXGIOutput6>()?.GetDesc1(),
            )
        })
    }
}

fn find_output<A, O>(
    monitor: HMONITOR,
    hint: &OutputHint,
    adapter_at: impl Fn(u32) -> Result<A>,
    output_at: impl Fn(&A, u32) -> Result<O>,
    describe: impl Fn(O) -> Result<DXGI_OUTPUT_DESC1>,
) -> Result<DXGI_OUTPUT_DESC1> {
    // The previous indices are just a suggested starting point. Check
    // identity on a fresh descriptor; any miss or error takes the normal
    // enumeration path, which also handles disconnection and reordering.
    if let Some((_, a, o)) = hint.get().filter(|last| last.0 == monitor) {
        let probe = adapter_at(a).and_then(|adapter| output_at(&adapter, o)).and_then(&describe);
        if let Ok(desc) = probe {
            if desc.Monitor == monitor {
                return Ok(desc);
            }
        }
        hint.set(None);
    }
    let mut a = 0;
    while let Ok(adapter) = adapter_at(a) {
        let mut o = 0;
        while let Ok(output) = output_at(&adapter, o) {
            let desc = describe(output)?;
            if desc.Monitor == monitor {
                // A primary display already takes just one probe.
                if (a, o) != (0, 0) && !monitor.0.is_null() {
                    hint.set(Some((monitor, a, o)));
                }
                return Ok(desc);
            }
            o += 1;
        }
        a += 1;
    }
    Err(Error::new(DXGI_ERROR_NOT_FOUND, "the monitor is not on any adapter"))
}

// A hint about buffer capacity only. Never reuse paths, monitor identities
// or brightness: any of those may change between capture ticks.
fn poll_paths<T>(
    large: &AtomicBool,
    mut sizes: impl FnMut() -> Option<(usize, usize)>,
    mut query: impl FnMut(
        &mut [DISPLAYCONFIG_PATH_INFO],
        &mut [DISPLAYCONFIG_MODE_INFO],
    ) -> std::result::Result<usize, WIN32_ERROR>,
    inspect: impl FnOnce(&[DISPLAYCONFIG_PATH_INFO]) -> Option<T>,
) -> Option<T> {
    let mut local_paths = [DISPLAYCONFIG_PATH_INFO::default(); 4];
    let mut local_modes = [DISPLAYCONFIG_MODE_INFO::default(); 8];
    let local = (local_paths.len(), local_modes.len());
    // Try stack space directly on ordinary desktops. Larger ones start
    // with an exact sizing call. Allow one retry after a measured size
    // in case a hotplug raced the query, as before.
    let was_large = large.load(Ordering::Relaxed);
    for attempt in usize::from(was_large)..=2 {
        let (n, m) = if attempt == 0 { local } else { sizes()? };
        let overflow = n > local.0 || m > local.1;
        let mut buffers;
        let (paths, modes) = if overflow {
            buffers = (vec![DISPLAYCONFIG_PATH_INFO::default(); n], vec![DISPLAYCONFIG_MODE_INFO::default(); m]);
            (&mut buffers.0[..], &mut buffers.1[..])
        } else {
            (&mut local_paths[..n], &mut local_modes[..m])
        };
        match query(paths, modes) {
            Ok(count) => {
                if overflow != was_large {
                    large.store(overflow, Ordering::Relaxed);
                }
                return inspect(paths.get(..count)?);
            }
            Err(ERROR_INSUFFICIENT_BUFFER) => continue,
            Err(_) => return None,
        }
    }
    None
}

fn sdr_white(device: &[u16; 32]) -> Option<f32> {
    let header = |kind, size: usize, adapter: LUID, id| DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: kind,
        size: size as u32,
        adapterId: adapter,
        id,
    };
    let inspect = |paths: &[DISPLAYCONFIG_PATH_INFO]| unsafe {
        paths.iter().find_map(|path| {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: header(
                    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>(),
                    path.sourceInfo.adapterId,
                    path.sourceInfo.id,
                ),
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut source.header) != 0
                || display_name(&source.viewGdiDeviceName) != display_name(device)
            {
                return None;
            }
            let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                header: header(
                    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                    size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>(),
                    path.targetInfo.adapterId,
                    path.targetInfo.id,
                ),
                ..Default::default()
            };
            // the level is in thousandths of scRGB white
            let nits = white_level(DisplayConfigGetDeviceInfo(&mut white.header), white.SDRWhiteLevel);
            nits.filter(|n| (SCRGB_WHITE..=10_000.0).contains(n))
        })
    };
    static LARGE: AtomicBool = AtomicBool::new(false);
    poll_paths(
        &LARGE,
        || unsafe {
            let (mut n, mut m) = (0, 0);
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut n, &mut m).ok().ok()?;
            Some((n as usize, m as usize))
        },
        |paths, modes| unsafe {
            let (mut n, mut m) = (paths.len() as u32, modes.len() as u32);
            let status =
                QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut n, paths.as_mut_ptr(), &mut m, modes.as_mut_ptr(), None);
            if status.is_ok() {
                Ok(n as usize)
            } else {
                Err(status)
            }
        },
        inspect,
    )
}

fn display_name(s: &[u16; 32]) -> &[u16] {
    &s[..s.iter().position(|&c| c == 0).unwrap_or(s.len())]
}

fn white_level(status: i32, level: u32) -> Option<f32> {
    (status == 0 && level > 0).then(|| level as f32 * SCRGB_WHITE / 1000.0)
}

#[cfg(any(test, not(hdrkit_prebuilt)))]
mod hlsl;
#[cfg(any(test, not(hdrkit_prebuilt)))]
use hlsl::*;

// Indices into the compiled programs, in hlsl::PROGRAMS order.
const TONEMAP_PROGRAM: usize = 0;
const PQ_PROGRAM: usize = 1;
const RESAMPLE_PROGRAM: usize = 2;

// The build script compiles every shader with the d3dcompiler_47.dll that
// ships with Windows, so the library neither imports nor loads it. The
// bytes are the same stripped DXBC that a run-time compilation caches.
#[cfg(hdrkit_prebuilt)]
mod prebuilt {
    include!(concat!(env!("OUT_DIR"), "/shaders.rs"));
}

/// The shared fullscreen vertex shader and one program's pixel shaders, in entry order.
type Code<P> = (&'static [u8], &'static [P]);

#[cfg(hdrkit_prebuilt)]
fn program_code(program: usize) -> Result<Code<&'static [u8]>> {
    Ok((prebuilt::VERTEX, prebuilt::PIXELS[program]))
}

// Without a Windows build host, compile on first use instead.
#[cfg(not(hdrkit_prebuilt))]
fn program_code(program: usize) -> Result<Code<Box<[u8]>>> {
    static CODE: [Compilation<Bytecode>; PROGRAMS.len()] = [const { Compilation::new() }; PROGRAMS.len()];
    let code = CODE[program].get(|| Bytecode::new(program))?;
    Ok((code.vertex, &code.pixels))
}

/// How frames are resampled to the encode size. Every kernel but bilinear widens with the
/// downscale ratio, so detail averages out instead of aliasing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    Bilinear,
    Area,
    Bicubic,
    Lanczos,
}

impl Filter {
    pub fn named(name: &str) -> Option<Self> {
        [("Bilinear", Self::Bilinear), ("Area", Self::Area), ("Bicubic", Self::Bicubic), ("Lanczos", Self::Lanczos)]
            .into_iter()
            .find_map(|(label, filter)| label.eq_ignore_ascii_case(name).then_some(filter))
    }

    // With an odd integer step, (pixel + 0.5) * step is a texel center.
    // Bilinear then selects that texel; the wider kernels still blend.
    fn selects_center(self, input: u32, output: u32) -> bool {
        input == output
            || (self == Self::Bilinear && output > 0 && input.is_multiple_of(output) && input / output % 2 == 1)
    }

    // Each axis touches just two texels per output with no edge clamping.
    fn box_scale(self, source: (u32, u32), dest: (u32, u32), from: DXGI_FORMAT, to: DXGI_FORMAT) -> Option<(f32, f32)> {
        if !matches!(self, Self::Bilinear | Self::Area) || source.0 <= dest.0 || source.1 <= dest.1 {
            return None;
        }
        let fits = |n, d| dest.1 * n == source.1 * d && dest.0 * n == source.0 * d;
        // Keep common ratios division-free. Area needs the exact footprint.
        if fits(2, 1) {
            return Some((2.0, 2.0));
        }
        if fits(3, 2) {
            return Some((1.5, 1.5));
        }
        if self != Self::Bilinear {
            // Exactly two positive Area overlaps on each axis. These dyadic steps
            // have exact texel edges through 16K. Keep nonfinite scRGB inputs
            // on the general filter: a skipped zero-weight tap can carry NaN.
            if !matches!(from, DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM) {
                return None;
            }
            let step = |input: u32, output: u32| {
                let extra = input - output;
                if 4 * extra == output {
                    Some(1.25)
                } else {
                    (8 * extra == output).then_some(1.125)
                }
            };
            return step(source.0, dest.0).zip(step(source.1, dest.1));
        }
        if fits(4, 3) {
            return Some((4.0 / 3.0, 4.0 / 3.0));
        }
        // Keep the cheaper horizontal-only path when the vertical step
        // selects UNORM texel centers and no second rounding is needed.
        if from != DXGI_FORMAT_R16G16B16A16_FLOAT
            && self.selects_center(source.1, dest.1)
            && (to == DXGI_FORMAT_R16G16B16A16_FLOAT || self.selects_center(source.0, dest.0))
        {
            return None;
        }
        // Each axis can use its own step. The first center is at least
        // 0.5. Near 1:1, the last center can round onto the last texel
        // (e.g. 4096 to 4095); the next tap would need edge clamping,
        // even at zero weight for FP16 infinities. Fall back in that case.
        let step = |input: u32, output: u32| {
            let k = input as f32 / output as f32;
            let last = (output as f32 - 0.5) * k;
            (last < input as f32 - 0.5).then_some(k)
        };
        step(source.0, dest.0).zip(step(source.1, dest.1))
    }

    fn area_taps(self, scale: f32, format: DXGI_FORMAT) -> f32 {
        if self != Filter::Area || scale <= 1.0 {
            return 0.0;
        }
        let fraction = scale.fract();
        if fraction == 0.0 {
            return scale;
        }
        // Skip fractional zero weights only on finite inputs (0 * infinity is NaN).
        if !matches!(format, DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM) {
            return 0.0;
        }
        // At n + 1/q, the last phase starts (q-1)/q into a texel, so every
        // footprint spans n+1 texels. Limit q to powers of two through 512:
        // half steps of 1/1024 are still exact in f32 up to the 16K texture limit.
        let units = fraction * 512.0;
        if units.fract() == 0.0 && (units as u32).is_power_of_two() {
            scale.ceil()
        } else {
            0.0
        }
    }
}

struct Scratch {
    input: ID3D11ShaderResourceView,
    target: ID3D11RenderTargetView,
    // Optional so a failed buffer allocation can use the original upload path.
    vertical: Option<DrawConstants<8>>,
}

/// Resamples the content of a frame into a rect of a fixed size target, black around it.
/// Resizing normally uses two separable passes through an intermediate texture. Above 4 MiB
/// the passes can run in up to four bands of output rows that share a shorter intermediate.
pub struct Scaler {
    filter: Filter,
    format: DXGI_FORMAT,
    program: Program,
    pass: DrawConstants<8>,
    // Created by the first frame that draws and again after `release_output`.
    output: Option<(ID3D11Texture2D, ID3D11RenderTargetView)>,
    size: (u32, u32),
    // Both views keep the private scratch texture alive. Never cache an
    // external source view: capture pools must be free to recycle frames.
    middle: Option<Scratch>,
    // A direct blit may retire the texture but keep its intended replacement
    // size. A later resize can still use the same few rows of slack.
    capacity: (u32, u32),
    // A tall crop can back the logical size with fewer rows (D3D11 limit: 16K).
    middle_rows: u16,
    expanded: bool,
    direct_frames: u8,
}

// Keep negative origins and partial clipping. The scaler can draw one
// pixel; P010 needs a complete chroma sample on each axis.
fn viewport_extent(dest: RECT, minimum: i32) -> Option<(i32, i32)> {
    let span = |start: i32, end: i32| {
        let length = end.checked_sub(start)?;
        (start >= D3D11_VIEWPORT_BOUNDS_MIN && end <= D3D11_VIEWPORT_BOUNDS_MAX as i32 && length >= minimum)
            .then_some(length)
    };
    span(dest.left, dest.right).zip(span(dest.top, dest.bottom))
}

fn scaler_extent(dest: RECT) -> Result<(u32, u32)> {
    // A wide scratch texture would fail creation. The vertical pass
    // needs no destination-height texture, so don't cap valid tall pans.
    viewport_extent(dest, 0)
        .map(|(width, height)| (width as u32, height as u32))
        .filter(|&(width, _)| width <= D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION)
        .ok_or_else(|| Error::new(E_INVALIDARG, "Invalid scaler destination: check viewport bounds and dimensions"))
}

impl Scaler {
    pub fn new(device: &ID3D11Device, filter: Filter, size: (u32, u32), format: DXGI_FORMAT) -> Result<Self> {
        let program = Program::new(device, program_code(RESAMPLE_PROGRAM + filter as usize)?)?;
        // Reject an unusable size or format now, but allocate the output on
        // first use: without an output pointer D3D11 only validates the
        // description. That check skips the feature level's size limit, which
        // is 16384 for every level that runs these shaders.
        let limit = D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION;
        if size.0 > limit || size.1 > limit {
            return Err(Error::new(E_INVALIDARG, "Scaler output is larger than 16384 pixels"));
        }
        unsafe { device.CreateTexture2D(&texture_desc(size, format), None, None)? };
        Ok(Self {
            filter,
            format,
            program,
            pass: DrawConstants::new(device)?,
            output: None,
            size,
            middle: None,
            capacity: (0, 0),
            middle_rows: 0,
            expanded: false,
            direct_frames: 0,
        })
    }

    /// Drop the intermediate texture and its views when pausing capture.
    /// Returns whether there was a texture to release. The current output
    /// stays valid; only a later two-pass resize needs to allocate again.
    /// A resumed portrait crop can use a compact window even if an earlier
    /// stretch needed all source rows.
    pub fn release_scratch(&mut self) -> bool {
        self.expanded = false;
        self.middle.take().is_some()
    }

    /// Drop the output texture and its view, for example during a long pause.
    /// Returns whether there was an output to release. Textures returned
    /// earlier stay valid for whoever holds them. The next `apply` allocates
    /// a new output, which it returns from then on, and can fail if that
    /// allocation fails. With `release_scratch` this releases every texture
    /// the scaler owns; only its shaders and constant buffers remain.
    pub fn release_output(&mut self) -> bool {
        self.output.take().is_some()
    }

    // Only called once the input is known to be usable.
    fn ensure_output(&mut self) -> Result<()> {
        if self.output.is_none() {
            let texture = texture(&self.program.device, self.size, self.format)?;
            let view = view(&self.program.device, &texture, self.format)?;
            self.output = Some((texture, view));
        }
        Ok(())
    }

    // Keep scratch for short switches, but retire it after sustained
    // copies, one-pass draws or pans that only need the black background.
    fn finish_direct(&mut self) -> ID3D11Texture2D {
        // A smaller direct frame may have evicted the texture already.
        // Still age out the full-height hint after a sustained switch.
        if self.middle.is_some() || self.expanded {
            self.direct_frames += 1;
            if self.direct_frames == 60 {
                self.release_scratch();
            }
        }
        self.output.as_ref().expect("drawn").0.clone()
    }

    /// Scales the `content` region of `source` into `dest` of the output and returns the output,
    /// which the next call draws over. The first call, and the first after `release_output`,
    /// allocates the output. Negative origins and partial clipping
    /// are allowed. A zero width or height clears the output to opaque black.
    /// Reversed rectangles, edges outside D3D11 viewport bounds and widths
    /// above 16384 return `E_INVALIDARG` without drawing.
    pub fn apply(&mut self, source: &ID3D11Texture2D, content: (u32, u32), dest: RECT) -> Result<ID3D11Texture2D> {
        let extent = scaler_extent(dest)?;
        // A minimized or thin letterbox can round down to zero. Like an
        // offscreen pan, validate the input and clear every time: the caller
        // may have modified the previous output. Never synthesize a strip.
        if outside_target(dest, self.size) || extent.0 == 0 || extent.1 == 0 {
            self.program.input_view(source)?;
            self.ensure_output()?;
            let view = &self.output.as_ref().expect("created").1;
            let lock = self.program.context_lock()?;
            unsafe {
                lock.Enter();
                self.program.context.ClearRenderTargetView(view, &[0.0, 0.0, 0.0, 1.0]);
                lock.Leave();
            }
            return Ok(self.finish_direct());
        }
        let desc = description(source);
        let size = (desc.Width, desc.Height);
        let content = (content.0.clamp(1, size.0), content.1.clamp(1, size.1));
        if self.output.as_ref().is_none_or(|(output, _)| source != output) {
            let scale = self.filter.box_scale(content, extent, desc.Format, self.format);
            if (scale.is_some() || self.filter.selects_center(content.1, extent.1))
                && self.blit_single(source, &desc, content, dest, extent, scale)?
            {
                return Ok(self.finish_direct());
            }
        }
        // An unreadable resize must not replace a usable intermediate,
        // expand a compact crop or interrupt retirement after direct draws.
        let input = self.program.input_view(source)?;
        self.ensure_output()?;
        self.direct_frames = 0;
        let (output, target_view) = self.output.as_ref().expect("created");
        let target = &self.size;
        // Render only a target-width window (rounded to a pixel pair). Pan by shifting
        // the sample origin, not by reallocating, and keep the original sampling scale.
        let width = extent.0.min(target.0.next_multiple_of(2));
        // The two offsets sum to dest.left and keep visible columns inside the window.
        let shift = dest.left.clamp(-((extent.0 - width) as i32), 0);
        let between = (width, content.1);
        let capacity = if middle_fits(self.capacity, between) { self.capacity } else { between };
        let (first, rows) = horizontal_rows(content.1, dest, target.1);
        // bands reread the source after the output is cleared, so a frame
        // drawn from the output itself keeps one full-height pass
        let shown = (dest.bottom.min(target.1 as i32) - dest.top.max(0)) as u32;
        let bandable = extent.1 <= D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION && source != output;
        let bands_fit = |scratch: u32| {
            let band = band_height(content.1, extent.1, scratch);
            bandable && band > 0 && shown.div_ceil(band) <= MAX_BANDS
        };
        if self.middle.is_some()
            && self.capacity == capacity
            && rows > u32::from(self.middle_rows)
            && !(texels(capacity) > u64::from(BAND_TEXELS) && bands_fit(u32::from(self.middle_rows)))
        {
            // A stretch or a wider source can outgrow the window. Retire
            // it first and expand only once until scratch is released.
            self.middle = None;
            self.expanded = true;
        }
        if self.middle.is_none() || self.capacity != capacity {
            let mut height = if self.expanded {
                capacity.1
            } else {
                scratch_rows(capacity, desc.Width, extent.1, target.1).max(rows)
            };
            if bandable && texels((capacity.0, height)) > u64::from(BAND_TEXELS) {
                let budget = band_height(content.1, extent.1, BAND_TEXELS / capacity.0);
                let band = band_rows(content.1, extent.1, budget.max(shown.div_ceil(MAX_BANDS)));
                if band <= height / 2 {
                    height = band;
                }
            }
            // Reserve only between live, full-height intermediates. Keep
            // both ends of a compact portrait transition exact.
            let previous =
                (self.middle.is_some() && u32::from(self.middle_rows) == self.capacity.1 && height == capacity.1)
                    .then_some(self.capacity);
            let (size, (view, input)) =
                allocate_scratch((capacity.0, height), previous, target.0.next_multiple_of(2), |size| {
                    let texture = texture(&self.program.device, size, DXGI_FORMAT_R16G16B16A16_FLOAT)?;
                    let view = view(&self.program.device, &texture, DXGI_FORMAT_R16G16B16A16_FLOAT)?;
                    Ok((view, self.program.input_view(&texture)?))
                })?;
            // Each axis can keep its own constants across frames. Move the
            // vertical buffer on resize, but retire it along with scratch.
            let vertical = match self.middle.take() {
                Some(previous) => previous.vertical,
                None => DrawConstants::new(&self.program.device).ok(),
            };
            self.middle = Some(Scratch { input, target: view, vertical });
            self.capacity = (size.0, capacity.1.max(size.1));
            self.middle_rows = size.1 as u16;
        }
        let middle = self.middle.as_mut().expect("created");
        let scratch = u32::from(self.middle_rows);
        let taps = |scale| self.filter.area_taps(scale, desc.Format);
        let sx = content.0 as f32 / extent.0 as f32;
        let sy = content.1 as f32 / extent.1 as f32;
        let (across_taps, down_taps) = (taps(sx), taps(sy));
        let left = dest.left - shift;
        let (start, columns) = horizontal_columns(left, width, target.0);
        let mut clear = !covers_target(dest, *target);
        // filter source rows first..first + rows into scratch rows from first - origin,
        // then draw the output rows that `rect` covers from them
        let mut draw = |first: u32, rows: u32, origin: u32, rect: D3D11_VIEWPORT| {
            let visible = viewport(start, (first - origin) as i32, (columns, rows));
            let offset = -(origin as f32);
            let across = [shift as f32, offset, sx, 1.0, 1.0, 0.0, content.0 as f32, across_taps];
            let down = [left as f32, dest.top as f32, sy, offset, 0.0, 1.0, content.1 as f32, down_taps];
            self.program.draw_view(input.clone(), |c| self.pass.bind(c, across), &[(0, &middle.target, visible)])?;
            let setup = |c: &ID3D11DeviceContext| unsafe {
                if std::mem::take(&mut clear) {
                    c.ClearRenderTargetView(target_view, &[0.0, 0.0, 0.0, 1.0]);
                }
                middle.vertical.as_mut().unwrap_or(&mut self.pass).bind(c, down);
            };
            self.program.draw_view(middle.input.clone(), setup, &[(0, target_view, rect)])
        };
        if rows <= scratch {
            let origin = if scratch < content.1 { first } else { 0 };
            draw(first, rows, origin, viewport(dest.left, dest.top, extent))?;
        } else {
            // each band is a pan of the destination onto band-high output rows
            let band = band_height(content.1, extent.1, scratch) as i32;
            let bottom = dest.bottom.min(target.1 as i32);
            for top in (dest.top.max(0)..bottom).step_by(band as usize) {
                let height = band.min(bottom - top) as u32;
                let pan = RECT { top: dest.top - top, bottom: dest.bottom - top, ..dest };
                let (first, rows) = horizontal_rows(content.1, pan, height);
                debug_assert!(rows <= scratch);
                draw(first, rows, first, viewport(dest.left, top, (extent.0, height)))?;
            }
        }
        Ok(output.clone())
    }

    // Handle a single source row or an exact 2x2 box without an intermediate.
    fn blit_single(
        &mut self,
        source: &ID3D11Texture2D,
        src: &D3D11_TEXTURE2D_DESC,
        content: (u32, u32),
        dest: RECT,
        (width, height): (u32, u32),
        box_scale: Option<(f32, f32)>,
    ) -> Result<bool> {
        // The output's creation parameters never change. Only the caller's
        // frame needs a per-call descriptor query.
        let dst = texture_desc(self.size, self.format);
        let resize = (width, height) != content;
        if resize && box_scale.is_none() {
            // Direct FP16 output preserves horizontal rounding. For UNORM8
            // require exact centers on both axes: each byte survives the
            // usual FP16 round trip, but a filtered value may round differently.
            let exact = if dst.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                src.Format != dst.Format && matches!(self.filter, Filter::Area | Filter::Bilinear)
            } else {
                self.filter.selects_center(content.0, width)
            };
            if !exact {
                return Ok(false);
            }
        }
        // A draw clips automatically. A copy needs the intersection in both coordinate spaces.
        let target = RECT { left: 0, top: 0, right: dst.Width as i32, bottom: dst.Height as i32 };
        let visible = RECT {
            left: dest.left.max(0),
            top: dest.top.max(0),
            right: dest.right.min(target.right),
            bottom: dest.bottom.min(target.bottom),
        };
        let clipped = visible != dest;
        let fills = visible == target;
        let whole = !resize && !clipped && fills && content == (src.Width, src.Height);
        let allow_fp16 =
            whole || box_scale == Some((2.0, 2.0)) || (self.filter == Filter::Bilinear && box_scale.is_some());
        if visible.left >= visible.right
            || visible.top >= visible.bottom
            || !can_blit(src, &dst, allow_fp16, self.filter)
            || unsafe { source.GetDevice()? } != self.program.device
        {
            return Ok(false);
        }
        let between = (width.min(dst.Width.next_multiple_of(2)), content.1);
        if resize || src.Format != dst.Format {
            let (sx, sy, taps) = if let Some((sx, sy)) = box_scale {
                let even = |k: f32| {
                    let integer = k as u32;
                    integer.is_multiple_of(2) && k == integer as f32
                };
                (sx, sy, if even(sx) && even(sy) { -1.0 } else { -2.0 })
            } else if resize {
                let sx = content.0 as f32 / width as f32;
                (sx, content.1 as f32 / height as f32, self.filter.area_taps(sx, src.Format))
            } else {
                (1.0, 1.0, 1.0)
            };
            let input = self.program.input_view(source)?;
            self.ensure_output()?;
            let view = &self.output.as_ref().expect("created").1;
            let setup = |c: &ID3D11DeviceContext| unsafe {
                if !fills {
                    c.ClearRenderTargetView(view, &[0.0, 0.0, 0.0, 1.0]);
                }
                // A draw clips to the target, but sampling still starts at the
                // original destination offset. Area needs just one tap at 1:1.
                let mut values = [dest.left as f32, dest.top as f32, sx, sy, 1.0, 0.0, content.0 as f32, taps];
                if self.filter == Filter::Area && box_scale.is_some() {
                    values[0] += 0.5;
                    values[1] += 0.5;
                }
                self.pass.bind(c, values);
            };
            let dest_view = viewport(dest.left, dest.top, (width, height));
            self.program.draw_view(input, setup, &[(0, view, dest_view)])?;
            // Don't allocate a replacement just to convert this frame.
            if (resize || clipped || self.capacity != (0, 0)) && !middle_fits(self.capacity, between) {
                self.middle = None;
                self.capacity = between;
            }
            return Ok(true);
        }
        self.ensure_output()?;
        let (output, view) = self.output.as_ref().expect("created");
        let c = &self.program.context;
        unsafe {
            let lock = self.program.context_lock()?;
            lock.Enter();
            if whole {
                c.CopyResource(output, source);
            } else {
                if !fills {
                    c.ClearRenderTargetView(view, &[0.0, 0.0, 0.0, 1.0]);
                }
                // Copies only reach here when dest spans exactly content. Subtracting its origin from
                // any edge of the nonempty intersection stays within the source content.
                let region = D3D11_BOX {
                    left: (visible.left - dest.left) as u32,
                    top: (visible.top - dest.top) as u32,
                    right: (visible.right - dest.left) as u32,
                    bottom: (visible.bottom - dest.top) as u32,
                    back: 1,
                    ..Default::default()
                };
                c.CopySubresourceRegion(
                    output,
                    0,
                    visible.left as u32,
                    visible.top as u32,
                    0,
                    source,
                    0,
                    Some(&region),
                );
            }
            lock.Leave();
        }
        if clipped && middle_oversized(self.capacity, content) {
            self.middle = None;
            self.capacity = between;
        }
        Ok(true)
    }
}

// Cover pans and aspect-preserving zooms on the same input. A reuse
// keeps destination width times source height within SPARE_TEXELS of
// the logical area (or larger). Dividing by the full input width gives
// a lower bound on zoom height. Allow two pixels of rounding per axis.
fn scratch_rows(size: (u32, u32), source_width: u32, height: u32, target: u32) -> u32 {
    let (width, source) = size;
    let limit = D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION;
    if height <= target + 6 || height > limit || width > limit {
        return source;
    }
    let area = (width * source).saturating_sub(SPARE_TEXELS + 2 * source);
    let shortest = (area / source_width).saturating_sub(2);
    if shortest <= target + 6 || height < shortest {
        return source;
    }
    // Both skip margins below cost at most six output rows, eight source
    // rows and one row from flooring both ends separately.
    let rows = ((target + 6) * source).div_ceil(shortest) + 9;
    if rows * 2 <= source {
        rows
    } else {
        source
    }
}

// The vertical pass reads one scratch column per visible output column,
// even for wide kernels. Clip the viewport, not the sampling origin or
// allocation: panning must preserve both the filter phase and reuse.
fn horizontal_columns(left: i32, width: u32, target: u32) -> (i32, u32) {
    // Width and target fit a D3D11 texture. Keep a valid viewport even
    // when the entire image is offscreen, including extreme offsets.
    if left >= target as i32 || left <= -(width as i32) {
        return (0, 1);
    }
    let start = (-left).max(0);
    let end = (target as i32 - left).min(width as i32);
    (start, (end - start) as u32)
}

// Find the absolute source rows that the vertical filter can read.
fn horizontal_rows(source: u32, dest: RECT, target_height: u32) -> (u32, u32) {
    let target = target_height as i32;
    let height = dest.bottom.abs_diff(dest.top);
    if (dest.top >= 0 && dest.bottom <= target)
        || dest.top >= dest.bottom
        || height > D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION
    {
        return (0, source);
    }
    // A fully hidden pan needs no samples. Keep one valid row instead of
    // growing a compact window just to clear the output.
    if dest.top >= target || dest.bottom <= 0 {
        return (0, 1);
    }
    // Lanczos is widest: three output pixels when shrinking or three source
    // texels when growing. Keep both margins plus a texel for float rounding.
    let skip = |pixels: u32| (pixels.saturating_sub(3) * source / height).saturating_sub(4);
    let first = skip(dest.top.min(0).unsigned_abs());
    let last = skip((dest.bottom - target).max(0) as u32);
    (first, source - first - last)
}

// Both passes use only the active viewport, including the vertical shader's explicit
// texel limits. Absorb small capture-size changes but don't pin a large old scratch texture.
fn middle_fits(capacity: (u32, u32), active: (u32, u32)) -> bool {
    active.0 <= capacity.0 && active.1 <= capacity.1 && !middle_oversized(capacity, active)
}

// 64 KiB of RGBA16F covers four 1920-wide rows or two at 3840.
const SPARE_TEXELS: u32 = 64 * 1024 / 8;

// A window can grow by one row or a pair of letterbox columns per frame.
// Only reserve when the other axis is an exact fit: both axes share one
// 64 KiB allowance. A failed reserve must never make a frame fail.
fn allocate_scratch<T>(
    required: (u32, u32),
    previous: Option<(u32, u32)>,
    max_width: u32,
    mut make: impl FnMut((u32, u32)) -> Result<T>,
) -> Result<((u32, u32), T)> {
    let (width, height) = required;
    let step = |span: u32| (SPARE_TEXELS / span).min(8);
    let padded = match previous {
        Some((w, h)) if h == height && w < width => ((w + step(h)).min(max_width), h),
        Some((w, h)) if w == width && h < height => (w, (h + step(w)).min(D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION)),
        _ => required,
    };
    if padded.0 > width || padded.1 > height {
        if let Ok(value) = make(padded) {
            return Ok((padded, value));
        }
    }
    Ok((required, make(required)?))
}

fn middle_oversized(capacity: (u32, u32), active: (u32, u32)) -> bool {
    texels(capacity).saturating_sub(texels(active)) > u64::from(SPARE_TEXELS)
}

fn texels((width, height): (u32, u32)) -> u64 {
    u64::from(width) * u64::from(height)
}

// a resize whose scratch would pass 4 MiB of RGBA16F draws in up to four
// horizontal bands through one at most half as tall; each extra band costs
// two draws and a wait before the scratch is written again
const BAND_TEXELS: u32 = 4 * 1024 * 1024 / 8;
const MAX_BANDS: u32 = 4;

// horizontal_rows skips more than (p - 3) * source / height - 5 rows for p
// hidden output rows on each side, so `rows` visible output rows of a
// destination `height` rows tall never read more source rows than this
fn band_rows(source: u32, height: u32, rows: u32) -> u32 {
    let needed = (u64::from(rows) + 6) * u64::from(source);
    (needed.div_ceil(u64::from(height)) + 9).min(u64::from(u32::MAX)) as u32
}

// the tallest band whose source rows fit `scratch` rows, or 0
fn band_height(source: u32, height: u32, scratch: u32) -> u32 {
    let rows = u64::from(scratch.saturating_sub(9)) * u64::from(height) / u64::from(source);
    rows.saturating_sub(6).min(u64::from(height)) as u32
}

/// Full viewport pixel shader passes from one texture.
struct Program {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    multithread: OnceLock<ID3D11Multithread>,
    vertex: ID3D11VertexShader,
    pixels: Vec<ID3D11PixelShader>,
}

// Keep only the compiled bytes across capture restarts. The device and all shader objects
// still belong to one program. Each cache slot has fixed source, entry points and defines.
#[cfg(any(test, not(hdrkit_prebuilt)))]
struct Bytecode {
    vertex: &'static [u8],
    pixels: Box<[Box<[u8]>]>,
}

// Failed builds are retryable. Concurrent first users may race to publish equivalent values.
fn cached<T>(slot: &OnceLock<T>, build: impl FnOnce() -> Result<T>) -> Result<&T> {
    if let Some(value) = slot.get() {
        return Ok(value);
    }
    let value = build()?;
    Ok(slot.get_or_init(|| value))
}

// A cold shader build is expensive enough to wait for. Keep a separate
// gate per program so different filters can compile in parallel after
// sharing the vertex shader. Warm lookups never take the mutex.
#[cfg(any(test, not(hdrkit_prebuilt)))]
struct Compilation<T> {
    code: OnceLock<T>,
    gate: Mutex<()>,
}

#[cfg(any(test, not(hdrkit_prebuilt)))]
impl<T> Compilation<T> {
    const fn new() -> Self {
        Self { code: OnceLock::new(), gate: Mutex::new(()) }
    }

    fn get(&self, compile: impl FnOnce() -> Result<T>) -> Result<&T> {
        if let Some(value) = self.code.get() {
            return Ok(value);
        }
        let _guard = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        // Recheck after waiting. Only a successful compilation fills the slot.
        cached(&self.code, compile)
    }
}

// The device needs the signatures and instructions, not the reflection
// tables. Strip them once on cold build, never on a capture restart.
// This is strictly optional: a failed strip must not lose a valid shader.
// build.rs keeps the same bytes.
#[cfg(any(test, not(hdrkit_prebuilt)))]
fn shader_bytes(blob: &ID3DBlob) -> Box<[u8]> {
    let full = bytes(blob);
    let compact =
        unsafe { D3DStripShader(full.as_ptr().cast(), full.len(), D3DCOMPILER_STRIP_REFLECTION_DATA.0 as u32) };
    let smaller = compact.as_ref().ok().map(bytes).filter(|b| !b.is_empty() && b.len() < full.len());
    Box::from(smaller.unwrap_or(full))
}

#[cfg(any(test, not(hdrkit_prebuilt)))]
impl Bytecode {
    // build.rs compiles the same entry points with the same macros.
    fn new(program: usize) -> Result<Self> {
        // The fullscreen triangle doesn't depend on a filter or a pixel shader.
        static TRIANGLE: Compilation<Box<[u8]>> = Compilation::new();
        let vertex = TRIANGLE.get(|| {
            let blob = unsafe { compile(VERTEX, s!("vs"), s!("vs_5_0"), &[D3D_SHADER_MACRO::default()])? };
            Ok(shader_bytes(&blob))
        })?;
        let (source, entries, filter) = PROGRAMS[program];
        let value = filter.map(|v| format!("{v:e}\0"));
        let mut macros: Vec<D3D_SHADER_MACRO> = value
            .iter()
            .map(|value| D3D_SHADER_MACRO { Name: s!("FILTER"), Definition: PCSTR(value.as_ptr()) })
            .collect();
        macros.push(D3D_SHADER_MACRO::default());
        let mut pixels = Vec::with_capacity(entries.len());
        for entry in entries {
            let blob = unsafe { compile(source, PCSTR(entry.as_ptr()), s!("ps_5_0"), &macros)? };
            pixels.push(shader_bytes(&blob));
        }
        Ok(Self { vertex, pixels: pixels.into_boxed_slice() })
    }
}

// A successful HRESULT should come with an object. Error::from reads
// and clears COM error info on the calling thread, so only construct
// the fallback error if the output really is missing.
fn created<T>(object: Option<T>) -> Result<T> {
    object.ok_or_else(|| Error::from(E_FAIL))
}

impl Program {
    fn new<P: AsRef<[u8]>>(device: &ID3D11Device, (vertex, code): (&[u8], &[P])) -> Result<Self> {
        unsafe {
            let mut vs = None;
            device.CreateVertexShader(vertex, None, Some(&mut vs))?;
            let mut pixels = Vec::with_capacity(code.len());
            for pixel in code {
                let mut ps = None;
                device.CreatePixelShader(pixel.as_ref(), None, Some(&mut ps))?;
                pixels.push(created(ps)?);
            }
            Ok(Self {
                device: device.clone(),
                context: device.GetImmediateContext()?,
                multithread: OnceLock::new(),
                vertex: created(vs)?,
                pixels,
            })
        }
    }

    // Cache the interface for this context, never the acquired lock.
    // Keep lookup lazy so a failed query still surfaces on draw and can retry.
    fn context_lock(&self) -> Result<&ID3D11Multithread> {
        cached(&self.multithread, || self.context.cast())
    }

    fn input_view(&self, source: &ID3D11Texture2D) -> Result<ID3D11ShaderResourceView> {
        let mut input = None;
        unsafe { self.device.CreateShaderResourceView(source, None, Some(&mut input))? };
        created(input)
    }

    /// Runs pixel shader `i` into each `(i, target, viewport)` with `input` bound to t0.
    fn draw_view(
        &self,
        input: ID3D11ShaderResourceView,
        setup: impl FnOnce(&ID3D11DeviceContext),
        passes: &[(usize, &ID3D11RenderTargetView, D3D11_VIEWPORT)],
    ) -> Result<()> {
        unsafe {
            // encoders behind an IMFDXGIDeviceManager use the immediate context from their own threads
            let lock = self.context_lock()?;
            lock.Enter();
            let c = &self.context;
            c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.IASetInputLayout(None);
            c.VSSetShader(&self.vertex, None);
            // A compositor's geometry shader can transform or discard the
            // fullscreen triangle before it reaches either pixel shader.
            c.GSSetShader(None, None);
            c.RSSetState(None);
            c.OMSetBlendState(None, None, u32::MAX);
            setup(c);
            let mut input = Some(input);
            for &(i, target, viewport) in passes {
                c.PSSetShader(&self.pixels[i], None);
                c.RSSetViewports(Some(&[viewport]));
                c.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
                // Replace a previous renderer's targets before sampling.
                // D3D11 binds a null SRV if the input is still an output.
                // Both P010 planes read the same source, so bind only once.
                if let Some(view) = input.take() {
                    c.PSSetShaderResources(0, Some(&[Some(view)]));
                }
                c.Draw(3, 0);
            }
            c.OMSetRenderTargets(None, None);
            c.PSSetShaderResources(0, Some(&[None]));
            lock.Leave();
            Ok(())
        }
    }
}

/// Turns scRGB FP16 frames into sRGB BGRA on the GPU: sdr content keeps its normal brightness
/// and highlights roll off above a knee instead of clipping. The curve comes from the display,
/// not the frame, so it stays the same from frame to frame until the display changes.
pub struct Tonemap {
    program: Program,
    curve: DrawConstants<4>,
    values: [f32; 4],
    target: Option<(ID3D11Texture2D, ID3D11RenderTargetView, (u32, u32))>,
}

/// Linear sdr-relative level below which sdr content passes through untouched, about sRGB 231
const KNEE: f32 = 0.8;

impl Tonemap {
    pub fn new(device: &ID3D11Device, display: Display) -> Result<Self> {
        let program = Program::new(device, program_code(TONEMAP_PROGRAM)?)?;
        Ok(Self { program, curve: DrawConstants::new(device)?, values: curve(display), target: None })
    }

    /// Takes on a new sdr white or peak from the next frame on, without recompiling anything.
    pub fn follow(&mut self, display: Display) {
        self.values = curve(display);
    }

    /// Release the cached BGRA target when switching away from SDR output.
    /// Returns whether a target existed. Previously returned textures remain
    /// valid; the next `apply` allocates a new target.
    pub fn release_target(&mut self) -> bool {
        self.target.take().is_some()
    }

    /// Returns a BGRA texture the size of `source`. A successful call at
    /// the same size draws over it. A failed resize keeps the prior target.
    pub fn apply(&mut self, source: &ID3D11Texture2D) -> Result<ID3D11Texture2D> {
        self.draw(source, size(source))
    }

    /// Tonemap just the top-left content of a padded capture. Each dimension
    /// is clamped to 1..=source size, as for `Scaler` and `Pq`. No resampling:
    /// the returned BGRA texture has the clamped size. A change of output
    /// size replaces the cached target.
    pub fn apply_content(&mut self, source: &ID3D11Texture2D, content: (u32, u32)) -> Result<ID3D11Texture2D> {
        let extent = size(source);
        self.draw(source, (content.0.clamp(1, extent.0), content.1.clamp(1, extent.1)))
    }

    fn draw(&mut self, source: &ID3D11Texture2D, size: (u32, u32)) -> Result<ID3D11Texture2D> {
        // Reject unreadable captures before allocating a replacement. Only
        // publish a resized target once its first draw has been submitted.
        let input = self.program.input_view(source)?;
        let draw = |target: &ID3D11RenderTargetView| {
            self.program.draw_view(input, |c| self.curve.bind(c, self.values), &[(0, target, viewport(0, 0, size))])
        };
        if let Some((texture, view, _)) = self.target.as_ref().filter(|t| t.2 == size) {
            draw(view)?;
            return Ok(texture.clone());
        }
        let texture = texture(&self.program.device, size, DXGI_FORMAT_B8G8R8A8_UNORM)?;
        let view = view(&self.program.device, &texture, DXGI_FORMAT_B8G8R8A8_UNORM)?;
        draw(&view)?;
        self.target = Some((texture.clone(), view, size));
        Ok(texture)
    }
}

type PqTarget = (ID3D11Texture2D, ID3D11RenderTargetView, ID3D11RenderTargetView);

fn pq_target(device: &ID3D11Device, output: (u32, u32)) -> Result<PqTarget> {
    let texture = texture(device, output, DXGI_FORMAT_P010)?;
    // The view format picks the plane: 16-bit luma, then 16-bit pairs at half size.
    let luma = view(device, &texture, DXGI_FORMAT_R16_UNORM)?;
    let chroma = view(device, &texture, DXGI_FORMAT_R16G16_UNORM)?;
    Ok((texture, luma, chroma))
}

// Both luma viewport edges must fit D3D11's coordinate range. The
// chroma plane also needs at least one sample on each axis. A viewport
// need not fit the output: clipping and negative origins are intentional.
fn pq_extent(dest: RECT) -> Result<(i32, i32)> {
    viewport_extent(dest, 2).ok_or_else(|| {
        Error::new(E_INVALIDARG, "P010 destination must be at least 2x2 and within D3D11 viewport bounds")
    })
}

/// Writes scRGB FP16 frames, or sRGB ones at a given sdr white, straight into P010 as hdr10: bt.2020
/// primaries, the PQ curve in absolute nits, limited range. Video processors are free to refuse PQ
/// output (NVIDIA's does), so the color math and the scaling happen here. `count` targets rotate, so
/// an encoder can still hold the last few while the next is drawn.
pub struct Pq {
    program: Program,
    sampler: ID3D11SamplerState,
    crop: DrawConstants<8>,
    output: (u32, u32),
    targets: Vec<PqTarget>,
    count: usize,
    next: usize,
}

impl Pq {
    /// Sets up a ring of `count` P010 targets. At least one target is required, and both
    /// output dimensions must be nonzero, even for the half-resolution chroma plane, and at most 16384.
    /// Each target is allocated by the first conversion that reaches it, so the first `count`
    /// conversions can fail if allocation fails.
    pub fn new(device: &ID3D11Device, output: (u32, u32), count: usize) -> Result<Self> {
        if count == 0 {
            return Err(Error::new(E_INVALIDARG, "Pq needs at least one target"));
        }
        let (width, height) = output;
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(Error::new(E_INVALIDARG, "P010 width and height must be nonzero and even"));
        }
        let limit = D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION;
        if width > limit || height > limit {
            return Err(Error::new(E_INVALIDARG, "P010 output is larger than 16384 pixels"));
        }
        let mut targets = Vec::new();
        targets.try_reserve_exact(count).map_err(|_| Error::from(E_OUTOFMEMORY))?;
        let program = Program::new(device, program_code(PQ_PROGRAM)?)?;
        // a device without P010 render targets or plane views should still fail here
        pq_target(device, (2, 2))?;
        unsafe {
            let mut sampler = None;
            device.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    ComparisonFunc: D3D11_COMPARISON_NEVER,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                },
                Some(&mut sampler),
            )?;
            Ok(Self {
                program,
                sampler: created(sampler)?,
                crop: DrawConstants::new(device)?,
                output,
                targets,
                count,
                next: 0,
            })
        }
    }

    /// Release the P010 ring when switching away from HDR output. Returns
    /// the number of targets removed. Encoder-held textures stay valid.
    /// Subsequent `convert` calls allocate one target per frame until the
    /// original ring size is restored, and can fail if allocation fails.
    pub fn release_targets(&mut self) -> usize {
        let released = self.targets.len();
        self.targets.clear();
        self.next = 0;
        released
    }

    /// Scales the `content` region of `source` into `dest` (even pixels) of the next target, black around it.
    /// `sdr_white` marks the source as sRGB and places its white at that many nits.
    /// Negative origins and partial clipping are allowed. A destination smaller
    /// than 2x2 or outside D3D11 viewport bounds returns `E_INVALIDARG`.
    /// A fully clipped destination clears both planes without drawing.
    /// Only successful conversions advance the ring.
    pub fn convert(
        &mut self,
        source: &ID3D11Texture2D,
        content: (u32, u32),
        dest: RECT,
        sdr_white: Option<f32>,
    ) -> Result<ID3D11Texture2D> {
        let (width, height) = pq_extent(dest)?;
        // An unreadable source must neither refill a released ring nor
        // consume an in-flight slot that protects an encoder-held frame.
        let input = self.program.input_view(source)?;
        if self.next == self.targets.len() {
            self.targets.push(pq_target(&self.program.device, self.output)?);
        }
        let (texture, luma, chroma) = &self.targets[self.next];
        let clear = |c: &ID3D11DeviceContext| unsafe {
            let black = 64.0 * 64.0 / 65535.0;
            let neutral = 512.0 * 64.0 / 65535.0;
            c.ClearRenderTargetView(luma, &[black, 0.0, 0.0, 0.0]);
            c.ClearRenderTargetView(chroma, &[neutral, neutral, 0.0, 0.0]);
        };
        // Halving a nonpositive far edge still misses the origin.
        // On the other side the even output edge halves exactly, so a
        // fully clipped luma rectangle also misses the chroma plane.
        if outside_target(dest, self.output) {
            let lock = self.program.context_lock()?;
            unsafe {
                lock.Enter();
                clear(&self.program.context);
                lock.Leave();
            }
        } else {
            let size = size(source);
            let content = (content.0.clamp(1, size.0), content.1.clamp(1, size.1));
            // Upscaling an active subregion can place a sample between its
            // final texel and padding. Keep normal sampler clamping on full axes.
            let last = |active, total| if active == total { 1.0 } else { (active as f32 - 0.5) / total as f32 };
            let crop = [
                content.0 as f32 / size.0 as f32,
                content.1 as f32 / size.1 as f32,
                0.5 / width as f32,
                sdr_white.unwrap_or(0.0),
                last(content.0, size.0),
                last(content.1, size.1),
                0.0,
                0.0,
            ];
            let at = |divisor: i32| {
                let corner = (dest.left / divisor, dest.top / divisor);
                let extent = (width / divisor, height / divisor);
                viewport(corner.0, corner.1, (extent.0 as u32, extent.1 as u32))
            };
            let setup = |c: &ID3D11DeviceContext| unsafe {
                // The target is even. Halving a nonpositive origin rounds toward
                // zero, so a covering luma viewport also covers the chroma plane.
                if !covers_target(dest, self.output) {
                    clear(c);
                }
                self.crop.bind(c, crop);
                c.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            };
            self.program.draw_view(input, setup, &[(0, luma, at(1)), (1, chroma, at(2))])?;
        }
        self.next = (self.next + 1) % self.count;
        Ok(texture.clone())
    }
}

// FP16 inputs need a whole-frame copy, exact Area halving or a direct
// bilinear pair with the same tap order as the two-pass shader.
// A partial 1:1 kernel can affect signed zero, and at 3:2 even zero-weight
// neighbors can propagate nonfinite samples.
fn can_blit(src: &D3D11_TEXTURE2D_DESC, dst: &D3D11_TEXTURE2D_DESC, allow_fp16: bool, filter: Filter) -> bool {
    let unorm8 = |format| matches!(format, DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM);
    // These kernels give only the center tap weight at 1:1. Lanczos can give neighbors
    // tiny nonzero weights, visible at FP16 precision, so keep its second pass.
    let expand = dst.Format == DXGI_FORMAT_R16G16B16A16_FLOAT
        && matches!(filter, Filter::Bilinear | Filter::Area | Filter::Bicubic);
    (unorm8(src.Format) && (unorm8(dst.Format) || expand)
        || (allow_fp16 && src.Format == DXGI_FORMAT_R16G16B16A16_FLOAT && src.Format == dst.Format))
        && src.ArraySize == dst.ArraySize
        && src.MipLevels == dst.MipLevels
        && src.SampleDesc == dst.SampleDesc
        && src.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32 != 0
}

fn description(texture: &ID3D11Texture2D) -> D3D11_TEXTURE2D_DESC {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut desc) };
    desc
}

fn size(texture: &ID3D11Texture2D) -> (u32, u32) {
    let desc = description(texture);
    (desc.Width, desc.Height)
}

fn outside_target(dest: RECT, target: (u32, u32)) -> bool {
    dest.right <= 0 || dest.bottom <= 0 || dest.left >= target.0 as i32 || dest.top >= target.1 as i32
}

// A clipped viewport can still write every pixel. Keep clearing for padding,
// empty rectangles and extents outside normal texture bounds.
fn covers_target(dest: RECT, target: (u32, u32)) -> bool {
    dest.left <= 0
        && dest.top <= 0
        && dest.right >= target.0 as i32
        && dest.bottom >= target.1 as i32
        && dest.right.abs_diff(dest.left) <= D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION
        && dest.bottom.abs_diff(dest.top) <= D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION
}

fn viewport(left: i32, top: i32, size: (u32, u32)) -> D3D11_VIEWPORT {
    D3D11_VIEWPORT {
        TopLeftX: left as f32,
        TopLeftY: top as f32,
        Width: size.0 as f32,
        Height: size.1 as f32,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    }
}

fn texture_desc(size: (u32, u32), format: DXGI_FORMAT) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: size.0,
        Height: size.1,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    }
}

fn texture(device: &ID3D11Device, size: (u32, u32), format: DXGI_FORMAT) -> Result<ID3D11Texture2D> {
    let desc = texture_desc(size, format);
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
    created(texture)
}

/// A pixel shader constant buffer of `bytes`, a multiple of 16
fn constants(device: &ID3D11Device, bytes: u32) -> Result<ID3D11Buffer> {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: bytes,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        ..Default::default()
    };
    let mut buffer = None;
    unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer))? };
    created(buffer)
}

// The private buffer keeps its bytes between frames. The shared immediate
// context need not keep its bindings, so always restore slot zero.
struct DrawConstants<const N: usize> {
    buffer: ID3D11Buffer,
    uploaded: Option<[u32; N]>,
}

impl<const N: usize> DrawConstants<N> {
    fn new(device: &ID3D11Device) -> Result<Self> {
        Ok(Self { buffer: constants(device, size_of::<[f32; N]>() as u32)?, uploaded: None })
    }

    fn bind(&mut self, c: &ID3D11DeviceContext, values: [f32; N]) {
        let bits = values.map(f32::to_bits);
        if self.uploaded == Some(bits) {
            bind_constants(c, &self.buffer);
        } else {
            upload(c, &self.buffer, &values);
            self.uploaded = Some(bits);
        }
    }
}

fn bind_constants(c: &ID3D11DeviceContext, buffer: &ID3D11Buffer) {
    unsafe { c.PSSetConstantBuffers(0, Some(&[Some(buffer.clone())])) };
}

fn upload(c: &ID3D11DeviceContext, buffer: &ID3D11Buffer, values: &[f32]) {
    unsafe { c.UpdateSubresource(buffer, 0, None, values.as_ptr() as _, 0, 0) };
    bind_constants(c, buffer);
}

fn view(device: &ID3D11Device, texture: &ID3D11Texture2D, format: DXGI_FORMAT) -> Result<ID3D11RenderTargetView> {
    let desc = D3D11_RENDER_TARGET_VIEW_DESC {
        Format: format,
        ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 } },
    };
    let mut view = None;
    unsafe { device.CreateRenderTargetView(texture, Some(&desc), Some(&mut view))? };
    created(view)
}

#[cfg(any(test, not(hdrkit_prebuilt)))]
unsafe fn compile(source: &str, entry: PCSTR, target: PCSTR, macros: &[D3D_SHADER_MACRO]) -> Result<ID3DBlob> {
    let (mut code, mut errors) = (None, None);
    let compiled = unsafe {
        D3DCompile(
            source.as_ptr() as _,
            source.len(),
            None,
            Some(macros.as_ptr()),
            None,
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = compiled {
        let log = errors.map(|b| String::from_utf8_lossy(bytes(&b)).into_owned()).unwrap_or_default();
        return Err(Error::new(e.code(), format!("shader didn't compile: {log}")));
    }
    created(code)
}

#[cfg(any(test, not(hdrkit_prebuilt)))]
fn bytes(blob: &ID3DBlob) -> &[u8] {
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()) }
}

/// Knee and softness of the highlight curve in sdr-relative linear light, where sdr white is 1.0.
/// Above the knee `e / (1 + e / soft)` bends the panel peak exactly onto white without a kink.
/// A panel no brighter than sdr white has nothing to roll off, so the knee moves out of reach.
fn curve(display: Display) -> [f32; 4] {
    let (knee, soft) = rolloff(display);
    [SCRGB_WHITE / display.sdr_white, knee, soft, 0.0]
}

fn rolloff(display: Display) -> (f32, f32) {
    let peak = display.peak / display.sdr_white;
    let (range, room) = (peak - KNEE, 1.0 - KNEE);
    if range <= room {
        return (1e30, 1.0);
    }
    (KNEE, range * room / (range - room))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_names_are_exact_except_for_ascii_case() {
        for filter in [Filter::Bilinear, Filter::Area, Filter::Bicubic, Filter::Lanczos] {
            let name = format!("{filter:?}");
            assert_eq!(Filter::named(&name), Some(filter));
            assert_eq!(Filter::named(&name.to_ascii_lowercase()), Some(filter));
            assert_eq!(Filter::named(&name.to_ascii_uppercase()), Some(filter));
        }
        for name in ["", " Area", "area ", "Lanczoſ", "bicubic\0", "nearest"] {
            assert_eq!(Filter::named(name), None);
        }
    }

    #[test]
    fn failed_lookups_retry_and_a_success_is_reused() {
        let slot = OnceLock::new();
        assert!(cached(&slot, || Err(Error::from(E_FAIL))).is_err());
        assert_eq!(*cached(&slot, || Ok(42)).unwrap(), 42);
        assert_eq!(*cached(&slot, || panic!("duplicate lookup")).unwrap(), 42);
    }

    #[test]
    fn concurrent_cold_starts_share_one_successful_compilation_after_a_failure() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Barrier;

        let slot = Compilation::new();
        assert!(slot.get(|| Err(Error::from(E_FAIL))).is_err());
        let builds = AtomicUsize::new(0);
        let start = Barrier::new(6);
        std::thread::scope(|scope| {
            for _ in 0..6 {
                scope.spawn(|| {
                    start.wait();
                    let code = slot
                        .get(|| {
                            builds.fetch_add(1, Ordering::Relaxed);
                            Bytecode::new(TONEMAP_PROGRAM)
                        })
                        .unwrap();
                    assert_eq!(code.pixels.len(), 1);
                });
            }
        });
        assert_eq!(builds.into_inner(), 1);
        assert!(slot.get(|| panic!("warm lookup recompiled")).is_ok());
    }

    #[test]
    fn only_a_missing_object_consumes_the_com_diagnostic() {
        // Put a diagnostic on this thread. With slim errors the pointer
        // is null, but the fallback HRESULT must still be E_FAIL.
        let error = Error::new(E_FAIL, "missing D3D object");
        let expected = error.as_ptr();
        let _: windows::core::HRESULT = error.into();
        assert_eq!(created(Some(42)).unwrap(), 42);
        let missing = created::<()>(None).unwrap_err();
        assert_eq!(missing.code(), E_FAIL);
        assert_eq!(missing.as_ptr(), expected);
    }

    #[test]
    fn cached_shaders_keep_the_same_instructions_in_less_space() {
        use std::io::Write;
        use std::time::Instant;
        use windows::Win32::Graphics::Direct3D::Fxc::D3DDisassemble;

        fn instructions(code: &[u8]) -> Vec<String> {
            let asm = unsafe { D3DDisassemble(code.as_ptr().cast(), code.len(), 0, None) }.unwrap();
            String::from_utf8_lossy(bytes(&asm))
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.starts_with("//"))
                .map(str::to_owned)
                .collect()
        }

        // One shared vertex shader, three conversion shaders and all four filters.
        let start = Instant::now();
        let mut blobs = Vec::new();
        for (src, entry, target) in [
            (VERTEX, s!("vs"), s!("vs_5_0")),
            (TONEMAP, s!("sdr"), s!("ps_5_0")),
            (PQ, s!("luma"), s!("ps_5_0")),
            (PQ, s!("chroma"), s!("ps_5_0")),
        ] {
            blobs.push(unsafe { compile(src, entry, target, &[D3D_SHADER_MACRO::default()]) }.unwrap());
        }
        for value in [s!("0e0"), s!("1e0"), s!("2e0"), s!("3e0")] {
            let macros = [D3D_SHADER_MACRO { Name: s!("FILTER"), Definition: value }, D3D_SHADER_MACRO::default()];
            blobs.push(unsafe { compile(RESAMPLE, s!("resample"), s!("ps_5_0"), &macros) }.unwrap());
        }
        let compile_us = start.elapsed().as_micros();
        let start = Instant::now();
        let cached: Vec<_> = blobs.iter().map(shader_bytes).collect();
        let strip_us = start.elapsed().as_micros();
        let mut full = 0;
        let mut compact = 0;
        for (blob, shader) in blobs.iter().zip(&cached) {
            let original = bytes(blob);
            let code = instructions(original);
            assert!(code.iter().any(|line| line.starts_with("ret")));
            assert_eq!(instructions(shader), code);
            full += original.len();
            compact += shader.len();
        }
        assert!(compact < full);
        let _ = writeln!(
            std::io::stdout().lock(),
            "DXBC cache, eight shaders: {full} -> {compact} bytes; compile {compile_us} us, strip + copy {strip_us} us"
        );
    }

    #[test]
    fn different_pixel_programs_share_the_fullscreen_vertex_code() {
        let tone = Bytecode::new(TONEMAP_PROGRAM).unwrap();
        let area = Bytecode::new(RESAMPLE_PROGRAM + Filter::Area as usize).unwrap();
        assert_eq!(tone.vertex.as_ptr(), area.vertex.as_ptr());
        assert_ne!(tone.pixels[0], area.pixels[0]);
    }

    #[test]
    fn program_indices_match_their_sources() {
        assert_eq!(PROGRAMS[TONEMAP_PROGRAM].1, ["sdr\0"]);
        assert_eq!(PROGRAMS[PQ_PROGRAM].1, ["luma\0", "chroma\0"]);
        for filter in [Filter::Bilinear, Filter::Area, Filter::Bicubic, Filter::Lanczos] {
            let (source, entries, value) = PROGRAMS[RESAMPLE_PROGRAM + filter as usize];
            assert_eq!((source, entries, value), (RESAMPLE, &["resample\0"][..], Some(filter as u8 as f32)));
        }
        assert_eq!(PROGRAMS.len(), RESAMPLE_PROGRAM + 4);
    }

    // The build script must produce exactly what a run-time compilation
    // would cache, so prebuilt shaders draw the same pixels.
    #[cfg(hdrkit_prebuilt)]
    #[test]
    fn prebuilt_shaders_match_a_run_time_compilation() {
        for program in 0..PROGRAMS.len() {
            let fresh = Bytecode::new(program).unwrap();
            let (vertex, pixels) = program_code(program).unwrap();
            assert_eq!(vertex, fresh.vertex);
            assert_eq!(pixels.len(), fresh.pixels.len());
            for (built, compiled) in pixels.iter().zip(&fresh.pixels) {
                assert_eq!(*built, &compiled[..], "program {program}");
            }
        }
    }

    #[test]
    fn scaler_allows_single_pixels_clipping_and_tall_pans_within_viewport_bounds() {
        let min = D3D11_VIEWPORT_BOUNDS_MIN;
        let max = D3D11_VIEWPORT_BOUNDS_MAX as i32;
        let limit = D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION as i32;
        let full = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert_eq!(scaler_extent(full).unwrap(), (1920, 1080));
        assert_eq!(scaler_extent(RECT { left: min, top: max - 1, right: min + 1, bottom: max }).unwrap(), (1, 1));
        assert_eq!(
            scaler_extent(RECT { left: -1, top: min, right: limit - 1, bottom: max }).unwrap(),
            (limit as u32, max.abs_diff(min))
        );
        assert_eq!(scaler_extent(RECT { right: 0, ..full }).unwrap(), (0, 1080));
        assert_eq!(scaler_extent(RECT { bottom: 0, ..full }).unwrap(), (1920, 0));
        for invalid in [
            RECT { left: 1921, ..full },
            RECT { top: 1081, ..full },
            RECT { right: limit + 1, ..full },
            RECT { left: min - 1, right: min + 1, ..full },
            RECT { top: min - 1, ..full },
            RECT { left: max - 1, right: max + 1, ..full },
            RECT { bottom: max + 1, ..full },
        ] {
            assert_eq!(scaler_extent(invalid).unwrap_err().code(), E_INVALIDARG);
        }
    }

    #[test]
    fn p010_destinations_need_chroma_samples_and_bounded_edges() {
        let full = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert_eq!(pq_extent(full).unwrap(), (1920, 1080));
        assert_eq!(pq_extent(RECT { right: 2, bottom: 2, ..full }).unwrap(), (2, 2));
        assert_eq!(pq_extent(RECT { left: -3, top: -4, ..full }).unwrap(), (1923, 1084));
        let min = D3D11_VIEWPORT_BOUNDS_MIN;
        let max = D3D11_VIEWPORT_BOUNDS_MAX as i32;
        let bounds = RECT { left: min, top: min, right: max, bottom: max };
        assert_eq!(pq_extent(bounds).unwrap(), (max - min, max - min));
        for invalid in [
            RECT { right: 0, ..full },
            RECT { bottom: 0, ..full },
            RECT { right: 1, ..full },
            RECT { bottom: 1, ..full },
            RECT { left: 1922, ..full },
            RECT { top: 1082, ..full },
            RECT { left: min - 1, ..full },
            RECT { top: min - 1, ..full },
            RECT { right: max + 1, ..full },
            RECT { bottom: max + 1, ..full },
            RECT { left: i32::MIN, right: i32::MAX, ..full },
        ] {
            assert_eq!(pq_extent(invalid).unwrap_err().code(), E_INVALIDARG);
        }
    }

    #[test]
    fn only_a_bounded_viewport_reaching_every_edge_can_skip_the_clear() {
        let covers = |dest| covers_target(dest, (8, 4));
        let crop = RECT { left: -2, top: -4, right: 12, bottom: 8 };
        assert!(covers(crop));
        assert!(covers(RECT { left: 0, top: 0, right: 8, bottom: 4 }));
        assert!(!covers(RECT { left: 1, ..crop }));
        assert!(!covers(RECT { top: 1, ..crop }));
        assert!(!covers(RECT { right: 7, ..crop }));
        assert!(!covers(RECT { bottom: 3, ..crop }));
        assert!(!covers(RECT { left: i32::MIN, ..crop }));
        assert!(!covers(RECT { bottom: 16_384, ..crop }));
    }

    #[test]
    fn bilinear_pairs_use_independent_steps_only_with_in_bounds_neighbors() {
        let fp = DXGI_FORMAT_R16G16B16A16_FLOAT;
        let rgba = DXGI_FORMAT_R8G8B8A8_UNORM;
        let pairs = |source, dest| Filter::Bilinear.box_scale(source, dest, fp, fp);
        assert_eq!(pairs((1366, 768), (1280, 720)), Some((1366.0 / 1280.0, 768.0 / 720.0)));
        assert_eq!(pairs((4096, 2160), (4095, 1080)), None);
        assert_eq!(pairs((2160, 4096), (1080, 4095)), None);
        assert_eq!(pairs((8, 8), (8, 4)), None);
        assert_eq!(pairs((8, 8), (9, 4)), None);
        assert_eq!(Filter::Bilinear.box_scale((12, 12), (4, 4), rgba, rgba), None);
        assert_eq!(Filter::Bilinear.box_scale((10, 12), (4, 4), rgba, fp), None);
        assert_eq!(Filter::Area.box_scale((1366, 768), (1280, 720), rgba, rgba), None);
        assert_eq!(Filter::Area.box_scale((2560, 1440), (1920, 1080), rgba, rgba), None);
        assert_eq!(Filter::Area.box_scale((1600, 810), (1280, 720), rgba, fp), Some((1.25, 1.125)));
        assert_eq!(Filter::Area.box_scale((1600, 810), (1280, 720), fp, fp), None);
    }

    #[test]
    fn area_limits_fixed_taps_to_exact_footprints() {
        let unorm = DXGI_FORMAT_B8G8R8A8_UNORM;
        let taps = |scale| Filter::Area.area_taps(scale, unorm);
        for q in [2, 4, 8, 16, 32, 64, 128, 256, 512] {
            assert_eq!(taps(1.0 + 1.0 / q as f32), 2.0);
            assert_eq!(taps(3.0 + 1.0 / q as f32), 4.0);
        }
        for scale in [0.5, 1.0, 1.375, 1.75, 4.0 / 3.0, 1.0 + 1.0 / 1024.0] {
            assert_eq!(taps(scale), 0.0);
        }
        assert_eq!(Filter::Area.area_taps(1.125, DXGI_FORMAT_R16G16B16A16_FLOAT), 0.0);
        assert_eq!(Filter::Bicubic.area_taps(1.125, unorm), 0.0);
    }

    #[test]
    fn horizontal_pass_only_shades_columns_the_vertical_pass_can_read() {
        for (width, target) in [(1920, 1920), (1920, 1919), (1280, 1920)] {
            for left in -(width as i32)..=target as i32 {
                let (start, columns) = horizontal_columns(left, width, target);
                let visible = ((left + width as i32).min(target as i32) - left.max(0)).max(0);
                assert_eq!(columns, visible.max(1) as u32);
                if visible > 0 {
                    assert_eq!(left + start, left.max(0));
                }
            }
        }
        for left in [i32::MIN, i32::MAX] {
            assert_eq!(horizontal_columns(left, 1920, 1920), (0, 1));
        }
    }

    #[test]
    fn tall_crop_rows_cover_every_pan_including_the_reuse_slack() {
        let size = (1920, 1920);
        let capacity = scratch_rows(size, 1080, 3414, 1080);
        assert!(capacity <= 624);
        assert_eq!(scratch_rows(size, 1080, 1080, 1080), size.1);
        assert_eq!(scratch_rows(size, 1080, 16_385, 1080), size.1);
        for (width, source, height) in [(1920, 1920, 3414_i32), (1916, 1920, 3404), (1920, 1916, 3404)] {
            assert!(middle_fits(size, (width, source)));
            for top in -height..=1080 {
                let dest = RECT { left: 0, top, right: width as i32, bottom: top + height };
                let (first, rows) = horizontal_rows(source, dest, 1080);
                assert!(rows > 0 && rows <= capacity && first + rows <= source);
            }
        }
    }

    #[test]
    fn every_band_reads_only_source_rows_its_scratch_holds() {
        for (source, height) in [
            (1440, 1080),
            (1439, 1080),
            (2160, 1080),
            (720, 1080),
            (1080, 3414),
            (129, 400),
            (93, 49),
            (16384, 9),
            (9, 16384),
        ] {
            let scale = source as f32 / height as f32;
            // Lanczos reads the most rows: 3 output pixels when shrinking, 3 texels when growing
            let radius = 3.0 * scale.max(1.0);
            let hidden = height as i32 / 3;
            for (top, target) in [(0, height), (17, height + 40), (-hidden, height / 2 + 1), (1 - height as i32, 7)] {
                let dest = RECT { left: 0, top, right: 64, bottom: top + height as i32 };
                let bottom = dest.bottom.min(target as i32);
                for band in [1, 2, 7, 64, 270, height / 4 + 1] {
                    let scratch = band_rows(source, height, band);
                    assert!(band_height(source, height, scratch) >= band.min(height));
                    for start in (top.max(0)..bottom).step_by(band as usize) {
                        let shown = band.min((bottom - start) as u32);
                        let pan = RECT { top: dest.top - start, bottom: dest.bottom - start, ..dest };
                        let (first, rows) = horizontal_rows(source, pan, shown);
                        assert!(rows <= scratch && first + rows <= source);
                        for y in start..start + shown as i32 {
                            let center = ((y as f32 + 0.5) - top as f32) * scale;
                            let low = ((center - radius).floor() as i64).clamp(0, source as i64 - 1);
                            let high = ((center + radius).ceil() as i64 - 1).clamp(0, source as i64 - 1);
                            assert!(low >= first as i64 && high < (first + rows) as i64, "{source} {height} {y}");
                        }
                    }
                }
            }
        }
    }

    fn warp_device() -> ID3D11Device {
        use windows::Win32::Foundation::HMODULE;
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;

        let mut device = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
            .unwrap();
        }
        device.unwrap()
    }

    #[test]
    fn live_window_growth_reuses_the_same_scratch_views_across_rows() {
        let device = warp_device();
        let format = DXGI_FORMAT_B8G8R8A8_UNORM;
        let window = texture(&device, (2560, 40), format).unwrap();
        let mut scaler = Scaler::new(&device, Filter::Lanczos, (1920, 18), format).unwrap();
        let dest = RECT { left: 0, top: 0, right: 1920, bottom: 18 };
        let mut last = None;
        let mut replacements = 0;
        for height in 24..=40 {
            scaler.apply(&window, (2560, height), dest).unwrap();
            let view = &scaler.middle.as_ref().unwrap().input;
            if last.as_ref() != Some(view) {
                last = Some(view.clone());
                replacements += 1;
            }
            assert!(middle_fits(scaler.capacity, (1920, height)));
        }
        assert_eq!(replacements, 5);
        assert_eq!(scaler.middle_rows, 40);
    }

    #[test]
    fn widening_letterbox_reuses_views_without_padding_a_compact_crop() {
        let device = warp_device();
        let format = DXGI_FORMAT_B8G8R8A8_UNORM;
        let window = texture(&device, (64, 1440), format).unwrap();
        let mut scaler = Scaler::new(&device, Filter::Lanczos, (48, 1080), format).unwrap();
        let mut last = None;
        let mut replacements = 0;
        for width in (24..=48).step_by(2) {
            let dest = RECT { left: (48 - width) / 2, top: 0, right: (48 + width) / 2, bottom: 1080 };
            scaler.apply(&window, (width as u32 * 4 / 3, 1440), dest).unwrap();
            let view = &scaler.middle.as_ref().unwrap().input;
            if last.as_ref() != Some(view) {
                last = Some(view.clone());
                replacements += 1;
            }
            assert!(middle_fits(scaler.capacity, (width as u32, 1440)));
        }
        assert_eq!(replacements, 6);
        assert_eq!(scaler.capacity, (48, 1440));

        let mut portrait = Scaler::new(&device, Filter::Lanczos, (48, 90), format).unwrap();
        for width in 32..=40 {
            let dest = RECT { left: 0, top: -300, right: width, bottom: 600 };
            portrait.apply(&window, (64, 1440), dest).unwrap();
            assert!(portrait.middle_rows < 720);
            assert_eq!(portrait.capacity, (width as u32, 1440));
        }
    }

    #[test]
    fn width_and_height_growth_share_one_allowance() {
        let mut previous = None;
        for size in [(1200, 1440), (1202, 1440), (1202, 1441), (1202, 1442), (1203, 1443), (1204, 1443)] {
            let (actual, _) = allocate_scratch(size, previous, 1920, Ok).unwrap();
            assert!(middle_fits(actual, size));
            if size == (1202, 1441) || size == (1203, 1443) {
                assert_eq!(actual, size);
            }
            previous = Some(actual);
        }
        let exact = (1890, 1440);
        let mut attempts = Vec::new();
        let (size, ()) = allocate_scratch(exact, Some((1888, 1440)), 1920, |size| {
            attempts.push(size);
            if size != exact {
                return Err(Error::from(E_OUTOFMEMORY));
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(size, exact);
        assert_eq!(attempts, [(1893, 1440), exact]);
    }

    #[test]
    fn direct_frames_retire_the_expansion_hint_even_after_early_eviction() {
        let device = warp_device();
        let portrait = texture(&device, (31, 129), DXGI_FORMAT_B8G8R8A8_UNORM).unwrap();
        let landscape = texture(&device, (96, 30), DXGI_FORMAT_B8G8R8A8_UNORM).unwrap();
        let tall = RECT { left: 0, top: -183, right: 96, bottom: 217 };
        let flat = RECT { top: 0, bottom: 30, ..tall };
        let mut scaler = Scaler::new(&device, Filter::Bilinear, (96, 30), DXGI_FORMAT_R16G16B16A16_FLOAT).unwrap();
        scaler.apply(&portrait, (31, 129), tall).unwrap();
        let compact = scaler.middle_rows;
        assert!(compact < 129);
        for count in [59, 60, 61] {
            scaler.apply(&portrait, (31, 129), flat).unwrap();
            assert_eq!(scaler.middle_rows, 129);
            for _ in 0..count {
                scaler.apply(&landscape, (96, 30), flat).unwrap();
                assert!(scaler.middle.is_none());
            }
            scaler.apply(&portrait, (31, 129), tall).unwrap();
            assert_eq!(scaler.middle_rows, if count < 60 { 129 } else { compact });
        }
    }

    #[test]
    fn scratch_growth_is_bounded_and_retries_the_exact_size() {
        let rows = |width, previous, required| {
            let prior = (previous != 0).then_some((width, previous));
            let (size, _) = allocate_scratch((width, required), prior, width, Ok).unwrap();
            size.1
        };
        assert_eq!(rows(1920, 0, 1081), 1081);
        assert_eq!(rows(1920, 1080, 1081), 1084);
        assert_eq!(rows(1920, 1080, 1090), 1090);
        assert_eq!(rows(1920, 1090, 1080), 1080);
        assert_eq!(rows(3840, 2160, 2161), 2162);
        assert_eq!(rows(16, 16382, 16383), 16384);
        assert_eq!(rows(8192, 100, 101), 101);
        let attempts = Cell::new(0);
        let result = allocate_scratch((1920, 1081), Some((1920, 1080)), 1920, |(_, height)| {
            attempts.set(attempts.get() + 1);
            if height == 1081 {
                Ok(height)
            } else {
                Err(Error::from(E_OUTOFMEMORY))
            }
        });
        assert_eq!(result.unwrap(), ((1920, 1081), 1081));
        assert_eq!(attempts.get(), 2);
    }

    #[test]
    fn intermediate_reuse_is_bounded_and_fits_both_axes() {
        let size = (4096, 2160);
        assert!(middle_fits(size, size));
        assert!(middle_fits(size, (4096, 2158)));
        assert!(!middle_fits(size, (4096, 2157)));
        assert!(!middle_fits(size, (4097, 2159)));
        assert!(!middle_fits(size, (4094, 2161)));
        assert!(!middle_fits(size, (640, 360)));
        assert!(middle_oversized(size, (640, 360)));
        assert!(!middle_oversized((640, 360), size));
    }

    include!("area_pair_tests.rs");

    fn patterned(device: &ID3D11Device, size: (u32, u32), format: DXGI_FORMAT) -> ID3D11Texture2D {
        // a prime period shifts each row against the one above it
        let pixel = if format == DXGI_FORMAT_R16G16B16A16_FLOAT { 8 } else { 4 };
        let tile: Vec<u8> = if pixel == 8 {
            // finite halves below 2 of both signs, including zeros and subnormals
            (0..251 * 4u32).flat_map(|i| ((i * 7919 + 1) as u16 & 0xbfff).to_le_bytes()).collect()
        } else {
            (0..251 * 4u32).map(|i| (i * 97 + 13) as u8).collect()
        };
        let count = (size.0 * size.1) as usize;
        let mut bytes = tile.repeat(count.div_ceil(251));
        bytes.truncate(count * pixel);
        let desc =
            D3D11_TEXTURE2D_DESC { BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32, ..texture_desc(size, format) };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: bytes.as_ptr().cast(),
            SysMemPitch: size.0 * pixel as u32,
            SysMemSlicePitch: 0,
        };
        let mut texture = None;
        unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut texture)).unwrap() };
        texture.unwrap()
    }

    fn wait(device: &ID3D11Device) {
        let context = unsafe { device.GetImmediateContext().unwrap() };
        let mut event = None;
        let desc = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
        unsafe {
            device.CreateQuery(&desc, Some(&mut event)).unwrap();
            context.End(event.as_ref().unwrap());
        }
        let event = event.unwrap();
        let start = std::time::Instant::now();
        loop {
            // the Result wrapper drops S_FALSE (not ready), so read the status directly
            let status =
                unsafe { (context.vtable().GetData)(context.as_raw(), event.as_raw(), std::ptr::null_mut(), 0, 0) };
            status.ok().unwrap();
            if status == windows::Win32::Foundation::S_OK {
                return;
            }
            assert!(start.elapsed().as_secs() < 60, "WARP did not finish");
            std::thread::yield_now();
        }
    }

    fn read_pixels(device: &ID3D11Device, texture: &ID3D11Texture2D) -> Vec<u8> {
        let mut desc = description(texture);
        let row = desc.Width as usize * if desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT { 8 } else { 4 };
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut staging = None;
        unsafe {
            device.CreateTexture2D(&desc, None, Some(&mut staging)).unwrap();
            let staging = staging.unwrap();
            let context = device.GetImmediateContext().unwrap();
            context.CopyResource(&staging, texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).unwrap();
            let pitch = mapped.RowPitch as usize;
            let data = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * desc.Height as usize);
            let mut bytes = Vec::with_capacity(row * desc.Height as usize);
            for line in data.chunks_exact(pitch) {
                bytes.extend_from_slice(&line[..row]);
            }
            context.Unmap(&staging, 0);
            bytes
        }
    }

    // one scratch row per source row, so every frame draws in a single pass as before bands
    fn hold_every_row(scaler: &mut Scaler, capacity: (u32, u32)) {
        let fp = DXGI_FORMAT_R16G16B16A16_FLOAT;
        let device = &scaler.program.device;
        let texture = texture(device, capacity, fp).unwrap();
        let input = scaler.program.input_view(&texture).unwrap();
        let target = view(device, &texture, fp).unwrap();
        scaler.middle = Some(Scratch { input, target, vertical: DrawConstants::new(device).ok() });
        scaler.capacity = capacity;
        scaler.middle_rows = capacity.1 as u16;
    }

    #[test]
    fn bands_match_one_full_height_pass_in_a_fraction_of_the_scratch() {
        use std::io::Write;
        use std::time::Instant;

        let device = warp_device();
        let (fp, bgra) = (DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM);
        let full = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let letterbox = RECT { left: 240, top: 60, right: 1680, bottom: 1020 };
        let zoom = RECT { left: -300, top: -700, right: 2220, bottom: 2900 };
        let pan = RECT { top: -1500, bottom: 2100, ..zoom };
        let every = [Filter::Bilinear, Filter::Area, Filter::Bicubic, Filter::Lanczos];
        let shrinking = &every[1..];
        // source, formats, filters and destinations, all two-pass resizes into a 1920x1080 target
        type Case<'a> = ((u32, u32), DXGI_FORMAT, DXGI_FORMAT, &'a [Filter], &'a [RECT]);
        let cases: [Case<'_>; 5] = [
            ((2560, 1440), fp, fp, shrinking, &[full, letterbox]),
            ((2560, 1440), bgra, bgra, shrinking, &[full]),
            ((1280, 720), bgra, fp, &every, &[full]),
            ((2560, 1440), bgra, fp, &every, &[zoom, pan]),
            ((1920, 1080), fp, fp, &every, &[RECT { left: -200, top: -100, right: 2120, bottom: 1180 }]),
        ];
        for (size, from, to, filters, dests) in cases {
            let source = patterned(&device, size, from);
            for &filter in filters {
                let mut bands = Scaler::new(&device, filter, (1920, 1080), to).unwrap();
                let mut single = Scaler::new(&device, filter, (1920, 1080), to).unwrap();
                for &dest in dests {
                    let width = (dest.right - dest.left).min(1920) as u32;
                    hold_every_row(&mut single, (width, size.1));
                    let expected = single.apply(&source, size, dest).unwrap();
                    let output = bands.apply(&source, size, dest).unwrap();
                    assert!(u32::from(bands.middle_rows) * 2 < size.1, "{filter:?} {dest:?} kept every row");
                    assert!(
                        read_pixels(&device, &output) == read_pixels(&device, &expected),
                        "{filter:?} {size:?} {dest:?}"
                    );
                }
                if size == (1920, 1080) {
                    // a frame drawn from the output itself has to read every row before it clears
                    let dest = dests[0];
                    let output = bands.apply(&bands.output.as_ref().unwrap().0.clone(), size, dest).unwrap();
                    let expected = single.apply(&single.output.as_ref().unwrap().0.clone(), size, dest).unwrap();
                    assert_eq!(u32::from(bands.middle_rows), size.1);
                    assert!(read_pixels(&device, &output) == read_pixels(&device, &expected), "{filter:?} fed back");
                }
            }
        }

        // clip's 1440p scRGB capture into a 1080p recording
        let size = (2560, 1440);
        let source = patterned(&device, size, fp);
        let mut paths = [true, false].map(|every_row| {
            let mut scaler = Scaler::new(&device, Filter::Area, (1920, 1080), fp).unwrap();
            if every_row {
                hold_every_row(&mut scaler, (1920, 1440));
            }
            scaler.apply(&source, size, full).unwrap();
            wait(&device);
            scaler
        });
        let mut samples = [[[0u128; 2]; 2]; 7];
        for (i, pair) in samples.iter_mut().enumerate() {
            for path in [i % 2, 1 - i % 2] {
                let start = Instant::now();
                for _ in 0..4 {
                    paths[path].apply(&source, size, full).unwrap();
                }
                let submit = start.elapsed();
                wait(&device);
                pair[path] = [submit.as_micros(), start.elapsed().as_micros()];
            }
        }
        let medians = |path: usize| {
            [0, 1].map(|metric| {
                let mut values = samples.map(|pair| pair[path][metric]);
                values.sort_unstable();
                values[values.len() / 2]
            })
        };
        let kib = |scaler: &Scaler| texels((scaler.capacity.0, u32::from(scaler.middle_rows))) * 8 / 1024;
        let _ = writeln!(
            std::io::stdout().lock(),
            "WARP Area scRGB 1440p to 1080p median of 7 x 4 frames [submit, complete] us: every row {:?} \
             with {} KiB scratch, bands {:?} with {} KiB",
            medians(0),
            kib(&paths[0]),
            medians(1),
            kib(&paths[1]),
        );
    }

    #[test]
    fn direct_channel_conversion_requires_a_plain_unorm_view() {
        let src = D3D11_TEXTURE2D_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let dst = D3D11_TEXTURE2D_DESC { Format: DXGI_FORMAT_B8G8R8A8_UNORM, ..src };
        assert!(can_blit(&src, &dst, false, Filter::Lanczos));
        let fp = D3D11_TEXTURE2D_DESC { Format: DXGI_FORMAT_R16G16B16A16_FLOAT, ..src };
        assert!(can_blit(&src, &fp, false, Filter::Area));
        assert!(!can_blit(&src, &fp, true, Filter::Lanczos));
        for other in [
            D3D11_TEXTURE2D_DESC { Format: DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, ..src },
            D3D11_TEXTURE2D_DESC { Format: DXGI_FORMAT_R8G8B8A8_SNORM, ..src },
            D3D11_TEXTURE2D_DESC { Format: DXGI_FORMAT_R16G16B16A16_FLOAT, ..src },
            D3D11_TEXTURE2D_DESC { ArraySize: 2, ..src },
            D3D11_TEXTURE2D_DESC { MipLevels: 2, ..src },
            D3D11_TEXTURE2D_DESC { SampleDesc: DXGI_SAMPLE_DESC { Count: 4, Quality: 0 }, ..src },
            D3D11_TEXTURE2D_DESC { BindFlags: 0, ..src },
        ] {
            assert!(!can_blit(&other, &dst, true, Filter::Area));
        }
    }

    #[test]
    fn output_hint_checks_live_identity_and_recovers_from_reordering_and_errors() {
        let hint = OutputHint::new(None);
        let handle = |id| HMONITOR(std::ptr::without_provenance_mut(id));
        let scan = |layout: &[&[usize]], id, peak, fail_once| {
            let reads = Cell::new(0);
            let result = find_output(
                handle(id),
                &hint,
                |a| layout.get(a as usize).copied().ok_or_else(|| Error::from(DXGI_ERROR_NOT_FOUND)),
                |gpu, o| gpu.get(o as usize).copied().ok_or_else(|| Error::from(DXGI_ERROR_NOT_FOUND)),
                |current| {
                    reads.set(reads.get() + 1);
                    if fail_once && reads.get() == 1 {
                        return Err(Error::from(E_FAIL));
                    }
                    Ok(DXGI_OUTPUT_DESC1 { Monitor: handle(current), MaxLuminance: peak, ..Default::default() })
                },
            );
            if let Ok(desc) = &result {
                assert_eq!(desc.Monitor, handle(id));
                assert_eq!(desc.MaxLuminance, peak);
            }
            (result.map(|_| ()).map_err(|e| e.code()), reads.get())
        };
        let original: &[&[usize]] = &[&[1, 2], &[3, 4]];
        assert_eq!(scan(original, 4, 600.0, false), (Ok(()), 4));
        assert_eq!(scan(original, 4, 800.0, false), (Ok(()), 1));
        assert_eq!(scan(original, 1, 300.0, false), (Ok(()), 1));
        assert_eq!(scan(original, 4, 700.0, true), (Ok(()), 5));
        let moved: &[&[usize]] = &[&[1, 4], &[2, 3]];
        assert_eq!(scan(moved, 4, 900.0, false), (Ok(()), 3));
        assert_eq!(scan(moved, 4, 850.0, false), (Ok(()), 1));
        assert_eq!(scan(&[&[4]], 4, 400.0, false), (Ok(()), 1));
        assert_eq!(hint.get(), None);
        assert_eq!(scan(original, 4, 600.0, false), (Ok(()), 4));
        assert_eq!(scan(&[&[1]], 4, 0.0, false), (Err(DXGI_ERROR_NOT_FOUND), 1));
        assert_eq!(hint.get(), None);
        assert_eq!(scan(original, 4, 600.0, true), (Err(E_FAIL), 1));
    }

    #[test]
    fn hdr_polls_skip_sizing_but_read_fresh_paths_and_adapt_to_hotplug() {
        let large = AtomicBool::new(false);
        let poll = |n, m, id| {
            let (mut sizing, mut queries) = (0, 0);
            let found = poll_paths(
                &large,
                || {
                    sizing += 1;
                    Some((n, m))
                },
                |paths, modes| {
                    queries += 1;
                    if paths.len() < n || modes.len() < m {
                        return Err(ERROR_INSUFFICIENT_BUFFER);
                    }
                    paths[n - 1].targetInfo.id = id;
                    Ok(n)
                },
                |paths| Some((paths.len(), paths.last()?.targetInfo.id)),
            );
            assert_eq!(found, Some((n, id)));
            (sizing, queries)
        };
        assert_eq!(poll(1, 2, 10), (0, 1));
        assert_eq!(poll(4, 8, 11), (0, 1));
        assert_eq!(poll(4, 9, 12), (1, 2));
        assert_eq!(poll(6, 12, 13), (1, 1));
        assert_eq!(poll(2, 4, 14), (1, 1));
        assert_eq!(poll(2, 4, 15), (0, 1));
    }

    #[test]
    fn display_poll_retries_only_insufficient_buffers_and_stays_bounded() {
        for (error, expected) in [(ERROR_INSUFFICIENT_BUFFER, 3), (WIN32_ERROR(5), 1)] {
            let mut queries = 0;
            let result = poll_paths(
                &AtomicBool::new(false),
                || Some((5, 10)),
                |_, _| {
                    queries += 1;
                    Err(error)
                },
                |_| Some(()),
            );
            assert_eq!(result, None);
            assert_eq!(queries, expected);
        }
    }

    #[test]
    fn display_names_stop_at_the_first_nul_or_the_buffer_end() {
        let mut name = [65; 32];
        assert_eq!(display_name(&name), &name[..]);
        name[3] = 0;
        assert_eq!(display_name(&name), &[65; 3]);
        name[0] = 0;
        assert!(display_name(&name).is_empty());
    }

    #[test]
    fn white_level_is_thousandths_of_scrgb_white() {
        assert_eq!(white_level(0, 2500), Some(200.0));
        assert_eq!(white_level(0, 0), None);
        assert_eq!(white_level(87, 2500), None);
    }

    #[test]
    fn rolloff_lands_the_peak_on_white() {
        let (knee, soft) = rolloff(Display { hdr: true, sdr_white: 200.0, peak: 1000.0 });
        let excess = 1000.0 / 200.0 - knee;
        assert!((knee + excess / (1.0 + excess / soft) - 1.0).abs() < 1e-6);
        let (knee, _) = rolloff(Display { hdr: true, sdr_white: 400.0, peak: 300.0 });
        assert!(knee > 1e20);
    }
}
