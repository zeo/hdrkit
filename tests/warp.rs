//! The shaders run on WARP, the software rasterizer every windows install ships, so these need no GPU.

use hdrkit::windows::Win32::Foundation::{E_INVALIDARG, E_OUTOFMEMORY, HMODULE, RECT};
use hdrkit::windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
use hdrkit::windows::Win32::Graphics::Direct3D11::*;
use hdrkit::windows::Win32::Graphics::Dxgi::Common::*;
use hdrkit::{Display, Filter, Pq, Scaler, Tonemap, SCRGB_WHITE};

const PANEL: Display = Display { hdr: true, sdr_white: 200.0, peak: 1000.0 };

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

fn upload(device: &ID3D11Device, size: (u32, u32), format: DXGI_FORMAT, bytes: &[u8]) -> ID3D11Texture2D {
    upload_with_extra_mip(device, size, format, bytes, false)
}

fn upload_with_extra_mip(
    device: &ID3D11Device,
    size: (u32, u32),
    format: DXGI_FORMAT,
    bytes: &[u8],
    extra_mip: bool,
) -> ID3D11Texture2D {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: size.0,
        Height: size.1,
        MipLevels: 1 + u32::from(extra_mip),
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let data = D3D11_SUBRESOURCE_DATA {
        pSysMem: bytes.as_ptr() as _,
        SysMemPitch: bytes.len() as u32 / size.1,
        SysMemSlicePitch: 0,
    };
    let mut texture = None;
    // If requested, initialize the unused smaller mip from the same
    // top-left rows and row pitch. Scaler loads only mip zero.
    let levels = [data; 2];
    unsafe { device.CreateTexture2D(&desc, Some(levels.as_ptr()), Some(&mut texture)).unwrap() };
    texture.unwrap()
}

/// Rows of `texture` on the CPU, both planes for P010, and the row pitch.
fn read((device, context): &(ID3D11Device, ID3D11DeviceContext), texture: &ID3D11Texture2D) -> (Vec<u8>, usize) {
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        let rows = if desc.Format == DXGI_FORMAT_P010 { desc.Height * 3 / 2 } else { desc.Height } as usize;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut staging = None;
        device.CreateTexture2D(&desc, None, Some(&mut staging)).unwrap();
        let staging = staging.unwrap();
        context.CopyResource(&staging, texture);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).unwrap();
        let pitch = mapped.RowPitch as usize;
        let bytes = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * rows).to_vec();
        context.Unmap(&staging, 0);
        (bytes, pitch)
    }
}

/// A 2x2 scRGB texture of one grey level, given in nits.
fn scrgb(device: &ID3D11Device, nits: f32) -> ID3D11Texture2D {
    let v = half(nits / SCRGB_WHITE);
    let pixel = [v, v, v, half(1.0)].map(u16::to_le_bytes).concat();
    upload(device, (2, 2), DXGI_FORMAT_R16G16B16A16_FLOAT, &pixel.repeat(4))
}

/// f32 to IEEE half, for positive normal values
fn half(value: f32) -> u16 {
    let bits = value.to_bits();
    let exponent = ((bits >> 23) & 0xff) as i32 - 127 + 15;
    ((exponent.clamp(1, 30) as u16) << 10) | ((bits >> 13) & 0x3ff) as u16
}

fn srgb_to_linear(code: u8) -> f32 {
    let v = code as f32 / 255.0;
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// SMPTE ST 2084, written apart from the shader so the two can disagree
fn pq_code(nits: f32) -> u32 {
    let y = (nits / 10_000.0).powf(0.159_301_76);
    let e = ((0.835_937_5 + 18.851_563 * y) / (1.0 + 18.6875 * y)).powf(78.84375);
    (64.0 + 876.0 * e).round() as u32
}

#[test]
fn tonemap_keeps_sdr_grey_and_puts_the_panel_peak_on_white() {
    let gpu = warp();
    let mut tonemap = Tonemap::new(&gpu.0, PANEL).unwrap();
    let grey = srgb_to_linear(128) * PANEL.sdr_white;
    let mut level = |nits: f32| read(&gpu, &tonemap.apply(&scrgb(&gpu.0, nits)).unwrap()).0[1];
    let sdr = level(grey);
    assert!(sdr.abs_diff(128) <= 1, "grey came out as {sdr}");
    assert_eq!(level(PANEL.peak), 255);
    let highlight = level(PANEL.sdr_white * 1.25);
    assert!((236..255).contains(&highlight), "a highlight above sdr white came out as {highlight}");
}

#[test]
fn tonemap_content_matches_the_full_frame_crop_without_scaling_padding() {
    let gpu = warp();
    let mut tonemap = Tonemap::new(&gpu.0, PANEL).unwrap();
    let pixels: Vec<_> = (1..=20)
        .flat_map(|i| [half(i as f32 * 0.25), half(1.0), half(4.0 / i as f32), half(1.0)])
        .flat_map(u16::to_le_bytes)
        .collect();
    let src = upload(&gpu.0, (5, 4), DXGI_FORMAT_R16G16B16A16_FLOAT, &pixels);
    let full = tonemap.apply(&src).unwrap();
    let (bytes, pitch) = read(&gpu, &full);
    for (content, expected) in [((9, 8), (5, 4)), ((0, 3), (1, 3)), ((4, 0), (4, 1)), ((3, 2), (3, 2))] {
        let cropped = tonemap.apply_content(&src, content).unwrap();
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { cropped.GetDesc(&mut desc) };
        assert_eq!((desc.Width, desc.Height), expected);
        let width = expected.0 as usize * 4;
        let reference: Vec<_> =
            bytes.chunks_exact(pitch).take(expected.1 as usize).flat_map(|row| &row[..width]).copied().collect();
        check_pixels(&gpu, &cropped, width, &reference);
        assert_eq!(tonemap.apply_content(&src, content).unwrap(), cropped);
    }
    let restored = tonemap.apply(&src).unwrap();
    let expected: Vec<_> = bytes.chunks_exact(pitch).flat_map(|row| &row[..20]).copied().collect();
    check_pixels(&gpu, &restored, 20, &expected);
}

#[test]
fn a_followed_display_matches_a_tonemap_built_for_it() {
    let gpu = warp();
    let dimmer = Display { sdr_white: 120.0, peak: 600.0, ..PANEL };
    let mut followed = Tonemap::new(&gpu.0, PANEL).unwrap();
    let mut fresh = Tonemap::new(&gpu.0, dimmer).unwrap();
    let before = read(&gpu, &followed.apply(&scrgb(&gpu.0, 150.0)).unwrap()).0[1];
    followed.follow(dimmer);
    for nits in [60.0, 150.0, 400.0] {
        let frame = scrgb(&gpu.0, nits);
        let (a, b) =
            (read(&gpu, &followed.apply(&frame).unwrap()).0[1], read(&gpu, &fresh.apply(&frame).unwrap()).0[1]);
        assert_eq!(a, b, "{nits} nits");
    }
    assert_ne!(before, read(&gpu, &followed.apply(&scrgb(&gpu.0, 150.0)).unwrap()).0[1]);
}

#[test]
fn unchanged_color_constants_are_rebound_after_another_draw() {
    let gpu = warp();
    let mut tonemap = Tonemap::new(&gpu.0, PANEL).unwrap();
    let mut pq = Pq::new(&gpu.0, (2, 2), 2).unwrap();
    let full = RECT { left: 0, top: 0, right: 2, bottom: 2 };
    let grey = scrgb(&gpu.0, srgb_to_linear(128) * PANEL.sdr_white);
    let white = upload(&gpu.0, (2, 2), DXGI_FORMAT_B8G8R8A8_UNORM, &[255; 16]);
    for nits in [203.0, 203.0, 400.0, 400.0, 203.0] {
        let sdr = tonemap.apply(&grey).unwrap();
        assert!(read(&gpu, &sdr).0[1].abs_diff(128) <= 1);
        let hdr = pq.convert(&white, (2, 2), full, Some(nits)).unwrap();
        let (bytes, _) = read(&gpu, &hdr);
        let luma = u16::from_le_bytes([bytes[0], bytes[1]]) as u32 >> 6;
        assert!(luma.abs_diff(pq_code(nits)) <= 1, "{nits} nits gave luma {luma}");
    }
}

#[test]
fn captures_left_bound_as_render_targets_match_unbound_input() {
    let gpu = warp();
    let fp = DXGI_FORMAT_R16G16B16A16_FLOAT;
    let rgba = DXGI_FORMAT_R8G8B8A8_UNORM;
    let full = RECT { left: 0, top: 0, right: 8, bottom: 8 };
    let small = RECT { right: 4, bottom: 4, ..full };
    // Scaler outputs have both render-target and shader-resource bindings.
    let renderable = |format, pixels: &[u8]| {
        let input = upload(&gpu.0, (8, 8), format, pixels);
        Scaler::new(&gpu.0, Filter::Area, (8, 8), format).unwrap().apply(&input, (8, 8), full).unwrap()
    };
    let hdr_pixels: Vec<_> = (1..=64)
        .flat_map(|i| [half(i as f32 / 8.0), half(1.0), half(0.25), half(1.0)])
        .flat_map(u16::to_le_bytes)
        .collect();
    let hdr = renderable(fp, &hdr_pixels);
    let sdr = renderable(rgba, &[180, 90, 45, 255].repeat(64));
    let check = |source: &ID3D11Texture2D, row: usize, draw: &mut dyn FnMut() -> ID3D11Texture2D| {
        let mut target = None;
        unsafe { gpu.0.CreateRenderTargetView(source, None, Some(&mut target)).unwrap() };
        let (bytes, pitch) = read(&gpu, &draw());
        let expected: Vec<_> = bytes.chunks_exact(pitch).flat_map(|r| &r[..row]).copied().collect();
        for _ in 0..4 {
            // Simulate an upstream compositor leaving its output on this
            // device's immediate context, including on ring wraparound.
            unsafe { gpu.1.OMSetRenderTargets(Some(std::slice::from_ref(&target)), None) };
            check_pixels(&gpu, &draw(), row, &expected);
        }
    };
    let mut tonemap = Tonemap::new(&gpu.0, PANEL).unwrap();
    check(&hdr, 32, &mut || tonemap.apply(&hdr).unwrap());
    let mut pq = Pq::new(&gpu.0, (4, 4), 3).unwrap();
    for (input, white) in [(&hdr, None), (&sdr, Some(203.0)), (&hdr, None)] {
        check(input, 8, &mut || pq.convert(input, (8, 8), small, white).unwrap());
    }
    for filter in [Filter::Bilinear, Filter::Lanczos] {
        let mut scaler = Scaler::new(&gpu.0, filter, (4, 4), fp).unwrap();
        check(&hdr, 32, &mut || scaler.apply(&hdr, (8, 8), small).unwrap());
    }
}

#[test]
fn shared_geometry_shader_cannot_discard_the_fullscreen_triangle() {
    use hdrkit::windows::core::s;
    use hdrkit::windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;

    let gpu = warp();
    // Simulate an overlay stage that moves our triangle offscreen.
    let overlay = br#"
        struct Vertex { float4 pos : SV_Position; float2 uv : TEXCOORD; };
        [maxvertexcount(3)]
        void gs(triangle Vertex vertices[3], inout TriangleStream<Vertex> outputStream) {
            for (int i = 0; i < 3; ++i) {
                Vertex v = vertices[i];
                v.pos.x += 8 * v.pos.w;
                outputStream.Append(v);
            }
        }
    "#;
    let shader = unsafe {
        let mut code = None;
        D3DCompile(
            overlay.as_ptr().cast(),
            overlay.len(),
            None,
            None,
            None,
            s!("gs"),
            s!("gs_5_0"),
            0,
            0,
            &mut code,
            None,
        )
        .unwrap();
        let blob = code.unwrap();
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize());
        let mut shader = None;
        gpu.0.CreateGeometryShader(bytes, None, Some(&mut shader)).unwrap();
        shader.unwrap()
    };
    let fp = DXGI_FORMAT_R16G16B16A16_FLOAT;
    let solid = |rgb: [f32; 3]| {
        let pixel = [rgb[0], rgb[1], rgb[2], 1.0].map(half).map(u16::to_le_bytes).concat();
        upload(&gpu.0, (8, 8), fp, &pixel.repeat(64))
    };
    let red = solid([5.0, 0.5, 0.25]);
    let blue = solid([0.25, 0.5, 5.0]);
    let check = |row: usize, draw: &mut dyn FnMut(&ID3D11Texture2D) -> ID3D11Texture2D| {
        let pixels = |output| {
            let (bytes, pitch) = read(&gpu, &output);
            bytes.chunks_exact(pitch).flat_map(|r| &r[..row]).copied().collect::<Vec<_>>()
        };
        let expected = pixels(draw(&red));
        for _ in 0..2 {
            // Overwrite the reused output so a discarded draw cannot pass.
            assert_ne!(pixels(draw(&blue)), expected);
            let mut active = None;
            unsafe {
                gpu.1.GSSetShader(&shader, None);
                gpu.1.GSGetShader(&mut active, None, None);
            }
            assert_eq!(active.as_ref(), Some(&shader));
            assert_eq!(pixels(draw(&red)), expected);
        }
    };
    let mut tonemap = Tonemap::new(&gpu.0, PANEL).unwrap();
    check(32, &mut |input| tonemap.apply(input).unwrap());
    let small = RECT { left: 0, top: 0, right: 4, bottom: 4 };
    let mut pq = Pq::new(&gpu.0, (4, 4), 1).unwrap();
    check(8, &mut |input| pq.convert(input, (8, 8), small, None).unwrap());
    for filter in [Filter::Bilinear, Filter::Lanczos] {
        let mut scaler = Scaler::new(&gpu.0, filter, (4, 4), fp).unwrap();
        check(32, &mut |input| scaler.apply(input, (8, 8), small).unwrap());
    }
}

fn staging_input(device: &ID3D11Device) -> ID3D11Texture2D {
    // A real staging texture can be read back, but not sampled by a shader.
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 4,
        Height: 4,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_STAGING,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        ..Default::default()
    };
    let mut invalid = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut invalid)).unwrap() };
    invalid.unwrap()
}

#[test]
fn rejected_resizes_neither_allocate_scratch_nor_reset_its_retirement() {
    let gpu = warp();
    let grey = scrgb(&gpu.0, 100.0);
    let invalid = staging_input(&gpu.0);
    let full = RECT { left: 0, top: 0, right: 2, bottom: 2 };
    let mut scaler = Scaler::new(&gpu.0, Filter::Area, (2, 2), DXGI_FORMAT_R16G16B16A16_FLOAT).unwrap();
    // A 3x3 capture needs both passes. A staging input must not allocate
    // scratch or reset the direct-frame count while scratch is retiring.
    assert!(scaler.apply(&invalid, (3, 3), full).is_err());
    assert!(!scaler.release_scratch());
    let large = upload(&gpu.0, (3, 3), DXGI_FORMAT_R16G16B16A16_FLOAT, &[0; 3 * 3 * 8]);
    scaler.apply(&large, (3, 3), full).unwrap();
    for _ in 0..59 {
        scaler.apply(&grey, (2, 2), full).unwrap();
    }
    assert!(scaler.apply(&invalid, (3, 3), full).is_err());
    let restored = scaler.apply(&grey, (2, 2), full).unwrap();
    assert!(!scaler.release_scratch());
    let (bytes, pitch) = read(&gpu, &grey);
    let expected: Vec<_> = bytes.chunks_exact(pitch).flat_map(|row| &row[..16]).copied().collect();
    check_pixels(&gpu, &restored, 16, &expected);
}

#[test]
fn rejected_inputs_do_not_rotate_encoder_targets_or_replace_the_sdr_cache() {
    let gpu = warp();
    let invalid = staging_input(&gpu.0);
    let grey = scrgb(&gpu.0, 100.0);
    let bright = scrgb(&gpu.0, 800.0);
    let mut tonemap = Tonemap::new(&gpu.0, PANEL).unwrap();
    let cached = tonemap.apply(&grey).unwrap();
    assert!(tonemap.apply(&invalid).is_err());
    assert_eq!(tonemap.apply(&bright).unwrap(), cached);
    assert!(tonemap.release_target());
    assert!(tonemap.apply_content(&invalid, (3, 3)).is_err());
    assert!(!tonemap.release_target());

    let mut pq = Pq::new(&gpu.0, (2, 2), 3).unwrap();
    let full = RECT { left: 0, top: 0, right: 2, bottom: 2 };
    let held = pq.convert(&grey, (2, 2), full, None).unwrap();
    let (bytes, pitch) = read(&gpu, &held);
    let expected: Vec<_> = bytes.chunks_exact(pitch).flat_map(|row| &row[..4]).copied().collect();
    for _ in 0..2 {
        assert!(pq.convert(&invalid, (4, 4), full, None).is_err());
    }
    let second = pq.convert(&bright, (2, 2), full, None).unwrap();
    let third = pq.convert(&bright, (2, 2), full, None).unwrap();
    assert!(held != second && held != third && second != third);
    check_pixels(&gpu, &held, 4, &expected);
    assert_eq!(pq.convert(&bright, (2, 2), full, None).unwrap(), held);
    assert_eq!(pq.release_targets(), 3);
    assert!(pq.convert(&invalid, (4, 4), full, None).is_err());
    assert_eq!(pq.release_targets(), 0);
    check_pixels(&gpu, &pq.convert(&grey, (2, 2), full, None).unwrap(), 4, &expected);
}

#[test]
fn switching_outputs_can_release_inactive_targets_without_recycling_held_frames() {
    let gpu = warp();
    let mut tonemap = Tonemap::new(&gpu.0, PANEL).unwrap();
    let mut pq = Pq::new(&gpu.0, (2, 2), 3).unwrap();
    let full = RECT { left: 0, top: 0, right: 2, bottom: 2 };
    let grey = scrgb(&gpu.0, 100.0);
    let white = upload(&gpu.0, (2, 2), DXGI_FORMAT_B8G8R8A8_UNORM, &[255; 16]);
    let snapshot = |texture: &ID3D11Texture2D, row: usize| {
        let (bytes, pitch) = read(&gpu, texture);
        bytes.chunks_exact(pitch).flat_map(|line| &line[..row]).copied().collect::<Vec<_>>()
    };

    let held_hdr = pq.convert(&grey, (2, 2), full, None).unwrap();
    let hdr = snapshot(&held_hdr, 4);
    assert_eq!(pq.release_targets(), 1);
    assert_eq!(pq.release_targets(), 0);
    assert!(!tonemap.release_target());
    let held_sdr = tonemap.apply(&grey).unwrap();
    let sdr = snapshot(&held_sdr, 8);
    assert!(tonemap.release_target());
    assert!(!tonemap.release_target());

    let first = pq.convert(&white, (2, 2), full, Some(203.0)).unwrap();
    assert_ne!(first, held_hdr);
    let second = pq.convert(&grey, (2, 2), full, None).unwrap();
    check_pixels(&gpu, &second, 4, &hdr);
    let third = pq.convert(&grey, (2, 2), full, None).unwrap();
    assert!(first != second && first != third && second != third);
    assert_eq!(first, pq.convert(&grey, (2, 2), full, None).unwrap());
    assert_eq!(pq.release_targets(), 3);
    pq.convert(&white, (2, 2), full, Some(203.0)).unwrap();
    assert_eq!(pq.release_targets(), 1);
    let resumed = tonemap.apply(&grey).unwrap();
    assert_ne!(resumed, held_sdr);
    check_pixels(&gpu, &resumed, 8, &sdr);
    tonemap.apply(&scrgb(&gpu.0, 1000.0)).unwrap();
    check_pixels(&gpu, &held_sdr, 8, &sdr);
    check_pixels(&gpu, &held_hdr, 4, &hdr);
}

// Each trial starts with a warm HDR session, switches to SDR for eight
// frames, then back to HDR for two full turns of the four-target ring.
fn mixed_output_run(size: (u32, u32)) {
    use std::io::Write;
    use std::time::Instant;

    let gpu = warp();
    let event = batch_event(&gpu.0);
    let (width, height) = size;
    let full = RECT { left: 0, top: 0, right: width as i32, bottom: height as i32 };
    let row: Vec<_> = (0..width)
        .flat_map(|x| {
            let t = (x + 1) as f32 / width as f32;
            [half(t * 12.5), half(1.0 / (1.0 + t)), half(t * 2.5), half(1.0)]
        })
        .flat_map(u16::to_le_bytes)
        .collect();
    let source = upload(&gpu.0, size, DXGI_FORMAT_R16G16B16A16_FLOAT, &row.repeat(height as usize));
    let row: Vec<_> = (0..width).flat_map(|x| [x as u8, 128, 255 - x as u8, 255]).collect();
    let desktop = upload(&gpu.0, size, DXGI_FORMAT_B8G8R8A8_UNORM, &row.repeat(height as usize));
    let elapsed = |start: Instant| {
        let submitted = start.elapsed();
        finish_batch(&gpu.1, &event);
        [submitted.as_micros(), start.elapsed().as_micros()]
    };
    // Keep CPU reference bytes, never texture handles, across switches.
    let mut reference: [Option<Vec<u8>>; 3] = [None, None, None];
    let mut check = |index: usize, output: ID3D11Texture2D, row: usize| {
        if let Some(expected) = &reference[index] {
            check_pixels(&gpu, &output, row, expected);
        } else {
            let (bytes, pitch) = read(&gpu, &output);
            reference[index] = Some(bytes.chunks_exact(pitch).flat_map(|r| &r[..row]).copied().collect::<Vec<_>>());
        }
    };
    // Alternate policy order. Build only one session at a time so an
    // unrelated ring isn't held throughout the release measurements.
    let mut samples = [[[[0u128; 2]; 2]; 2]; 5];
    for (i, pair) in samples.iter_mut().enumerate() {
        for policy in [i % 2, 1 - i % 2] {
            let trim = policy == 1;
            let mut tonemap = Tonemap::new(&gpu.0, PANEL).unwrap();
            let mut pq = Pq::new(&gpu.0, size, 4).unwrap();
            tonemap.apply(&source).unwrap();
            for _ in 0..4 {
                pq.convert(&source, size, full, None).unwrap();
            }
            finish_batch(&gpu.1, &event);
            // No dormant SDR target when the release policy starts in HDR.
            if trim {
                assert!(tonemap.release_target());
            }

            let start = Instant::now();
            if trim {
                assert_eq!(pq.release_targets(), 4);
            }
            for _ in 1..8 {
                tonemap.apply(&source).unwrap();
            }
            let sdr = tonemap.apply(&source).unwrap();
            pair[policy][0] = elapsed(start);
            check(0, sdr, width as usize * 4);

            let start = Instant::now();
            if trim {
                assert!(tonemap.release_target());
            }
            for _ in 0..3 {
                pq.convert(&desktop, size, full, Some(203.0)).unwrap();
                pq.convert(&source, size, full, None).unwrap();
            }
            let from_srgb = pq.convert(&desktop, size, full, Some(203.0)).unwrap();
            let from_scrgb = pq.convert(&source, size, full, None).unwrap();
            pair[policy][1] = elapsed(start);
            assert_ne!(from_srgb, from_scrgb);
            check(1, from_srgb, width as usize * 2);
            check(2, from_scrgb, width as usize * 2);
            assert_eq!(pq.release_targets(), 4);
            assert_eq!(tonemap.release_target(), !trim);
        }
    }
    assert!(reference[1] != reference[2]);
    for (mode, label) in ["SDR", "HDR"].into_iter().enumerate() {
        let medians = |policy: usize| {
            [0, 1].map(|metric| {
                let mut values = samples.map(|pair| pair[policy][mode][metric]);
                values.sort_unstable();
                values[values.len() / 2]
            })
        };
        let _ = writeln!(
            std::io::stdout().lock(),
            "WARP {size:?} switch to {label} median of 5 x 8 frames [submit, complete] us: retained {:?}, released {:?}",
            medians(0), medians(1)
        );
    }
}

#[test]
fn mixed_outputs_match_with_or_without_target_retirement() {
    mixed_output_run((1280, 720));
}

#[test]
#[ignore = "opt-in 4K WARP workload"]
fn benchmark_mixed_outputs_4k() {
    mixed_output_run((3840, 2160));
}

// Measure submission separately from a synchronized first frame. Keep
// shader compilation and source upload out of both paths. These are WARP
// diagnostics, not hardware performance thresholds.
fn pq_startup_run(size: (u32, u32)) {
    use std::hash::{DefaultHasher, Hasher};
    use std::io::Write;
    use std::time::Instant;

    let gpu = warp();
    let (width, height) = size;
    let full = RECT { left: 0, top: 0, right: width as i32, bottom: height as i32 };
    let row: Vec<_> = (0..width)
        .flat_map(|x| [half((x + 1) as f32 * 8.0 / width as f32), half(1.0), half(0.5), half(1.0)])
        .flat_map(u16::to_le_bytes)
        .collect();
    let source = upload(&gpu.0, size, DXGI_FORMAT_R16G16B16A16_FLOAT, &row.repeat(height as usize));
    let mut warm = Pq::new(&gpu.0, size, 1).unwrap();
    read(&gpu, &warm.convert(&source, size, full, None).unwrap());
    drop(warm);
    let event = batch_event(&gpu.0);

    let mut expected = None;
    let mut times = [[[0u128; 5]; 3]; 2];
    for i in 0..5 {
        for refill in [i % 2 == 0, i % 2 != 0] {
            let start = Instant::now();
            let mut pq = Pq::new(&gpu.0, size, 4).unwrap();
            let setup = start.elapsed();
            if refill {
                for _ in 0..4 {
                    pq.convert(&source, size, full, None).unwrap();
                }
                finish_batch(&gpu.1, &event);
                assert_eq!(pq.release_targets(), 4);
            }
            let start = Instant::now();
            let output = pq.convert(&source, size, full, None).unwrap();
            let submit = start.elapsed();
            let (bytes, pitch) = read(&gpu, &output);
            let synced = start.elapsed();
            assert_eq!(pq.release_targets(), 1);
            let mut hash = DefaultHasher::new();
            for row in bytes.chunks_exact(pitch) {
                hash.write(&row[..width as usize * 2]);
            }
            let actual = hash.finish();
            assert_eq!(*expected.get_or_insert(actual), actual);
            for (samples, elapsed) in times[usize::from(refill)].iter_mut().zip([setup, submit, synced]) {
                samples[i] = elapsed.as_micros();
            }
        }
    }
    let medians = times.map(|metrics| {
        metrics.map(|mut samples| {
            samples.sort_unstable();
            samples[2]
        })
    });
    // Keep one summary in CI logs, even when the harness captures println!.
    let _ = writeln!(
        std::io::stdout().lock(),
        "WARP PQ {width}x{height} median of 5 [setup, first submit, first + readback] us: new {:?}, released {:?}",
        medians[0],
        medians[1]
    );
}

#[test]
fn pq_first_frame_matches_on_a_new_or_a_released_ring() {
    pq_startup_run((1920, 1080));
}

#[test]
#[ignore = "opt-in 4K WARP workload"]
fn benchmark_pq_startup_4k() {
    pq_startup_run((3840, 2160));
}

#[test]
fn pq_rejects_invalid_target_rings() {
    let (device, _) = warp();
    let error = |size, count| Pq::new(&device, size, count).err().map(|e| e.code());
    assert_eq!(error((2, 2), 0), Some(E_INVALIDARG));
    assert_eq!(error((2, 2), usize::MAX), Some(E_OUTOFMEMORY));
    for size in [(0, 2), (2, 0), (3, 2), (2, 3), (16386, 2), (2, 16386)] {
        assert_eq!(error(size, 1), Some(E_INVALIDARG), "{size:?}");
    }
}

#[test]
fn pq_rejects_minimized_destinations_without_refilling_or_advancing_the_ring() {
    let gpu = warp();
    let mut pq = Pq::new(&gpu.0, (8, 4), 2).unwrap();
    let red = upload(&gpu.0, (2, 2), DXGI_FORMAT_R8G8B8A8_UNORM, &[255, 0, 0, 255].repeat(4));
    let full = RECT { left: 0, top: 0, right: 8, bottom: 4 };
    let convert = |pq: &mut Pq, dest| pq.convert(&red, (2, 2), dest, Some(203.0));
    assert_eq!(pq.release_targets(), 0);
    for dest in [
        RECT { right: 0, bottom: 0, ..full },
        RECT { bottom: 1, ..full },
        RECT { right: D3D11_VIEWPORT_BOUNDS_MAX as i32 + 1, ..full },
    ] {
        assert_eq!(convert(&mut pq, dest).unwrap_err().code(), E_INVALIDARG);
    }
    assert_eq!(pq.release_targets(), 0);

    // Clipping a solid frame at the left edge should match an inset of
    // the same visible width, including black padding on both planes.
    let first = convert(&mut pq, RECT { right: 6, ..full }).unwrap();
    let (bytes, pitch) = read(&gpu, &first);
    let expected: Vec<_> = bytes.chunks_exact(pitch).flat_map(|row| &row[..16]).copied().collect();
    assert_eq!(convert(&mut pq, RECT { left: 8, ..full }).unwrap_err().code(), E_INVALIDARG);
    let second = convert(&mut pq, RECT { left: -2, right: 6, ..full }).unwrap();
    assert_ne!(first, second);
    check_pixels(&gpu, &second, 16, &expected);
    assert_eq!(convert(&mut pq, full).unwrap(), first);
}

#[test]
fn pq_writes_st_2084_codes_with_neutral_chroma() {
    let gpu = warp();
    let mut pq = Pq::new(&gpu.0, (2, 2), 1).unwrap();
    let full = RECT { left: 0, top: 0, right: 2, bottom: 2 };
    for nits in [203.0, 1000.0] {
        let (p010, pitch) = read(&gpu, &pq.convert(&scrgb(&gpu.0, nits), (2, 2), full, None).unwrap());
        let sample = |at: usize| u16::from_le_bytes([p010[at], p010[at + 1]]) as u32 >> 6;
        assert!(sample(0).abs_diff(pq_code(nits)) <= 1, "{nits} nits gave luma {}", sample(0));
        assert!(sample(2 * pitch).abs_diff(512) <= 1 && sample(2 * pitch + 2).abs_diff(512) <= 1);
    }
}

#[test]
fn pq_places_srgb_white_at_the_given_nits() {
    let gpu = warp();
    let mut pq = Pq::new(&gpu.0, (2, 2), 1).unwrap();
    let full = RECT { left: 0, top: 0, right: 2, bottom: 2 };
    let white = upload(&gpu.0, (2, 2), DXGI_FORMAT_B8G8R8A8_UNORM, &[255; 16]);
    let (p010, _) = read(&gpu, &pq.convert(&white, (2, 2), full, Some(203.0)).unwrap());
    let luma = u16::from_le_bytes([p010[0], p010[1]]) as u32 >> 6;
    assert!(luma.abs_diff(pq_code(203.0)) <= 1, "luma {luma}");
}

#[test]
fn pq_upscales_padded_content_like_a_tightly_cropped_source_on_both_planes() {
    let gpu = warp();
    let mut pq = Pq::new(&gpu.0, (8, 8), 1).unwrap();
    let full = RECT { left: 0, top: 0, right: 8, bottom: 8 };
    for (format, white) in [(DXGI_FORMAT_R8G8B8A8_UNORM, Some(203.0)), (DXGI_FORMAT_R16G16B16A16_FLOAT, None)] {
        let source = |w, h| {
            let mut pixels = Vec::new();
            for y in 0..h {
                for x in 0..w {
                    let color = if x < 2 && y < 2 { [32 + x * 64, 32 + y * 96, 24, 255] } else { [0, 0, 255, 255] };
                    if white.is_some() {
                        pixels.extend(color.map(|c| c as u8));
                    } else {
                        pixels.extend(color.into_iter().flat_map(|c| half(c as f32 / 64.0).to_le_bytes()));
                    }
                }
            }
            upload(&gpu.0, (w, h), format, &pixels)
        };
        let reference = pq.convert(&source(2, 2), (2, 2), full, white).unwrap();
        let (bytes, pitch) = read(&gpu, &reference);
        let expected: Vec<_> = bytes.chunks_exact(pitch).flat_map(|row| &row[..16]).copied().collect();
        for (w, h) in [(4, 2), (2, 4), (4, 4), (2, 2)] {
            let frame = pq.convert(&source(w, h), (2, 2), full, white).unwrap();
            check_pixels(&gpu, &frame, 16, &expected);
        }
    }
}

#[test]
fn offscreen_pq_frames_clear_both_planes_and_respect_held_slots() {
    let gpu = warp();
    let mut pq = Pq::new(&gpu.0, (8, 4), 3).unwrap();
    let full = RECT { left: 0, top: 0, right: 8, bottom: 4 };
    let hidden = [
        RECT { left: -3, right: 0, ..full },
        RECT { left: 8, right: 11, ..full },
        RECT { top: -3, bottom: 0, ..full },
        RECT { top: 4, bottom: 7, ..full },
    ];
    let red = upload(&gpu.0, (2, 2), DXGI_FORMAT_R8G8B8A8_UNORM, &[255, 0, 0, 255].repeat(4));
    let invalid = staging_input(&gpu.0);
    let convert = |pq: &mut Pq, dest| pq.convert(&red, (2, 2), dest, Some(203.0)).unwrap();
    let reject = |pq: &mut Pq| assert!(pq.convert(&invalid, (2, 2), hidden[0], None).is_err());
    let black = [(64u16 << 6).to_le_bytes().repeat(32), (512u16 << 6).to_le_bytes().repeat(16)].concat();
    assert_eq!(pq.release_targets(), 0);
    reject(&mut pq);
    assert_eq!(pq.release_targets(), 0);
    let first = convert(&mut pq, full);
    let (bytes, pitch) = read(&gpu, &first);
    let original: Vec<_> = bytes.chunks_exact(pitch).flat_map(|row| &row[..16]).copied().collect();
    reject(&mut pq);
    let second = convert(&mut pq, hidden[0]);
    let third = convert(&mut pq, hidden[1]);
    assert!(first != second && second != third && first != third);
    check_pixels(&gpu, &first, 16, &original);
    check_pixels(&gpu, &second, 16, &black);
    check_pixels(&gpu, &third, 16, &black);
    // Refill each slot with non-neutral chroma before clearing it again.
    for dest in hidden {
        for slot in [&first, &second, &third] {
            assert_eq!(&convert(&mut pq, full), slot);
            check_pixels(&gpu, slot, 16, &original);
        }
        reject(&mut pq);
        for slot in [&first, &second, &third] {
            assert_eq!(&convert(&mut pq, dest), slot);
            check_pixels(&gpu, slot, 16, &black);
        }
    }
    // A one-column sliver still covers the last chroma pair.
    let mut expected = black;
    for y in 0..6 {
        let start = 16 * y + if y < 4 { 14 } else { 12 };
        let end = 16 * (y + 1);
        expected[start..end].copy_from_slice(&original[start..end]);
    }
    let frame = convert(&mut pq, RECT { left: 7, right: 11, ..full });
    check_pixels(&gpu, &frame, 16, &expected);
}

#[test]
fn pq_clears_letterbox_bars_when_a_full_target_is_reused() {
    let gpu = warp();
    let mut pq = Pq::new(&gpu.0, (8, 4), 2).unwrap();
    let full = RECT { left: 0, top: 0, right: 8, bottom: 4 };
    let red = upload(&gpu.0, (2, 2), DXGI_FORMAT_R8G8B8A8_UNORM, &[255, 0, 0, 255].repeat(4));
    let first = pq.convert(&red, (2, 2), full, Some(203.0)).unwrap();
    let cover = RECT { left: -2, top: -4, right: 12, bottom: 8 };
    let second = pq.convert(&red, (2, 2), cover, Some(203.0)).unwrap();
    assert_ne!(first, second);
    let (bytes, pitch) = read(&gpu, &first);
    let expected: Vec<_> = bytes.chunks_exact(pitch).flat_map(|row| &row[..16]).copied().collect();
    check_pixels(&gpu, &second, 16, &expected);
    let inset = RECT { left: 2, top: 0, right: 6, bottom: 4 };
    let target = pq.convert(&red, (2, 2), inset, Some(203.0)).unwrap();
    assert_eq!(target, first);
    let (p010, pitch) = read(&gpu, &target);
    // Both channels of each chroma pair in the bars must be neutral, not stale red.
    for row in 0..6 {
        let blank = if row < 4 { 64 << 6 } else { 512 << 6 };
        for x in 0..8 {
            let at = row * pitch + x * 2;
            let sample = u16::from_le_bytes([p010[at], p010[at + 1]]);
            assert_eq!(sample == blank, !(2..6).contains(&x), "row {row}, sample {x}");
        }
    }
}

// Compare just the live bytes, not any padding in the mapped rows.
fn check_pixels(gpu: &(ID3D11Device, ID3D11DeviceContext), texture: &ID3D11Texture2D, row: usize, expected: &[u8]) {
    let (actual, pitch) = read(gpu, texture);
    assert_eq!(actual.len() / pitch * row, expected.len());
    for (a, b) in actual.chunks_exact(pitch).zip(expected.chunks_exact(row)) {
        assert_eq!(&a[..row], b);
    }
}

#[test]
fn restarted_scalers_use_their_own_device_and_filter() {
    let source: Vec<u8> = (0..32_u8).flat_map(|i| [i.wrapping_mul(73), i * 7, 0, 255]).collect();
    let dest = RECT { left: 0, top: 0, right: 7, bottom: 2 };
    let run = |gpu: &(ID3D11Device, ID3D11DeviceContext), filter| {
        let input = upload(&gpu.0, (16, 2), DXGI_FORMAT_B8G8R8A8_UNORM, &source);
        let mut scaler = Scaler::new(&gpu.0, filter, (7, 2), DXGI_FORMAT_B8G8R8A8_UNORM).unwrap();
        let texture = scaler.apply(&input, (16, 2), dest).unwrap();
        assert_eq!(unsafe { texture.GetDevice() }.unwrap(), gpu.0);
        let (bytes, pitch) = read(gpu, &texture);
        bytes.chunks_exact(pitch).flat_map(|row| row[..28].iter().copied()).collect::<Vec<_>>()
    };
    let filters = [Filter::Bilinear, Filter::Area, Filter::Bicubic, Filter::Lanczos];
    let first = warp();
    let expected = filters.map(|filter| run(&first, filter));
    let second = warp();
    for (i, filter) in filters.into_iter().enumerate().rev() {
        assert!(!expected[..i].contains(&expected[i]), "{filter:?} matched a different filter");
        assert_eq!(run(&second, filter), expected[i]);
    }
}

#[test]
fn scaler_and_pq_submit_only_the_required_fullscreen_triangles() {
    use hdrkit::windows::core::Interface;
    use hdrkit::windows::Win32::Foundation::S_OK;

    let gpu = warp();
    let (device, context) = &gpu;
    let bgra = DXGI_FORMAT_B8G8R8A8_UNORM;
    let rgba = DXGI_FORMAT_R8G8B8A8_UNORM;
    let fp16 = DXGI_FORMAT_R16G16B16A16_FLOAT;
    let source = upload(device, (8, 8), bgra, &[127; 8 * 8 * 4]);
    // Prime the scaler with a resize that leaves over 64 KiB of excess scratch.
    let tall = upload(device, (8, 1033), bgra, &[255; 8 * 1033 * 4]);
    let full = RECT { left: 0, top: 0, right: 8, bottom: 8 };
    let inset = RECT { left: 2, top: 2, right: 6, bottom: 6 };
    let crop = RECT { left: -2, top: 0, right: 6, bottom: 8 };
    let small = RECT { left: 2, top: 2, right: 4, bottom: 4 };
    let three_quarters = RECT { left: 1, top: 1, right: 7, bottom: 7 };
    let hidden = RECT { left: 8, top: 0, right: 12, bottom: 4 };
    let sliver = RECT { left: 7, right: 11, ..hidden };
    let mut query = None;
    let desc = D3D11_QUERY_DESC { Query: D3D11_QUERY_PIPELINE_STATISTICS, MiscFlags: 0 };
    unsafe { device.CreateQuery(&desc, Some(&mut query)).unwrap() };
    let query = query.unwrap();
    let triangles = |draw: &mut dyn FnMut() -> ID3D11Texture2D| {
        unsafe { context.Begin(&query) };
        let output = draw();
        unsafe { context.End(&query) };
        read(&gpu, &output);
        let mut stats = D3D11_QUERY_DATA_PIPELINE_STATISTICS::default();
        let start = std::time::Instant::now();
        loop {
            // The Result wrapper loses S_FALSE (not ready), which must not count as zero draws.
            let status = unsafe {
                (context.vtable().GetData)(
                    context.as_raw(),
                    query.as_raw(),
                    std::ptr::addr_of_mut!(stats).cast(),
                    size_of_val(&stats) as u32,
                    0,
                )
            };
            status.ok().unwrap();
            if status == S_OK {
                break;
            }
            assert!(start.elapsed().as_secs() < 5, "WARP pipeline statistics did not become ready");
            std::thread::yield_now();
        }
        stats.IAPrimitives
    };
    let mut pq = Pq::new(device, (8, 8), 2).unwrap();
    for (dest, count) in [(full, 2), (hidden, 0), (sliver, 2), (hidden, 0), (inset, 2)] {
        assert_eq!(triangles(&mut || pq.convert(&source, (8, 8), dest, Some(203.0)).unwrap()), count);
    }
    let draws = |scaler: &mut Scaler, input: &ID3D11Texture2D, content, dest| {
        triangles(&mut || scaler.apply(input, content, dest).unwrap())
    };
    for (filter, format, content, dest, triangles) in [
        (Filter::Area, bgra, (8, 8), full, 0),
        (Filter::Lanczos, fp16, (8, 8), hidden, 0),
        (Filter::Bicubic, bgra, (8, 8), hidden, 0),
        (Filter::Bilinear, bgra, (8, 8), hidden, 0),
        (Filter::Lanczos, fp16, (8, 8), sliver, 2),
        (Filter::Bilinear, bgra, (8, 8), sliver, 1),
        (Filter::Area, bgra, (4, 4), inset, 0),
        (Filter::Area, bgra, (8, 8), crop, 0),
        (Filter::Area, rgba, (8, 8), full, 1),
        (Filter::Area, fp16, (8, 8), full, 1),
        (Filter::Area, rgba, (8, 8), crop, 1),
        (Filter::Area, fp16, (8, 8), crop, 1),
        (Filter::Lanczos, fp16, (8, 8), crop, 2),
        (Filter::Lanczos, fp16, (8, 8), full, 2),
        (Filter::Area, fp16, (4, 8), full, 1),
        (Filter::Bilinear, fp16, (8, 4), inset, 1),
        (Filter::Bilinear, bgra, (8, 8), inset, 1),
        (Filter::Bilinear, rgba, (8, 8), inset, 1),
        (Filter::Bilinear, fp16, (8, 8), inset, 1),
        (Filter::Bilinear, bgra, (6, 6), inset, 1),
        (Filter::Bilinear, rgba, (6, 6), inset, 1),
        (Filter::Bilinear, fp16, (6, 6), inset, 1),
        (Filter::Bilinear, bgra, (6, 5), inset, 1),
        (Filter::Bilinear, bgra, (8, 8), three_quarters, 1),
        (Filter::Bilinear, fp16, (8, 8), three_quarters, 1),
        (Filter::Bilinear, bgra, (7, 8), three_quarters, 1),
        (Filter::Bilinear, bgra, (8, 7), three_quarters, 1),
        (Filter::Area, bgra, (8, 8), three_quarters, 2),
        (Filter::Bilinear, bgra, (8, 7), inset, 1),
        (Filter::Bilinear, bgra, (8, 8), small, 1),
        (Filter::Bilinear, fp16, (8, 8), small, 1),
        (Filter::Bilinear, bgra, (8, 4), small, 1),
        (Filter::Bilinear, bgra, (6, 6), small, 1),
        (Filter::Bilinear, bgra, (5, 5), small, 1),
        (Filter::Bilinear, rgba, (7, 7), small, 1),
        (Filter::Bilinear, rgba, (6, 2), small, 1),
        (Filter::Bilinear, fp16, (5, 6), small, 1),
        (Filter::Bilinear, bgra, (5, 6), small, 1),
        (Filter::Bilinear, fp16, (6, 4), small, 1),
        (Filter::Area, bgra, (6, 6), small, 2),
        (Filter::Bicubic, fp16, (8, 4), inset, 2),
        (Filter::Area, rgba, (8, 4), inset, 2),
        (Filter::Area, bgra, (6, 6), inset, 1),
        (Filter::Area, rgba, (6, 6), inset, 1),
        (Filter::Area, fp16, (6, 6), inset, 1),
        (Filter::Area, fp16, (6, 5), inset, 2),
        (Filter::Area, bgra, (5, 6), inset, 2),
        (Filter::Area, bgra, (8, 8), inset, 1),
        (Filter::Area, rgba, (8, 8), inset, 1),
        (Filter::Area, fp16, (8, 8), inset, 1),
        (Filter::Area, bgra, (7, 8), inset, 2),
        (Filter::Area, fp16, (8, 7), inset, 2),
    ] {
        let mut scaler = Scaler::new(device, filter, (8, 8), format).unwrap();
        assert_eq!(draws(&mut scaler, &source, content, dest), triangles, "{filter:?} {format:?} {content:?} {dest:?}");
        scaler.apply(&tall, (8, 1033), full).unwrap();
        assert_eq!(
            draws(&mut scaler, &source, content, dest),
            triangles,
            "after resize: {filter:?} {format:?} {content:?} {dest:?}"
        );
    }
    let hdr = upload(device, (8, 8), fp16, &[0; 8 * 8 * 8]);
    for (filter, format, content, triangles) in [
        (Filter::Area, fp16, (6, 6), 2),
        (Filter::Area, fp16, (8, 8), 1),
        (Filter::Area, fp16, (8, 7), 2),
        (Filter::Area, bgra, (8, 8), 2),
        (Filter::Bilinear, fp16, (8, 8), 1),
        (Filter::Bilinear, fp16, (6, 6), 1),
        (Filter::Bilinear, fp16, (8, 7), 1),
        (Filter::Bilinear, bgra, (8, 8), 2),
    ] {
        let mut scaler = Scaler::new(device, filter, (8, 8), format).unwrap();
        assert_eq!(draws(&mut scaler, &hdr, content, inset), triangles, "{filter:?} {format:?} {content:?}");
    }
}

#[test]
fn every_filter_is_identity_at_one_to_one() {
    let gpu = warp();
    let gradient: Vec<u8> = (0..=255u8).flat_map(|i| [i, 255 - i, i / 2, i ^ 0x55]).collect();
    // Include negative scRGB, highlights > 1, and fractional alpha.
    let hdr: Vec<u8> = (0..256)
        .flat_map(|i| [half(0.5) | 0x8000, if i % 2 == 0 { half(3.0) } else { 0 }, half(0.125), half(0.75)])
        .flat_map(u16::to_le_bytes)
        .collect();
    let full = RECT { left: 0, top: 0, right: 16, bottom: 16 };
    for (format, pixels) in [
        (DXGI_FORMAT_B8G8R8A8_UNORM, &gradient),
        (DXGI_FORMAT_R8G8B8A8_UNORM, &gradient),
        (DXGI_FORMAT_R16G16B16A16_FLOAT, &hdr),
    ] {
        let source = upload(&gpu.0, (16, 16), format, pixels);
        for filter in [Filter::Bilinear, Filter::Area, Filter::Bicubic, Filter::Lanczos] {
            let mut scaler = Scaler::new(&gpu.0, filter, (16, 16), format).unwrap();
            let copy = scaler.apply(&source, (16, 16), full).unwrap();
            assert_ne!(copy, source);
            check_pixels(&gpu, &copy, pixels.len() / 16, pixels);
        }
    }
}

#[test]
fn scratch_retires_on_pause_or_a_long_copy_run_and_resizing_resumes() {
    let gpu = warp();
    let format = DXGI_FORMAT_B8G8R8A8_UNORM;
    let mut scaler = Scaler::new(&gpu.0, Filter::Area, (4, 4), format).unwrap();
    let full = RECT { left: 0, top: 0, right: 4, bottom: 4 };
    let large = upload(&gpu.0, (12, 12), format, &[90; 12 * 12 * 4]);
    let small = upload(&gpu.0, (4, 4), format, &[240; 64]);
    assert!(!scaler.release_scratch());
    let output = scaler.apply(&large, (12, 12), full).unwrap();
    assert!(scaler.release_scratch());
    assert!(!scaler.release_scratch());
    check_pixels(&gpu, &output, 16, &[90; 64]);
    for count in [59, 60] {
        assert_eq!(output, scaler.apply(&large, (12, 12), full).unwrap());
        check_pixels(&gpu, &output, 16, &[90; 64]);
        for _ in 0..count {
            assert_eq!(output, scaler.apply(&small, (4, 4), full).unwrap());
        }
        assert_eq!(scaler.release_scratch(), count < 60);
        check_pixels(&gpu, &output, 16, &[240; 64]);
    }
    assert_eq!(output, scaler.apply(&large, (12, 12), full).unwrap());
    check_pixels(&gpu, &output, 16, &[90; 64]);
}

#[test]
fn released_outputs_stay_with_their_holders_and_the_next_frame_allocates_anew() {
    let gpu = warp();
    let format = DXGI_FORMAT_B8G8R8A8_UNORM;
    // Sizes and formats are still checked when the scaler is created.
    assert!(Scaler::new(&gpu.0, Filter::Area, (0, 4), format).is_err());
    assert!(Scaler::new(&gpu.0, Filter::Area, (4, D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION + 1), format).is_err());
    let mut scaler = Scaler::new(&gpu.0, Filter::Lanczos, (4, 4), format).unwrap();
    let full = RECT { left: 0, top: 0, right: 4, bottom: 4 };
    let hidden = RECT { left: 4, top: 0, right: 8, bottom: 4 };
    let invalid = staging_input(&gpu.0);
    let large = upload(&gpu.0, (8, 8), format, &[90; 8 * 8 * 4]);
    let small = upload(&gpu.0, (4, 4), format, &[240; 64]);
    let rgba = upload(&gpu.0, (4, 4), DXGI_FORMAT_R8G8B8A8_UNORM, &[200; 64]);
    let black = [0, 0, 0, 255].repeat(16);
    // Nothing is allocated before a frame draws, and a rejected frame allocates nothing.
    assert!(!scaler.release_output());
    for dest in [full, hidden] {
        assert!(scaler.apply(&invalid, (4, 4), dest).is_err());
    }
    assert!(!scaler.release_output());
    let first = scaler.apply(&large, (8, 8), full).unwrap();
    assert_eq!(first, scaler.apply(&large, (8, 8), full).unwrap());
    let mut held = vec![(first, vec![90; 64])];
    // After a release, two passes, a copy, one shader pass and a clear each draw
    // into a new output and keep returning it. Earlier outputs keep their pixels.
    for (source, content, dest, expected) in [
        (&large, (8, 8), full, vec![90; 64]),
        (&small, (4, 4), full, vec![240; 64]),
        (&rgba, (4, 4), full, vec![200; 64]),
        (&large, (8, 8), hidden, black.clone()),
    ] {
        assert!(scaler.release_output());
        assert!(!scaler.release_output());
        let output = scaler.apply(source, content, dest).unwrap();
        assert!(held.iter().all(|(old, _)| old != &output));
        assert_eq!(output, scaler.apply(source, content, dest).unwrap());
        held.push((output, expected));
    }
    for (texture, expected) in &held {
        check_pixels(&gpu, texture, 16, expected);
    }
    // A released output is an ordinary input, even for a direct copy.
    assert!(scaler.release_output());
    let copied = scaler.apply(&held[2].0, (4, 4), full).unwrap();
    check_pixels(&gpu, &copied, 16, &[240; 64]);
    // Releasing the output leaves the intermediate to `release_scratch`.
    assert!(scaler.release_scratch());
}

#[test]
fn invalid_scaler_destinations_preserve_output_and_scratch_retirement() {
    let gpu = warp();
    let format = DXGI_FORMAT_B8G8R8A8_UNORM;
    let mut scaler = Scaler::new(&gpu.0, Filter::Area, (4, 4), format).unwrap();
    let source = upload(&gpu.0, (12, 12), format, &[180; 12 * 12 * 4]);
    let fill = upload(&gpu.0, (4, 4), format, &[233; 64]);
    let full = RECT { left: 0, top: 0, right: 4, bottom: 4 };
    let invalid = [
        RECT { left: 5, ..full },
        RECT { bottom: D3D11_VIEWPORT_BOUNDS_MAX as i32 + 1, ..full },
        RECT { right: D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION as i32 + 1, ..full },
    ];
    let reject = |scaler: &mut Scaler| {
        for dest in invalid {
            assert_eq!(scaler.apply(&source, (12, 12), dest).unwrap_err().code(), E_INVALIDARG);
        }
    };
    reject(&mut scaler);
    assert!(!scaler.release_scratch());
    let output = scaler.apply(&source, (12, 12), full).unwrap();
    for _ in 0..59 {
        scaler.apply(&fill, (4, 4), full).unwrap();
    }
    reject(&mut scaler);
    check_pixels(&gpu, &output, 16, &[233; 64]);
    let clipped = RECT { left: -3, top: -3, right: 1, bottom: 1 };
    let frame = scaler.apply(&fill, (4, 4), clipped).unwrap();
    assert!(!scaler.release_scratch());
    let mut expected = [0, 0, 0, 255].repeat(16);
    expected[..4].fill(233);
    check_pixels(&gpu, &frame, 16, &expected);
    let pixel = RECT { left: 3, top: 3, ..full };
    let frame = scaler.apply(&source, (12, 12), pixel).unwrap();
    expected[..4].copy_from_slice(&[0, 0, 0, 255]);
    expected[60..].fill(180);
    check_pixels(&gpu, &frame, 16, &expected);
}

#[test]
fn offscreen_pans_clear_mutated_output_retire_scratch_and_resume() {
    let gpu = warp();
    let format = DXGI_FORMAT_B8G8R8A8_UNORM;
    let mut scaler = Scaler::new(&gpu.0, Filter::Lanczos, (4, 4), format).unwrap();
    let source = upload(&gpu.0, (8, 8), format, &[180; 8 * 8 * 4]);
    let invalid = staging_input(&gpu.0);
    let fill = upload(&gpu.0, (4, 4), format, &[233; 64]);
    let full = RECT { left: 0, top: 0, right: 4, bottom: 4 };
    let hidden = RECT { left: 0, top: -4, right: 4, bottom: 0 };
    let empty = [RECT { top: 2, bottom: 2, ..full }, RECT { left: 2, right: 2, ..full }, RECT::default()];
    assert!(scaler.apply(&invalid, (4, 4), hidden).is_err());
    assert!(scaler.apply(&invalid, (4, 4), empty[0]).is_err());
    let output = scaler.apply(&source, (8, 8), hidden).unwrap();
    let black = [0, 0, 0, 255].repeat(16);
    check_pixels(&gpu, &output, 16, &black);
    for dest in empty {
        unsafe { gpu.1.CopyResource(&output, &fill) };
        let frame = scaler.apply(&source, (8, 8), dest).unwrap();
        assert_eq!(frame, output);
        check_pixels(&gpu, &frame, 16, &black);
    }
    assert!(!scaler.release_scratch());
    for (count, minimized) in [(59, false), (60, false), (59, true), (60, true)] {
        assert_eq!(scaler.apply(&source, (8, 8), full).unwrap(), output);
        check_pixels(&gpu, &output, 16, &[180; 64]);
        for i in 0..count {
            unsafe { gpu.1.CopyResource(&output, &fill) };
            let (left, top) = [(4, 0), (-4, 0), (0, 4), (0, -4)][i % 4];
            let dest = if minimized { empty[i % 3] } else { RECT { left, top, right: left + 4, bottom: top + 4 } };
            assert_eq!(scaler.apply(&source, (8, 8), dest).unwrap(), output);
            if i < 4 {
                check_pixels(&gpu, &output, 16, &black);
            }
        }
        assert_eq!(scaler.release_scratch(), count == 59);
    }
    let one_column = RECT { left: 3, right: 7, ..full };
    let frame = scaler.apply(&source, (8, 8), one_column).unwrap();
    let mut expected = black;
    for row in expected.as_chunks_mut::<16>().0 {
        row[12..].fill(180);
    }
    check_pixels(&gpu, &frame, 16, &expected);
}

#[test]
fn single_pass_constants_survive_rebinding_and_reload_after_two_pass_draws() {
    let gpu = warp();
    let format = DXGI_FORMAT_B8G8R8A8_UNORM;
    let full = RECT { left: 0, top: 0, right: 4, bottom: 4 };
    let mut scaler = Scaler::new(&gpu.0, Filter::Area, (4, 4), format).unwrap();
    let pixels: Vec<_> = (0..64u8).flat_map(|i| [i, 255 - i, i * 2, i * 4]).collect();
    let small = upload(&gpu.0, (8, 8), format, &pixels);
    let large = upload(&gpu.0, (12, 12), format, &[90; 12 * 12 * 4]);
    let first = scaler.apply(&small, (8, 8), full).unwrap();
    let (bytes, pitch) = read(&gpu, &first);
    let expected: Vec<_> = bytes.chunks_exact(pitch).flat_map(|row| &row[..16]).copied().collect();
    unsafe { gpu.1.ClearState() };
    check_pixels(&gpu, &scaler.apply(&small, (8, 8), full).unwrap(), 16, &expected);
    check_pixels(&gpu, &scaler.apply(&large, (12, 12), full).unwrap(), 16, &[90; 64]);
    check_pixels(&gpu, &scaler.apply(&small, (8, 8), full).unwrap(), 16, &expected);
}

#[test]
fn two_pass_constants_rebind_after_context_changes_and_follow_each_axis() {
    let gpu = warp();
    let format = DXGI_FORMAT_B8G8R8A8_UNORM;
    let pixels: Vec<_> = (0..221u8).flat_map(|i| [i, 255 - i, i.wrapping_mul(7), i.wrapping_mul(31)]).collect();
    let source = upload(&gpu.0, (17, 13), format, &pixels);
    let dest = RECT { left: 0, top: 0, right: 8, bottom: 6 };
    for filter in [Filter::Bicubic, Filter::Lanczos] {
        let new = || Scaler::new(&gpu.0, filter, (8, 6), format).unwrap();
        let mut reused = new();
        for (i, content) in [(17, 13), (17, 13), (15, 13), (15, 11), (17, 13), (17, 13)].into_iter().enumerate() {
            if i == 5 {
                assert!(reused.release_scratch());
            }
            let reference = new().apply(&source, content, dest).unwrap();
            let (bytes, pitch) = read(&gpu, &reference);
            let expected: Vec<_> = bytes.chunks_exact(pitch).flat_map(|row| &row[..32]).copied().collect();
            unsafe { gpu.1.ClearState() };
            check_pixels(&gpu, &reused.apply(&source, content, dest).unwrap(), 32, &expected);
        }
    }
}

#[test]
fn growing_and_shrinking_windows_match_fresh_scalers() {
    let gpu = warp();
    let format = DXGI_FORMAT_B8G8R8A8_UNORM;
    let pixels: Vec<_> = (0..35 * 30).flat_map(|i| [i as u8, (i * 13) as u8, (i * 17) as u8, 255]).collect();
    let source = upload(&gpu.0, (35, 30), format, &pixels);
    let dest = RECT { left: 0, top: 0, right: 24, bottom: 12 };
    for filter in [Filter::Bicubic, Filter::Lanczos, Filter::Area] {
        let new = || Scaler::new(&gpu.0, filter, (24, 12), format).unwrap();
        let compare = |reused: &mut Scaler, content, dest| {
            let fresh = new().apply(&source, content, dest).unwrap();
            let (bytes, pitch) = read(&gpu, &fresh);
            let expected: Vec<_> = bytes.chunks_exact(pitch).flat_map(|row| &row[..96]).copied().collect();
            let frame = reused.apply(&source, content, dest).unwrap();
            check_pixels(&gpu, &frame, 96, &expected);
        };
        let mut rows = new();
        for height in (13..=30).chain((13..30).rev()) {
            compare(&mut rows, (35, height), dest);
        }
        let mut columns = new();
        for width in (9..=24).chain((9..24).rev()) {
            let left = if width % 3 == 0 { -2 } else { (24 - width) / 2 };
            let dest = RECT { left, right: left + width, ..dest };
            compare(&mut columns, (width as u32 + 11, 30), dest);
        }
    }
}

#[test]
fn reused_scratch_views_follow_new_sources_and_resize_after_release() {
    let gpu = warp();
    let format = DXGI_FORMAT_B8G8R8A8_UNORM;
    let mut scaler = Scaler::new(&gpu.0, Filter::Area, (4, 4), format).unwrap();
    let full = RECT { left: 0, top: 0, right: 4, bottom: 4 };
    for (height, value) in [(12, 30), (12, 60), (16, 90), (16, 120), (12, 150)] {
        let source = upload(&gpu.0, (12, height), format, &vec![value; 12 * height as usize * 4]);
        let output = scaler.apply(&source, (12, height), full).unwrap();
        check_pixels(&gpu, &output, 16, &[value; 64]);
        if value == 90 {
            assert!(scaler.release_scratch());
        }
    }
}

#[test]
fn identity_reuses_the_output_without_overwriting_inputs_or_skipping_letterbox() {
    let gpu = warp();
    let format = DXGI_FORMAT_B8G8R8A8_UNORM;
    let mut scaler = Scaler::new(&gpu.0, Filter::Area, (4, 4), format).unwrap();
    let src = upload(&gpu.0, (4, 4), format, &[90; 64]);
    let other = upload(&gpu.0, (4, 4), format, &[240; 64]);
    let full = RECT { left: 0, top: 0, right: 4, bottom: 4 };
    let output = scaler.apply(&src, (4, 4), full).unwrap();
    let center = RECT { left: 1, top: 1, right: 3, bottom: 3 };
    assert_eq!(output, scaler.apply(&other, (2, 2), center).unwrap());
    let mut expected = [0, 0, 0, 255].repeat(16);
    for row in [1, 2] {
        expected[row * 16 + 4..row * 16 + 12].fill(240);
    }
    check_pixels(&gpu, &output, 16, &expected);
    assert_eq!(output, scaler.apply(&other, (4, 4), full).unwrap());
    check_pixels(&gpu, &output, 16, &[240; 64]);
    check_pixels(&gpu, &src, 16, &[90; 64]);
}

#[test]
fn unscaled_window_crops_padding_and_clears_the_previous_frame() {
    let gpu = warp();
    let pixels: Vec<u8> = (0..35).flat_map(|i| [i, 255 - i, i * 2, i * 7]).collect();
    for format in [DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM] {
        let source = upload(&gpu.0, (7, 5), format, &pixels);
        let mut scaler = Scaler::new(&gpu.0, Filter::Lanczos, (5, 3), format).unwrap();
        let full = RECT { left: 0, top: 0, right: 5, bottom: 3 };
        let output = scaler.apply(&source, (5, 3), full).unwrap();
        let expected = [&pixels[..20], &pixels[28..48], &pixels[56..76]].concat();
        check_pixels(&gpu, &output, 20, &expected);

        let inset = RECT { left: 2, top: 1, right: 5, bottom: 3 };
        assert_eq!(output, scaler.apply(&source, (3, 2), inset).unwrap());
        let mut expected = [0, 0, 0, 255].repeat(15);
        expected[28..40].copy_from_slice(&pixels[..12]);
        expected[48..60].copy_from_slice(&pixels[28..40]);
        check_pixels(&gpu, &output, 20, &expected);
        check_pixels(&gpu, &source, 28, &pixels);
    }
}

#[test]
fn unscaled_channel_conversion_preserves_alpha_crop_and_black_padding() {
    let gpu = warp();
    let bgra = DXGI_FORMAT_B8G8R8A8_UNORM;
    let rgba = DXGI_FORMAT_R8G8B8A8_UNORM;
    let pixels: Vec<_> = (0..=255u8).flat_map(|i| [i ^ 0x55, 255 - i, i / 2, i]).collect();
    let mut expected = [0, 0, 0, 255].repeat(18 * 16);
    for y in 0..15 {
        for x in 0..14 {
            let at = (y * 16 + x) * 4;
            let out = ((y + 1) * 18 + x + 2) * 4;
            expected[out..out + 4].copy_from_slice(&[pixels[at + 2], pixels[at + 1], pixels[at], pixels[at + 3]]);
        }
    }
    let inset = RECT { left: 2, top: 1, right: 16, bottom: 16 };
    for (from, to) in [(bgra, rgba), (rgba, bgra)] {
        let src = upload(&gpu.0, (16, 16), from, &pixels);
        for filter in [Filter::Bilinear, Filter::Area, Filter::Bicubic, Filter::Lanczos] {
            let mut scaler = Scaler::new(&gpu.0, filter, (18, 16), to).unwrap();
            let out = scaler.apply(&src, (14, 15), inset).unwrap();
            check_pixels(&gpu, &out, 18 * 4, &expected);
        }
    }
}

#[test]
fn unscaled_unorm_conversions_match_a_two_pass_reference() {
    let gpu = warp();
    let bgra = DXGI_FORMAT_B8G8R8A8_UNORM;
    let rgba = DXGI_FORMAT_R8G8B8A8_UNORM;
    let fp = DXGI_FORMAT_R16G16B16A16_FLOAT;
    let pixels: Vec<_> = (0..=255u8).flat_map(|x| [x, 255 - x, x ^ 0x55, x.wrapping_mul(3)]).collect();
    // Duplicate each row and average the pairs to force two passes without changing a pixel.
    let doubled: Vec<_> = pixels.chunks(64).flat_map(|row| row.iter().chain(row)).copied().collect();
    let dest = RECT { left: 1, top: 1, right: 17, bottom: 17 };
    for (from, to) in [(bgra, fp), (rgba, fp), (bgra, rgba), (rgba, bgra)] {
        let row_bytes = if to == fp { 18 * 8 } else { 18 * 4 };
        let taller = upload(&gpu.0, (16, 32), from, &doubled);
        let mut reference = Scaler::new(&gpu.0, Filter::Area, (18, 18), to).unwrap();
        let (bytes, pitch) = read(&gpu, &reference.apply(&taller, (16, 32), dest).unwrap());
        let expected: Vec<_> = bytes.chunks_exact(pitch).flat_map(|row| &row[..row_bytes]).copied().collect();
        let src = upload(&gpu.0, (16, 16), from, &pixels);
        for filter in [Filter::Bilinear, Filter::Area, Filter::Bicubic] {
            let mut scaler = Scaler::new(&gpu.0, filter, (18, 18), to).unwrap();
            let out = scaler.apply(&src, (16, 16), dest).unwrap();
            check_pixels(&gpu, &out, row_bytes, &expected);
        }
    }
}

#[test]
fn horizontal_unorm_to_fp16_matches_two_pass_filtering() {
    let gpu = warp();
    let fp = DXGI_FORMAT_R16G16B16A16_FLOAT;
    let format = DXGI_FORMAT_B8G8R8A8_UNORM;
    let row: Vec<_> = (0..17_u8).flat_map(|x| [x * 11, x * 3, 255 - x, x * 13]).collect();
    let src = upload(&gpu.0, (17, 1), format, &row);
    let taller = upload(&gpu.0, (17, 2), format, &row.repeat(2));
    let mut stripes = vec![255; 17 * 3 * 4];
    stripes[17 * 4..17 * 8].copy_from_slice(&row);
    let triple = upload(&gpu.0, (17, 3), format, &stripes);
    for filter in [Filter::Area, Filter::Bilinear] {
        let mut scaler = Scaler::new(&gpu.0, filter, (12, 1), fp).unwrap();
        for (left, right) in [(1, 11), (-2, 17)] {
            let dest = RECT { left, top: 0, right, bottom: 1 };
            // Averaging identical rows forces the vertical pass without changing any samples.
            let reference = scaler.apply(&taller, (16, 2), dest).unwrap();
            let (expected, _) = read(&gpu, &reference);
            let output = scaler.apply(&src, (16, 1), dest).unwrap();
            check_pixels(&gpu, &output, 12 * 8, &expected[..12 * 8]);
            if filter == Filter::Bilinear {
                let output = scaler.apply(&triple, (16, 3), dest).unwrap();
                check_pixels(&gpu, &output, 12 * 8, &expected[..12 * 8]);
            }
        }
    }
}

#[test]
fn unscaled_crop_offsets_both_axes_and_clears_uncovered_pixels() {
    let gpu = warp();
    let pixel = |i: u8| [i, 255 - i, i * 2, i * 5];
    let pixels: Vec<_> = (0..42).flat_map(pixel).collect();
    let center = RECT { left: -1, top: -1, right: 5, bottom: 4 };
    let mixed = RECT { left: -1, top: 1, right: 3, bottom: 4 };
    let outside = RECT { left: 4, top: 0, right: 10, bottom: 5 };
    let bgra = DXGI_FORMAT_B8G8R8A8_UNORM;
    let rgba = DXGI_FORMAT_R8G8B8A8_UNORM;
    for (from, to) in [(bgra, bgra), (rgba, rgba), (bgra, rgba), (rgba, bgra)] {
        let converted = |i| {
            let mut p = pixel(i);
            if from != to {
                p.swap(0, 2);
            }
            p
        };
        let src = upload(&gpu.0, (7, 6), from, &pixels);
        let mut scaler = Scaler::new(&gpu.0, Filter::Lanczos, (4, 3), to).unwrap();
        let out = scaler.apply(&src, (6, 5), center).unwrap();
        let cropped: Vec<_> = [8, 9, 10, 11, 15, 16, 17, 18, 22, 23, 24, 25].into_iter().flat_map(converted).collect();
        check_pixels(&gpu, &out, 16, &cropped);

        assert_eq!(out, scaler.apply(&src, (4, 3), mixed).unwrap());
        let mut expected = [0, 0, 0, 255].repeat(12);
        expected[16..28].copy_from_slice(&[converted(1), converted(2), converted(3)].concat());
        expected[32..44].copy_from_slice(&[converted(8), converted(9), converted(10)].concat());
        check_pixels(&gpu, &out, 16, &expected);

        assert_eq!(out, scaler.apply(&src, (6, 5), outside).unwrap());
        check_pixels(&gpu, &out, 16, &[0, 0, 0, 255].repeat(12));
        check_pixels(&gpu, &src, 28, &pixels);
    }
}

#[test]
fn unscaled_window_clips_at_the_target_and_can_read_the_previous_output() {
    let gpu = warp();
    let format = DXGI_FORMAT_B8G8R8A8_UNORM;
    let pixels: Vec<u8> = (0..8).flat_map(|i| [i, i, i, 255]).collect();
    let source = upload(&gpu.0, (4, 2), format, &pixels);
    let mut scaler = Scaler::new(&gpu.0, Filter::Area, (3, 2), format).unwrap();
    let shifted = RECT { left: -1, top: 0, right: 3, bottom: 2 };
    let output = scaler.apply(&source, (4, 2), shifted).unwrap();
    check_pixels(&gpu, &output, 12, &[&pixels[4..16], &pixels[20..32]].concat());
    // Copying within one subresource is invalid. The first draw must save the old pixels
    // before the second pass clears the destination.
    let inset = RECT { left: 1, top: 1, right: 3, bottom: 2 };
    let next = scaler.apply(&output, (2, 1), inset).unwrap();
    let mut expected = [0, 0, 0, 255].repeat(6);
    expected[16..].copy_from_slice(&pixels[4..12]);
    check_pixels(&gpu, &next, 12, &expected);
}

#[test]
fn one_to_one_rejects_a_source_from_another_device() {
    let (device, _) = warp();
    let (other, _) = warp();
    let format = DXGI_FORMAT_B8G8R8A8_UNORM;
    let src = upload(&other, (2, 2), format, &[90; 16]);
    let mut scaler = Scaler::new(&device, Filter::Area, (2, 2), format).unwrap();
    let full = RECT { left: 0, top: 0, right: 2, bottom: 2 };
    assert!(scaler.apply(&src, (2, 2), full).is_err());
}

#[test]
fn one_to_one_still_converts_hdr_to_unorm() {
    let gpu = warp();
    let pixel = [half(3.0), half(0.5), half(0.25), half(0.75)].map(u16::to_le_bytes).concat();
    let src = upload(&gpu.0, (2, 2), DXGI_FORMAT_R16G16B16A16_FLOAT, &pixel.repeat(4));
    let mut scaler = Scaler::new(&gpu.0, Filter::Area, (2, 2), DXGI_FORMAT_B8G8R8A8_UNORM).unwrap();
    let full = RECT { left: 0, top: 0, right: 2, bottom: 2 };
    let output = scaler.apply(&src, (2, 2), full).unwrap();
    check_pixels(&gpu, &output, 8, &[64, 128, 255, 191].repeat(4));
}

#[test]
fn resampling_uses_pixel_centers_and_clamps_to_content() {
    let gpu = warp();
    let format = DXGI_FORMAT_B8G8R8A8_UNORM;
    // The last row and column are outside the 3x3 capture; neither may bleed into the edges.
    let pixels = |levels: &[u8]| {
        levels.iter().flat_map(|&g| levels.iter().flat_map(move |&b| [b, g, 0, 255])).collect::<Vec<_>>()
    };
    let source = upload(&gpu.0, (4, 4), format, &pixels(&[0, 96, 240, 255]));
    for (filter, expected) in [
        (Filter::Bilinear, &[0, 24, 72, 132, 204, 240][..]),
        (Filter::Bilinear, &[24, 204]),
        (Filter::Area, &[32, 192]),
        (Filter::Area, &[112]),
    ] {
        let n = expected.len() as u32;
        let mut scaler = Scaler::new(&gpu.0, filter, (n, n), format).unwrap();
        let full = RECT { left: 0, top: 0, right: n as i32, bottom: n as i32 };
        let output = scaler.apply(&source, (3, 3), full).unwrap();
        check_pixels(&gpu, &output, expected.len() * 4, &pixels(expected));
    }
}

#[test]
fn resizing_clears_uncovered_pixels_even_when_the_viewport_is_target_sized() {
    let gpu = warp();
    let format = DXGI_FORMAT_B8G8R8A8_UNORM;
    let mut scaler = Scaler::new(&gpu.0, Filter::Bilinear, (6, 4), format).unwrap();
    let full = RECT { left: 0, top: 0, right: 6, bottom: 4 };
    // Same dimensions, but the top row and left column are outside the shifted viewport.
    let shifted = RECT { left: 1, top: 1, right: 7, bottom: 5 };
    let cover = RECT { left: -1, top: -1, right: 7, bottom: 5 };
    let trailing = RECT { left: -1, top: -1, right: 5, bottom: 3 };
    for (rect, pixel) in [
        (full, [255, 0, 0, 255]),
        (shifted, [0, 128, 0, 64]),
        (cover, [192, 0, 32, 128]),
        (trailing, [0, 64, 128, 191]),
        (full, [0, 0, 255, 128]),
    ] {
        let input = upload(&gpu.0, (3, 2), format, &pixel.repeat(6));
        let output = scaler.apply(&input, (3, 2), rect).unwrap();
        let expected = (0..24)
            .flat_map(|i| {
                if !(rect.left..rect.right).contains(&(i % 6)) || !(rect.top..rect.bottom).contains(&(i / 6)) {
                    [0, 0, 0, 255]
                } else {
                    pixel
                }
            })
            .collect::<Vec<_>>();
        check_pixels(&gpu, &output, 24, &expected);
    }
}

#[test]
fn an_overwide_resize_matches_the_visible_columns_of_the_full_image() {
    let gpu = warp();
    let format = DXGI_FORMAT_B8G8R8A8_UNORM;
    let pixels: Vec<u8> =
        (0..31 * 13).flat_map(|i| [i as u8, (i * 37) as u8, (i * 89) as u8, (i * 11) as u8]).collect();
    let source = upload(&gpu.0, (31, 13), format, &pixels);
    let dest = RECT { left: 0, top: 0, right: 23, bottom: 9 };
    for filter in [Filter::Bilinear, Filter::Area, Filter::Bicubic, Filter::Lanczos] {
        let mut full = Scaler::new(&gpu.0, filter, (23, 9), format).unwrap();
        let mut crop = Scaler::new(&gpu.0, filter, (9, 9), format).unwrap();
        let (image, pitch) = read(&gpu, &full.apply(&source, (31, 13), dest).unwrap());
        for left in [-14, -7, 0, -18, 2, -23, 8, -22, 9, -1] {
            let frame = crop.apply(&source, (31, 13), RECT { left, right: left + 23, ..dest }).unwrap();
            let mut expected = Vec::new();
            for row in image.chunks_exact(pitch) {
                for x in 0..9 {
                    let i = x - left;
                    if (0..23).contains(&i) {
                        let at = i as usize * 4;
                        expected.extend_from_slice(&row[at..at + 4]);
                    } else {
                        expected.extend_from_slice(&[0, 0, 0, 255]);
                    }
                }
            }
            check_pixels(&gpu, &frame, 9 * 4, &expected);
        }
    }
}

#[test]
fn a_vertical_crop_matches_the_filter_edges_of_the_full_image() {
    let gpu = warp();
    let format = DXGI_FORMAT_R16G16B16A16_FLOAT;
    let dest = RECT { left: 0, top: 0, right: 7, bottom: 49 };
    for filter in [Filter::Bilinear, Filter::Area, Filter::Bicubic, Filter::Lanczos] {
        let mut full = Scaler::new(&gpu.0, filter, (7, 49), format).unwrap();
        let mut crop = Scaler::new(&gpu.0, filter, (7, 7), format).unwrap();
        // Alternate both the visible rows and the frame, so stale filter taps cannot match.
        for top in [-21, -42, 0, -20] {
            let pixels: Vec<u8> = (0..11 * 93)
                .flat_map(|i| [(i + top) as u8, (i * 37 - top) as u8, (i * 89) as u8, (i * 11) as u8])
                .collect();
            let source = upload(&gpu.0, (11, 93), DXGI_FORMAT_B8G8R8A8_UNORM, &pixels);
            let (image, pitch) = read(&gpu, &full.apply(&source, (11, 93), dest).unwrap());
            let frame = crop.apply(&source, (11, 93), RECT { top, bottom: top + 49, ..dest }).unwrap();
            let expected: Vec<_> = image
                .chunks_exact(pitch)
                .skip((-top) as usize)
                .take(7)
                .flat_map(|row| row[..7 * 8].iter().copied())
                .collect();
            check_pixels(&gpu, &frame, 7 * 8, &expected);
        }
    }
}

// The low byte of each channel repeats every 256 pixels. Keep the phase across rows.
fn desktop_pattern(size: (u32, u32)) -> Vec<u8> {
    let tile: [[u8; 4]; 256] = std::array::from_fn(|i| [i as u8, (i * 13) as u8, (i * 37) as u8, (i * 59) as u8]);
    let count = (size.0 * size.1) as usize;
    let mut bytes = tile.as_flattened().repeat(count.div_ceil(tile.len()));
    bytes.truncate(count * 4);
    bytes
}

#[test]
fn a_tall_crop_keeps_its_fractional_phase_and_can_expand_for_a_stretch() {
    let gpu = warp();
    let fp = DXGI_FORMAT_R16G16B16A16_FLOAT;
    let size = (31, 129);
    let pixels = desktop_pattern(size);
    let source = upload(&gpu.0, size, DXGI_FORMAT_B8G8R8A8_UNORM, &pixels);
    let tall = RECT { left: 0, top: 0, right: 96, bottom: 400 };
    let stretch = RECT { bottom: 30, ..tall };
    let stride = 96 * 8;
    for filter in [Filter::Bilinear, Filter::Area, Filter::Bicubic, Filter::Lanczos] {
        let mut full = Scaler::new(&gpu.0, filter, (96, 400), fp).unwrap();
        let mut crop = Scaler::new(&gpu.0, filter, (96, 30), fp).unwrap();
        let (image, pitch) = read(&gpu, &full.apply(&source, size, tall).unwrap());
        for top in [0, -183, -370, -181] {
            let frame = crop.apply(&source, size, RECT { top, bottom: top + 400, ..tall }).unwrap();
            let expected: Vec<_> = image
                .chunks_exact(pitch)
                .skip((-top) as usize)
                .take(30)
                .flat_map(|row| row[..stride].iter().copied())
                .collect();
            check_pixels(&gpu, &frame, stride, &expected);
        }
        let resume: Vec<_> =
            image.chunks_exact(pitch).skip(183).take(30).flat_map(|row| row[..stride].iter().copied()).collect();
        let (image, pitch) = read(&gpu, &full.apply(&source, size, stretch).unwrap());
        let expected: Vec<_> =
            image.chunks_exact(pitch).take(30).flat_map(|row| row[..stride].iter().copied()).collect();
        let frame = crop.apply(&source, size, stretch).unwrap();
        check_pixels(&gpu, &frame, stride, &expected);
        assert!(crop.release_scratch());
        let resumed = crop.apply(&source, size, RECT { top: -183, bottom: 217, ..tall }).unwrap();
        check_pixels(&gpu, &resumed, stride, &resume);
        let stretched_again = crop.apply(&source, size, stretch).unwrap();
        check_pixels(&gpu, &stretched_again, stride, &expected);
        if filter == Filter::Bilinear {
            let desktop = upload(&gpu.0, (96, 30), DXGI_FORMAT_B8G8R8A8_UNORM, &[127; 96 * 30 * 4]);
            for _ in 0..60 {
                crop.apply(&desktop, (96, 30), stretch).unwrap();
            }
            let resumed = crop.apply(&source, size, RECT { top: -183, bottom: 217, ..tall }).unwrap();
            check_pixels(&gpu, &resumed, stride, &resume);
        }
    }
}

#[test]
fn resizing_reads_only_the_active_part_of_the_intermediate() {
    let gpu = warp();
    let format = DXGI_FORMAT_B8G8R8A8_UNORM;
    let red = [255, 0, 0, 255];
    let green = [0, 255, 0, 255];
    let large = upload(&gpu.0, (13, 12), format, &red.repeat(13 * 12));
    // The unused source border and the previous intermediate both contain red.
    let pixels: Vec<_> = (0..156).flat_map(|i| if i % 13 < 11 && i / 13 < 10 { green } else { red }).collect();
    let small = upload(&gpu.0, (13, 12), format, &pixels);
    let full = RECT { left: 0, top: 0, right: 10, bottom: 8 };
    let inset = RECT { left: 1, top: 1, right: 9, bottom: 7 };
    let expected: Vec<_> = (0..80)
        .flat_map(|i| if (1..9).contains(&(i % 10)) && (1..7).contains(&(i / 10)) { green } else { [0, 0, 0, 255] })
        .collect();
    for filter in [Filter::Bilinear, Filter::Area, Filter::Bicubic, Filter::Lanczos] {
        let mut scaler = Scaler::new(&gpu.0, filter, (10, 8), format).unwrap();
        let output = scaler.apply(&large, (13, 12), full).unwrap();
        assert_eq!(output, scaler.apply(&small, (11, 10), inset).unwrap());
        check_pixels(&gpu, &output, 40, &expected);
        assert_eq!(output, scaler.apply(&large, (13, 12), full).unwrap());
        check_pixels(&gpu, &output, 40, &red.repeat(80));
    }
}

#[test]
fn box_reductions_preserve_horizontal_fp16_rounding() {
    let gpu = warp();
    let bgra = DXGI_FORMAT_B8G8R8A8_UNORM;
    let rgba = DXGI_FORMAT_R8G8B8A8_UNORM;
    let fp = DXGI_FORMAT_R16G16B16A16_FLOAT;
    let pixels: Vec<_> =
        (0..17 * 11u8).flat_map(|i| [i.wrapping_mul(13), 255 - i, i.wrapping_mul(i), i.wrapping_mul(7)]).collect();
    for (from, to) in [(bgra, bgra), (rgba, bgra), (bgra, rgba), (rgba, fp)] {
        let row_bytes = 10 * if to == fp { 8 } else { 4 };
        let src = upload(&gpu.0, (17, 11), from, &pixels);
        // A second mip forces the two-pass reference without changing
        // the texels, sample phases or destination.
        let reference_src = upload_with_extra_mip(&gpu.0, (17, 11), from, &pixels, true);
        for (filter, width, height, columns, rows) in [
            (Filter::Area, 16, 10, 8, 5),
            (Filter::Area, 12, 9, 8, 6),
            (Filter::Bilinear, 17, 11, 9, 7),
            (Filter::Bilinear, 13, 10, 8, 3),
            (Filter::Bilinear, 11, 8, 10, 7),
            (Filter::Bilinear, 8, 4, 2, 2),
            (Filter::Bilinear, 12, 9, 8, 6),
            (Filter::Bilinear, 12, 8, 9, 6),
            (Filter::Bilinear, 15, 10, 6, 4),
            (Filter::Bilinear, 14, 7, 4, 2),
            (Filter::Bilinear, 16, 10, 8, 5),
            (Filter::Bilinear, 16, 8, 4, 2),
            (Filter::Bilinear, 12, 6, 2, 1),
        ] {
            let mut scaler = Scaler::new(&gpu.0, filter, (10, 7), to).unwrap();
            for (left, top) in [(1, 1), (-1, 0), (-2, -1), (-3, -1)] {
                if left + columns <= 0 || top + rows <= 0 {
                    continue;
                }
                let dest = RECT { left, top, right: left + columns, bottom: top + rows };
                let reference = scaler.apply(&reference_src, (width, height), dest).unwrap();
                assert!(scaler.release_scratch(), "reference must use two passes");
                let (bytes, pitch) = read(&gpu, &reference);
                let expected: Vec<_> = bytes.chunks_exact(pitch).flat_map(|row| &row[..row_bytes]).copied().collect();
                let output = scaler.apply(&src, (width, height), dest).unwrap();
                assert!(!scaler.release_scratch(), "direct reduction allocated scratch");
                check_pixels(&gpu, &output, row_bytes, &expected);
            }
        }
    }
}

#[test]
fn bilinear_desktop_reduction_matches_clamped_reference_on_both_axes() {
    let gpu = warp();
    let format = DXGI_FORMAT_B8G8R8A8_UNORM;
    for (width, height, w, h, direct) in
        [(1366, 768, 1280, 720, true), (4096, 8, 4095, 5, false), (8, 4096, 5, 4095, false)]
    {
        let size = (width, height);
        let pixels = desktop_pattern(size);
        let source = upload(&gpu.0, size, format, &pixels);
        let reference = upload_with_extra_mip(&gpu.0, size, format, &pixels, true);
        let rect = RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
        let mut scaler = Scaler::new(&gpu.0, Filter::Bilinear, (w, h), format).unwrap();
        let baseline = scaler.apply(&reference, size, rect).unwrap();
        assert!(scaler.release_scratch());
        let (bytes, pitch) = read(&gpu, &baseline);
        let row = w as usize * 4;
        let expected: Vec<_> = bytes.chunks_exact(pitch).flat_map(|r| &r[..row]).copied().collect();
        let output = scaler.apply(&source, size, rect).unwrap();
        assert_eq!(scaler.release_scratch(), !direct);
        check_pixels(&gpu, &output, row, &expected);
    }
}

#[test]
fn bilinear_scrgb_reductions_preserve_signed_zero_and_nonfinite_results() {
    let gpu = warp();
    let fp = DXGI_FORMAT_R16G16B16A16_FLOAT;
    // At 2:1, the first channel visits all 65,536 FP16 encodings.
    // Other channels include pairs of -0 and opposite infinities.
    let pixels: Vec<_> = (0..=u16::MAX)
        .flat_map(|i| [i, 0x8000, if i % 2 == 0 { 0x7c00 } else { 0xfc00 }, i.rotate_left(5)])
        .flat_map(u16::to_le_bytes)
        .collect();
    let src = upload(&gpu.0, (256, 256), fp, &pixels);
    let reference = upload_with_extra_mip(&gpu.0, (256, 256), fp, &pixels, true);
    for (width, reduced) in [
        (256, 255),
        (256, 173),
        (256, 128),
        (256, 192),
        (252, 168),
        (250, 100),
        (252, 84),
        (252, 72),
        (256, 64),
        (250, 50),
        (252, 42),
    ] {
        let size = (reduced, reduced);
        let dest = RECT { left: 0, top: 0, right: reduced as i32, bottom: reduced as i32 };
        let mut scaler = Scaler::new(&gpu.0, Filter::Bilinear, size, fp).unwrap();
        let baseline = scaler.apply(&reference, (width, width), dest).unwrap();
        assert!(scaler.release_scratch());
        let (bytes, pitch) = read(&gpu, &baseline);
        let row = reduced as usize * 8;
        let expected: Vec<_> = bytes.chunks_exact(pitch).flat_map(|r| &r[..row]).copied().collect();
        let output = scaler.apply(&src, (width, width), dest).unwrap();
        assert!(!scaler.release_scratch());
        check_pixels(&gpu, &output, row, &expected);
    }
}

fn batch_event(device: &ID3D11Device) -> ID3D11Query {
    let mut event = None;
    let desc = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
    unsafe { device.CreateQuery(&desc, Some(&mut event)).unwrap() };
    event.unwrap()
}

// Wait for prior commands without copying frames back in the timed region.
fn finish_batch(context: &ID3D11DeviceContext, event: &ID3D11Query) {
    use hdrkit::windows::core::Interface;
    use hdrkit::windows::Win32::Foundation::S_OK;

    unsafe { context.End(event) };
    let start = std::time::Instant::now();
    loop {
        // The Result wrapper loses S_FALSE (not ready). A null destination
        // and zero bytes request status only.
        let status =
            unsafe { (context.vtable().GetData)(context.as_raw(), event.as_raw(), std::ptr::null_mut(), 0, 0) };
        status.ok().unwrap();
        if status == S_OK {
            return;
        }
        assert!(start.elapsed().as_secs() < 30, "WARP event did not complete");
        std::thread::yield_now();
    }
}

fn bilinear_batches(size: (u32, u32)) {
    use std::io::Write;
    use std::time::Instant;

    let gpu = warp();
    let fp = DXGI_FORMAT_R16G16B16A16_FLOAT;
    let dest = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
    // Vary both axes, including negative values and highlights, without
    // synthesizing a whole desktop one pixel at a time in debug builds.
    let strip: Vec<_> = (0..size.0 * 8)
        .flat_map(|i| {
            let v = (i * 73 % 4096 + 1) as f32;
            [half(v / 512.0), 0x8000 | half(1.0 / v), half(v / 4096.0), half(1.0)]
        })
        .flat_map(u16::to_le_bytes)
        .collect();
    assert!(size.1.is_multiple_of(8));
    let pixels = strip.repeat(size.1 as usize / 8);
    let event = batch_event(&gpu.0);

    // An unused second mip forces the reference path with identical mip
    // zero. Warm shaders, textures and bindings before either measurement.
    let mut paths = [true, false].map(|extra_mip| {
        let input = upload_with_extra_mip(&gpu.0, size, fp, &pixels, extra_mip);
        let mut scaler = Scaler::new(&gpu.0, Filter::Bilinear, (1920, 1080), fp).unwrap();
        let frame = scaler.apply(&input, size, dest).unwrap();
        finish_batch(&gpu.1, &event);
        (scaler, input, frame)
    });
    drop(pixels);

    let mut samples = [[[0u128; 2]; 2]; 7];
    for (i, pair) in samples.iter_mut().enumerate() {
        for path in [i % 2, 1 - i % 2] {
            let (scaler, input, frame) = &mut paths[path];
            let start = Instant::now();
            for _ in 0..4 {
                *frame = scaler.apply(input, size, dest).unwrap();
            }
            let submit = start.elapsed();
            finish_batch(&gpu.1, &event);
            pair[path] = [submit.as_micros(), start.elapsed().as_micros()];
        }
    }

    assert!(paths[0].0.release_scratch());
    assert!(!paths[1].0.release_scratch());
    let (baseline, before_pitch) = read(&gpu, &paths[0].2);
    let (direct, after_pitch) = read(&gpu, &paths[1].2);
    for y in 0..1080 {
        let before = &baseline[y * before_pitch..][..1920 * 8];
        let after = &direct[y * after_pitch..][..1920 * 8];
        assert!(before == after, "FP16 mismatch at row {y}");
    }

    let medians = |path: usize| {
        [0, 1].map(|metric| {
            let mut values = samples.map(|pair| pair[path][metric]);
            values.sort_unstable();
            values[values.len() / 2]
        })
    };
    let _ = writeln!(
        std::io::stdout().lock(),
        "WARP FP16 {size:?} to 1080p median of 7 x 4 frames [submit, complete] us: two-pass {:?}, direct {:?}",
        medians(0),
        medians(1)
    );
}

#[test]
fn bilinear_1440p_to_1080p_matches_two_pass_scrgb_at_every_pixel() {
    bilinear_batches((2560, 1440));
}

#[test]
#[ignore = "opt-in 4K WARP workload"]
fn benchmark_bilinear_4k() {
    bilinear_batches((3840, 2160));
}

#[test]
fn area_halving_scrgb_matches_two_pass_signed_zero_and_nonfinite_results() {
    let gpu = warp();
    let fp = DXGI_FORMAT_R16G16B16A16_FLOAT;
    let size = (8, 8);
    let edges = [0x0001, 0x8001, 0x7bff, 0xfbff, 0x7c00, 0xfc00, 0x0000, 0x8000];
    let pixels: Vec<_> = (0..64)
        .flat_map(|i| [0x8000, if i % 2 == 0 { 0xfe44 } else { 0x7e01 }, edges[i % 8], edges[i / 8]])
        .flat_map(u16::to_le_bytes)
        .collect();
    let src = upload(&gpu.0, size, fp, &pixels);
    let mut scaler = Scaler::new(&gpu.0, Filter::Area, size, fp).unwrap();
    let full = RECT { left: 0, top: 0, right: 8, bottom: 8 };
    let inset = RECT { left: 2, top: 2, right: 6, bottom: 6 };
    // Feeding the previous output back requires the original two passes.
    let copy = scaler.apply(&src, size, full).unwrap();
    let reference = scaler.apply(&copy, size, inset).unwrap();
    let (bytes, pitch) = read(&gpu, &reference);
    let expected: Vec<_> = bytes.chunks_exact(pitch).flat_map(|row| &row[..64]).copied().collect();
    let output = scaler.apply(&src, size, inset).unwrap();
    check_pixels(&gpu, &output, 64, &expected);
}

#[test]
fn area_respects_half_texel_coverage_on_both_axes() {
    let gpu = warp();
    // 3x5 -> 2x2: share the middle column and row equally across neighboring pixels.
    let mut pixels = Vec::new();
    for y in [0, 0, 180, 240, 240] {
        for x in [0, 90, 240] {
            let center = if x == 90 && y == 180 { 255 } else { 0 };
            pixels.extend_from_slice(&[x, y, center, if x == 0 { 0 } else { 255 }]);
        }
    }
    let full = RECT { left: 0, top: 0, right: 2, bottom: 2 };
    let expected = [30, 36, 17, 85, 190, 36, 17, 255, 30, 228, 17, 85, 190, 228, 17, 255];
    for format in [DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM] {
        let source = upload(&gpu.0, (3, 5), format, &pixels);
        let mut scaler = Scaler::new(&gpu.0, Filter::Area, (2, 2), format).unwrap();
        let out = scaler.apply(&source, (3, 5), full).unwrap();
        check_pixels(&gpu, &out, 8, &expected);
    }
}

#[test]
fn area_averages_all_phases_of_five_to_four_and_nine_to_eight_shrinks() {
    let gpu = warp();
    let square = |levels: &[u8]| {
        levels.iter().flat_map(|&y| levels.iter().flat_map(move |&x| [x, y, 255 - x, 255 - y])).collect::<Vec<_>>()
    };
    let cases: &[(&[u8], &[u8])] = &[
        // Successive weight pairs are 4:1 through 1:4, then 8:1 through 1:8.
        (&[0, 100, 200, 50, 250], &[20, 140, 110, 210]),
        (&[0, 180, 0, 180, 0, 180, 0, 180, 0], &[20, 140, 60, 100, 100, 60, 140, 20]),
    ];
    for &(source, expected) in cases {
        let side = expected.len() as u32;
        let size = (source.len() as u32, source.len() as u32);
        let source = square(source);
        let expected = square(expected);
        let full = RECT { left: 0, top: 0, right: side as i32, bottom: side as i32 };
        for format in [DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM] {
            let input = upload(&gpu.0, size, format, &source);
            let mut scaler = Scaler::new(&gpu.0, Filter::Area, (side, side), format).unwrap();
            let out = scaler.apply(&input, size, full).unwrap();
            check_pixels(&gpu, &out, side as usize * 4, &expected);
        }
    }
}

#[test]
fn area_averages_one_white_column_in_four_to_a_flat_quarter() {
    let gpu = warp();
    let stripes: Vec<u8> = (0..64 * 16).flat_map(|i| if i % 4 == 0 { [255; 4] } else { [0, 0, 0, 255] }).collect();
    let source = upload(&gpu.0, (64, 16), DXGI_FORMAT_B8G8R8A8_UNORM, &stripes);
    let mut scaler = Scaler::new(&gpu.0, Filter::Area, (16, 4), DXGI_FORMAT_B8G8R8A8_UNORM).unwrap();
    let quarter = RECT { left: 0, top: 0, right: 16, bottom: 4 };
    let (bytes, pitch) = read(&gpu, &scaler.apply(&source, (64, 16), quarter).unwrap());
    let blue: Vec<u8> = (0..4).flat_map(|y| (0..16).map(move |x| y * pitch + x * 4)).map(|i| bytes[i]).collect();
    assert!(blue.iter().all(|&b| (63..=65).contains(&b)), "{blue:?}");
}

#[test]
fn bilinear_three_to_one_selects_unorm_centers_including_alpha() {
    let gpu = warp();
    let mut pixels = vec![255; 49 * 49 * 4];
    let mut expected = Vec::new();
    for i in 0..=255u8 {
        let x = usize::from(i % 16) * 3 + 1;
        let y = usize::from(i / 16) * 3 + 1;
        let at = (y * 49 + x) * 4;
        let pixel = [i, 255 - i, i ^ 0x55, i.wrapping_mul(3)];
        pixels[at..at + 4].copy_from_slice(&pixel);
        expected.extend_from_slice(&pixel);
    }
    let full = RECT { left: 0, top: 0, right: 16, bottom: 16 };
    for format in [DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM] {
        let src = upload(&gpu.0, (49, 49), format, &pixels);
        let mut scaler = Scaler::new(&gpu.0, Filter::Bilinear, (16, 16), format).unwrap();
        let out = scaler.apply(&src, (48, 48), full).unwrap();
        check_pixels(&gpu, &out, 16 * 4, &expected);
    }
}

#[test]
fn bilinear_interpolates_signed_scrgb_and_clamps_both_edges() {
    let gpu = warp();
    let format = DXGI_FORMAT_R16G16B16A16_FLOAT;
    let negative = half(0.5) | 0x8000;
    let pixels = |xs: &[u16], ys: &[u16], blue: u16| {
        ys.iter()
            .flat_map(|&y| xs.iter().flat_map(move |&x| [x, y, blue, half(0.5)]))
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>()
    };
    // Only the first two columns and rows contain the capture. The blue channel starts at -0;
    // accumulating it from +0 should yield +0, just as in the original loop.
    let input = pixels(&[negative, half(3.5), half(12.0)], &[half(0.5), half(2.5), half(12.0)], 0x8000);
    let source = upload(&gpu.0, (3, 3), format, &input);
    let mut scaler = Scaler::new(&gpu.0, Filter::Bilinear, (4, 4), format).unwrap();
    let full = RECT { left: 0, top: 0, right: 4, bottom: 4 };
    let output = scaler.apply(&source, (2, 2), full).unwrap();
    let expected =
        pixels(&[negative, half(0.5), half(2.5), half(3.5)], &[half(0.5), half(1.0), half(2.0), half(2.5)], 0);
    check_pixels(&gpu, &output, 32, &expected);
}
