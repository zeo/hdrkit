//! Process footprint of loading hdrkit and building every program once, on WARP.
//! This binary uses only the public API, so its imports are the library's own.
//! Run with `cargo test --release --test footprint -- --nocapture`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

use hdrkit::windows::core::w;
use hdrkit::windows::Win32::Foundation::HMODULE;
use hdrkit::windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
use hdrkit::windows::Win32::Graphics::Direct3D11::*;
use hdrkit::windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use hdrkit::windows::Win32::System::LibraryLoader::{GetModuleHandleW, LoadLibraryW};
use hdrkit::windows::Win32::System::ProcessStatus::{
    K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use hdrkit::windows::Win32::System::Threading::GetCurrentProcess;
use hdrkit::{Display, Filter, Pq, Scaler, Tonemap};

// Count the Rust heap: live bytes, its high-water mark and the number of allocations.
struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Relaxed) + layout.size();
        PEAK.fetch_max(live, Relaxed);
        ALLOCATIONS.fetch_add(1, Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static HEAP: Counting = Counting;

#[derive(Clone, Copy, Debug)]
struct Sample {
    private_kib: usize,
    working_set_kib: usize,
    rust_live: usize,
}

fn sample() -> Sample {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
    let size = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    let ok = unsafe {
        K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters as *mut _ as *mut PROCESS_MEMORY_COUNTERS, size)
    };
    assert!(ok.as_bool());
    Sample {
        private_kib: counters.PrivateUsage / 1024,
        working_set_kib: counters.WorkingSetSize / 1024,
        rust_live: LIVE.load(Relaxed),
    }
}

fn compiler_loaded() -> bool {
    unsafe { GetModuleHandleW(w!("d3dcompiler_47.dll")) }.is_ok()
}

fn warp() -> ID3D11Device {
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

// One of each converter and every filter, with the smallest targets.
fn every_program(device: &ID3D11Device) -> (Tonemap, Pq, Vec<Scaler>) {
    let display = Display { hdr: true, sdr_white: 200.0, peak: 1000.0 };
    let tonemap = Tonemap::new(device, display).unwrap();
    let pq = Pq::new(device, (2, 2), 1).unwrap();
    let scalers = [Filter::Bilinear, Filter::Area, Filter::Bicubic, Filter::Lanczos]
        .into_iter()
        .map(|filter| Scaler::new(device, filter, (2, 2), DXGI_FORMAT_B8G8R8A8_UNORM).unwrap())
        .collect();
    (tonemap, pq, scalers)
}

#[test]
fn startup_footprint_of_every_program() {
    let loaded_at_start = compiler_loaded();
    // With shaders from build.rs, the library must not import the compiler.
    #[cfg(hdrkit_prebuilt)]
    assert!(!loaded_at_start, "d3dcompiler_47.dll is mapped at startup");
    let start = sample();
    let device = warp();
    let with_device = sample();

    let before = ALLOCATIONS.load(Relaxed);
    PEAK.store(LIVE.load(Relaxed), Relaxed);
    let clock = Instant::now();
    let cold = every_program(&device);
    let cold_us = clock.elapsed().as_micros();
    let cold_allocations = ALLOCATIONS.load(Relaxed) - before;
    let cold_peak = PEAK.load(Relaxed) - with_device.rust_live;
    let after_cold = sample();
    let loaded_after = compiler_loaded();
    // WARP doesn't load it either, so building every program must not.
    #[cfg(hdrkit_prebuilt)]
    assert!(!loaded_after, "d3dcompiler_47.dll was loaded while creating programs");

    let before = ALLOCATIONS.load(Relaxed);
    let clock = Instant::now();
    let warm = every_program(&device);
    let warm_us = clock.elapsed().as_micros();
    let warm_allocations = ALLOCATIONS.load(Relaxed) - before;
    drop((cold, warm));
    // Heap that outlives every program: process-wide caches.
    let retained = sample().rust_live as isize - with_device.rust_live as isize;

    // What mapping and initializing the compiler alone costs, when nothing loaded it.
    let load = (!loaded_after).then(|| {
        let before = sample();
        unsafe { LoadLibraryW(w!("d3dcompiler_47.dll")) }.unwrap();
        let after = sample();
        let delta = |a: usize, b: usize| a as isize - b as isize;
        (delta(after.private_kib, before.private_kib), delta(after.working_set_kib, before.working_set_kib))
    });

    let _ = writeln!(
        std::io::stdout().lock(),
        "footprint: d3dcompiler_47 loaded [start, after programs] {:?}; process [private, working set] KiB: \
         start [{}, {}], WARP device [{}, {}], after cold programs [{}, {}]; cold programs {cold_us} us, \
         {cold_allocations} allocations, Rust heap peak {cold_peak} B; warm programs {warm_us} us, \
         {warm_allocations} allocations; Rust heap retained {retained} B; loading the compiler alone \
         [private, working set] KiB {load:?}",
        [loaded_at_start, loaded_after],
        start.private_kib,
        start.working_set_kib,
        with_device.private_kib,
        with_device.working_set_kib,
        after_cold.private_kib,
        after_cold.working_set_kib,
    );
}
