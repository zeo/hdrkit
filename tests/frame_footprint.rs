//! Process memory of Clip's recording pipelines at 1080p and 4K on WARP: constructed, after the
//! first frame, in steady state and paused with every converter's targets released. WARP keeps
//! textures in system memory, so private bytes include them. A hardware driver puts most of them
//! in video memory instead. Each case gets a fresh device, and every sample first unbinds state,
//! waits for WARP and trims the device, so deferred destruction can't carry memory between
//! phases. This is its own binary so no other test runs in the process.
//! Run with `cargo test --release --test frame_footprint -- --nocapture`.

use std::io::Write;
use std::time::Instant;

use hdrkit::windows::core::Interface;
use hdrkit::windows::Win32::Foundation::{HMODULE, RECT, S_OK};
use hdrkit::windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
use hdrkit::windows::Win32::Graphics::Direct3D11::*;
use hdrkit::windows::Win32::Graphics::Dxgi::Common::*;
use hdrkit::windows::Win32::Graphics::Dxgi::IDXGIDevice3;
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

fn private_kib() -> isize {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
    let size = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    let ok = unsafe {
        K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters as *mut _ as *mut PROCESS_MEMORY_COUNTERS, size)
    };
    assert!(ok.as_bool());
    (counters.PrivateUsage / 1024) as isize
}

fn warp() -> (ID3D11Device, ID3D11DeviceContext) {
    let (mut device, mut context) = (None, None);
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
            Some(&mut context),
        )
        .unwrap();
    }
    (device.unwrap(), context.unwrap())
}

// Unbind everything, submit, wait for WARP and trim, so deferred destruction settles. The
// converters bind all the state they use on every draw.
fn settle(device: &ID3D11Device, context: &ID3D11DeviceContext) {
    let mut event = None;
    let desc = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
    unsafe { device.CreateQuery(&desc, Some(&mut event)).unwrap() };
    let event = event.unwrap();
    unsafe {
        context.ClearState();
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
        assert!(start.elapsed().as_secs() < 60, "WARP event did not complete");
        std::thread::yield_now();
    }
    unsafe { device.cast::<IDXGIDevice3>().unwrap().Trim() };
}

// A capture-pool-like scRGB frame. Its contents don't change the footprint.
fn capture(device: &ID3D11Device, size: (u32, u32)) -> ID3D11Texture2D {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: size.0,
        Height: size.1,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)).unwrap() };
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

    // Everything a paused recording can give back without dropping the pipeline.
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
        let (device, context) = warp();
        let frame = capture(&device, source);
        settle(&device, &context);
        let base = private_kib();

        let mut pipeline = Pipeline::new(&device, output, hdr10);
        settle(&device, &context);
        let constructed = private_kib() - base;

        let clock = Instant::now();
        let first = pipeline.convert(&frame, source);
        settle(&device, &context);
        let first_ms = clock.elapsed().as_secs_f64() * 1e3;
        let after_first = private_kib() - base;
        drop(first);

        // An encoder may hold every in-flight frame at once.
        let held: Vec<_> = (0..FRAMES).map(|_| pipeline.convert(&frame, source)).collect();
        settle(&device, &context);
        let steady = private_kib() - base;
        drop(held);

        pipeline.pause();
        settle(&device, &context);
        let paused = private_kib() - base;

        drop(pipeline);
        settle(&device, &context);
        let dropped = private_kib() - base;

        // Tightly packed bytes of what the pipeline keeps: the scaler output and the P010 ring,
        // or the source-sized tonemap target. Scratch and driver overhead are extra.
        let (w, h) = (output.0 as usize * output.1 as usize, source.0 as usize * source.1 as usize);
        let packed = if hdr10 { w * 8 + IN_FLIGHT * w * 3 } else { w * 4 + h * 4 };
        let _ = writeln!(
            out,
            "frame footprint {}x{} -> {}x{} {}: private KiB constructed {constructed}, first frame \
             {after_first} ({first_ms:.1} ms), steady {steady}, paused {paused}, dropped {dropped}; \
             packed targets {} KiB",
            source.0,
            source.1,
            output.0,
            output.1,
            if hdr10 { "hdr10" } else { "sdr" },
            packed / 1024,
        );
    }
}
