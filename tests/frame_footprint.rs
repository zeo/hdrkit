//! Memory of Clip's recording pipelines at 1080p and 4K: constructed, after the first frame, in
//! steady state, paused with the releasable targets dropped, with the scaler output dropped too,
//! and after drop. WARP keeps textures in system memory, so its private bytes include them. Set
//! HDRKIT_FOOTPRINT_ADAPTER=hardware to run on the default GPU, where DXGI's video memory count
//! (printed after a slash; WARP reports 0) holds most of them instead. Each case gets a fresh
//! device, and every sample unbinds state, waits for the device twice and trims it, repeating
//! until two samples agree, so deferred destruction can't carry memory between phases. This is
//! its own binary so no other test runs in the process.
//! Run with `cargo test --release --test frame_footprint -- --nocapture`.

use std::io::Write;
use std::time::Instant;

use hdrkit::windows::core::Interface;
use hdrkit::windows::Win32::Foundation::{HMODULE, RECT, S_OK};
use hdrkit::windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use hdrkit::windows::Win32::Graphics::Direct3D11::*;
use hdrkit::windows::Win32::Graphics::Dxgi::Common::*;
use hdrkit::windows::Win32::Graphics::Dxgi::{
    IDXGIAdapter3, IDXGIDevice, IDXGIDevice3, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL,
    DXGI_QUERY_VIDEO_MEMORY_INFO,
};
use hdrkit::windows::Win32::System::ProcessStatus::{
    K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use hdrkit::windows::Win32::System::Threading::GetCurrentProcess;
use hdrkit::{Display, Filter, Pq, Scaler, Tonemap};

const PANEL: Display = Display { hdr: true, sdr_white: 200.0, peak: 1000.0 };
// Clip's defaults: Area resampling and six P010 frames in flight.
const FILTER: Filter = Filter::Area;
const IN_FLIGHT: usize = 6;
const FRAMES: usize = 10;

#[derive(Clone, Copy, PartialEq)]
struct Sample {
    private_kib: isize,
    // DXGI's count for this process, where the adapter reports one.
    video_kib: Option<isize>,
}

impl std::ops::Sub for Sample {
    type Output = Self;

    fn sub(self, base: Self) -> Self {
        Self {
            private_kib: self.private_kib - base.private_kib,
            video_kib: self.video_kib.zip(base.video_kib).map(|(a, b)| a - b),
        }
    }
}

impl std::fmt::Display for Sample {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}", self.private_kib)?;
        match self.video_kib {
            Some(video) => write!(f, "/{video}"),
            None => Ok(()),
        }
    }
}

fn sample(device: &ID3D11Device) -> Sample {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
    let size = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    let ok = unsafe {
        K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters as *mut _ as *mut PROCESS_MEMORY_COUNTERS, size)
    };
    assert!(ok.as_bool());
    let video = || unsafe {
        let adapter = device.cast::<IDXGIDevice>()?.GetAdapter()?.cast::<IDXGIAdapter3>()?;
        let mut total = 0;
        for group in [DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL] {
            let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            adapter.QueryVideoMemoryInfo(0, group, &mut info)?;
            total += info.CurrentUsage;
        }
        hdrkit::windows::core::Result::Ok((total / 1024) as isize)
    };
    Sample { private_kib: (counters.PrivateUsage / 1024) as isize, video_kib: video().ok() }
}

// WARP by default, so CI can run it. Set HDRKIT_FOOTPRINT_ADAPTER=hardware to measure the
// default GPU instead, where the video memory count is the one to read.
fn device() -> (ID3D11Device, ID3D11DeviceContext) {
    let hardware = std::env::var("HDRKIT_FOOTPRINT_ADAPTER").is_ok_and(|v| v.eq_ignore_ascii_case("hardware"));
    let driver = if hardware { D3D_DRIVER_TYPE_HARDWARE } else { D3D_DRIVER_TYPE_WARP };
    let (mut device, mut context) = (None, None);
    unsafe {
        D3D11CreateDevice(
            None,
            driver,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .unwrap();
    }
    (device.unwrap(), context.unwrap())
}

// Unbind everything, submit and wait twice (the runtime destroys released resources after the
// work that used them completes), then trim. The converters bind all their state on every draw.
fn settle(device: &ID3D11Device, context: &ID3D11DeviceContext) {
    let mut event = None;
    let desc = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
    unsafe { device.CreateQuery(&desc, Some(&mut event)).unwrap() };
    let event = event.unwrap();
    unsafe { context.ClearState() };
    for _ in 0..2 {
        unsafe {
            context.End(&event);
            context.Flush();
        }
        let start = Instant::now();
        loop {
            // A null destination and zero bytes request status only; S_FALSE means not ready.
            let status =
                unsafe { (context.vtable().GetData)(context.as_raw(), event.as_raw(), std::ptr::null_mut(), 0, 0) };
            status.ok().unwrap();
            if status == S_OK {
                break;
            }
            assert!(start.elapsed().as_secs() < 60, "the device did not complete its work");
            std::thread::yield_now();
        }
    }
    unsafe { device.cast::<IDXGIDevice3>().unwrap().Trim() };
}

// WARP can give memory back a settle later than the release that freed it, so sample until two
// settled samples agree.
fn stable(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Sample {
    settle(device, context);
    let mut last = sample(device);
    for _ in 0..8 {
        settle(device, context);
        let next = sample(device);
        if next == last {
            break;
        }
        last = next;
    }
    last
}

// A capture-pool-like scRGB frame, written once so its memory is committed before the base sample.
fn capture(device: &ID3D11Device, context: &ID3D11DeviceContext, size: (u32, u32)) -> ID3D11Texture2D {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: size.0,
        Height: size.1,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        ..Default::default()
    };
    let (mut texture, mut view) = (None, None);
    unsafe {
        device.CreateTexture2D(&desc, None, Some(&mut texture)).unwrap();
        let texture = texture.as_ref().unwrap();
        device.CreateRenderTargetView(texture, None, Some(&mut view)).unwrap();
        context.ClearRenderTargetView(view.as_ref().unwrap(), &[0.5, 0.5, 0.5, 1.0]);
    }
    texture.unwrap()
}

enum Encode {
    Hdr10(Pq),
    Sdr(Tonemap),
}

// Clip's Pipeline: scale into the encode size, then P010 for HDR10, or tonemap first for H.264.
struct Pipeline {
    scaler: Scaler,
    encode: Encode,
    output: (u32, u32),
}

impl Pipeline {
    fn new(device: &ID3D11Device, output: (u32, u32), hdr10: bool) -> Self {
        let (encode, format) = if hdr10 {
            (Encode::Hdr10(Pq::new(device, output, IN_FLIGHT).unwrap()), DXGI_FORMAT_R16G16B16A16_FLOAT)
        } else {
            (Encode::Sdr(Tonemap::new(device, PANEL).unwrap()), DXGI_FORMAT_B8G8R8A8_UNORM)
        };
        Self { scaler: Scaler::new(device, FILTER, output, format).unwrap(), encode, output }
    }

    fn convert(&mut self, frame: &ID3D11Texture2D, content: (u32, u32)) -> ID3D11Texture2D {
        let full = RECT { left: 0, top: 0, right: self.output.0 as i32, bottom: self.output.1 as i32 };
        match &mut self.encode {
            Encode::Hdr10(pq) => {
                let scaled = self.scaler.apply(frame, content, full).unwrap();
                pq.convert(&scaled, self.output, full, None).unwrap()
            }
            Encode::Sdr(tonemap) => {
                let sdr = tonemap.apply(frame).unwrap();
                self.scaler.apply(&sdr, content, full).unwrap()
            }
        }
    }

    // What a paused recording could give back before `Scaler::release_output` existed.
    fn pause(&mut self) {
        self.scaler.release_scratch();
        match &mut self.encode {
            Encode::Hdr10(pq) => {
                pq.release_targets();
            }
            Encode::Sdr(tonemap) => {
                tonemap.release_target();
            }
        }
    }
}

#[test]
fn recording_footprint_at_1080p_and_4k() {
    let cases = [
        ((1920, 1080), (1920, 1080), true),
        ((1920, 1080), (1920, 1080), false),
        ((2560, 1440), (1920, 1080), true),
        ((2560, 1440), (1920, 1080), false),
        ((3840, 2160), (1920, 1080), true),
        ((3840, 2160), (1920, 1080), false),
        ((3840, 2160), (3840, 2160), true),
        ((3840, 2160), (3840, 2160), false),
    ];
    let mut out = std::io::stdout().lock();
    for (source, output, hdr10) in cases {
        let (device, context) = device();
        let frame = capture(&device, &context, source);
        let base = stable(&device, &context);
        let at = |device: &ID3D11Device, context: &ID3D11DeviceContext| stable(device, context) - base;

        let mut pipeline = Pipeline::new(&device, output, hdr10);
        let constructed = at(&device, &context);

        let clock = Instant::now();
        let first = pipeline.convert(&frame, source);
        let after_first = at(&device, &context);
        let first_ms = clock.elapsed().as_secs_f64() * 1e3;
        drop(first);

        // An encoder may hold every in-flight frame at once.
        let held: Vec<_> = (0..FRAMES).map(|_| pipeline.convert(&frame, source)).collect();
        let steady = at(&device, &context);
        drop(held);

        pipeline.pause();
        let paused = at(&device, &context);
        // Everything the pipeline owns is gone now; only shaders and constants remain.
        pipeline.scaler.release_output();
        let released = at(&device, &context);

        drop(pipeline);
        let dropped = at(&device, &context);

        // Tightly packed bytes of the targets: the scaler output and the P010 ring, or the
        // scaler output and the source-sized tonemap target. Scratch and driver overhead are extra.
        let (w, h) = (output.0 as usize * output.1 as usize, source.0 as usize * source.1 as usize);
        let packed = if hdr10 { w * 8 + IN_FLIGHT * w * 3 } else { w * 4 + h * 4 };
        let _ = writeln!(
            out,
            "frame footprint {}x{} -> {}x{} {}: KiB (private[/video]) constructed {constructed}, first \
             frame {after_first} ({first_ms:.1} ms), steady {steady}, paused {paused}, output released \
             {released}, dropped {dropped}; packed targets {} KiB, scaler output {} KiB",
            source.0,
            source.1,
            output.0,
            output.1,
            if hdr10 { "hdr10" } else { "sdr" },
            packed / 1024,
            w * if hdr10 { 8 } else { 4 } / 1024,
        );
    }
}
