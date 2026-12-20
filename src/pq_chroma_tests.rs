use crate::*;
use std::io::Write;
use std::time::Instant;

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

fn upload(device: &ID3D11Device, size: (u32, u32), format: DXGI_FORMAT, pixels: &[u8]) -> ID3D11Texture2D {
    let desc = D3D11_TEXTURE2D_DESC { BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32, ..texture_desc(size, format) };
    let data = D3D11_SUBRESOURCE_DATA {
        pSysMem: pixels.as_ptr().cast(),
        SysMemPitch: pixels.len() as u32 / size.1,
        SysMemSlicePitch: 0,
    };
    let mut image = None;
    unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut image)).unwrap() };
    image.unwrap()
}

// Both planes, without row padding (which is not part of the frame).
fn plane_bytes(device: &ID3D11Device, image: &ID3D11Texture2D) -> Vec<u8> {
    let mut desc = description(image);
    assert_eq!(desc.Format, DXGI_FORMAT_P010);
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    let mut staging = None;
    unsafe {
        device.CreateTexture2D(&desc, None, Some(&mut staging)).unwrap();
        let staging = staging.unwrap();
        let context = device.GetImmediateContext().unwrap();
        context.CopyResource(&staging, image);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).unwrap();
        let count = (desc.Height * 3 / 2) as usize;
        let width = desc.Width as usize * 2;
        let pitch = mapped.RowPitch as usize;
        let mut out = Vec::with_capacity(width * count);
        for y in 0..count {
            let at = (mapped.pData as *const u8).add(y * pitch);
            out.extend_from_slice(std::slice::from_raw_parts(at, width));
        }
        context.Unmap(&staging, 0);
        out
    }
}

fn gray_codes(device: &ID3D11Device) -> ID3D11Texture2D {
    // Two-by-two tiles keep each chroma sample neutral and enumerate every
    // half-float bit pattern, including signed zeros and non-finite fallbacks.
    let size = (512, 512);
    let mut halves = Vec::with_capacity(512 * 512 * 8);
    for y in 0..512u16 {
        for x in 0..512u16 {
            let value = (y / 2) * 256 + x / 2;
            for k in [value, value, value, 0x3c00] {
                halves.extend_from_slice(&k.to_le_bytes());
            }
        }
    }
    upload(device, size, DXGI_FORMAT_R16G16B16A16_FLOAT, &halves)
}

#[test]
fn finite_gray_samples_encode_neutral_p010_chroma() {
    let device = warp_device();
    let size = (512, 512);
    let input = gray_codes(&device);
    let mut pq = Pq::new(&device, size, 1).unwrap();
    let dst = RECT { left: 0, top: 0, right: 512, bottom: 512 };
    for white in [None, Some(80.0), Some(203.0), Some(1000.0)] {
        let bytes = plane_bytes(&device, &pq.convert(&input, size, dst, white).unwrap());
        for (i, &uv) in bytes[512 * 512 * 2..].as_chunks::<4>().0.iter().enumerate() {
            if i & 0x7c00 != 0x7c00 {
                // Both 10-bit chroma codes are 512, stored in the upper ten bits.
                assert_eq!(uv, [0, 128, 0, 128], "half {i:04x} white {white:?}");
            }
        }
    }
}

#[test]
#[ignore = "opt-in timing for an unshipped neutral-color shortcut"]
fn compare_neutral_chroma_on_grayscale_desktop_and_color_controls() {
    let old = "    float3 c = pq(uv - float2(shift, 0));";
    let new = r#"    float2 at = uv - float2(shift, 0);
    float3 rgb = frame.SampleLevel(bilinear, min(at * scale, lastCenter), 0).rgb;
    // A finite neutral sample encodes neutral chroma at every white level.
    [branch] if (rgb.r == rgb.g && rgb.r == rgb.b && abs(rgb.r) <= 65504)
        return code(512).xx;
    float3 c = pq(at);"#;
    assert_eq!(super::PQ.matches(old).count(), 1);
    let alternative = super::PQ.replace(old, new);
    let defs = [D3D_SHADER_MACRO::default()];
    let compile_entry = |source: &str, name| unsafe { compile(source, name, s!("ps_5_0"), &defs).unwrap() };
    let luma = |source: &str| shader_bytes(&compile_entry(source, s!("luma")));
    assert!(luma(super::PQ) == luma(&alternative));
    let blob = compile_entry(&alternative, s!("chroma"));
    let device = warp_device();
    let mut shader = None;
    unsafe { device.CreatePixelShader(bytes(&blob), None, Some(&mut shader)).unwrap() };
    let shader = shader.unwrap();
    let new_pair = |size| {
        let baseline = Pq::new(&device, size, 1).unwrap();
        let mut candidate = Pq::new(&device, size, 1).unwrap();
        candidate.program.pixels[1] = shader.clone();
        [baseline, candidate]
    };
    let render = |p: &mut Pq, input: &ID3D11Texture2D, size, dst, white| {
        let output = p.convert(input, size, dst, white).unwrap();
        plane_bytes(&device, &output)
    };
    let rect = |(w, h): (u32, u32)| RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
    let size = (512, 512);
    let input = gray_codes(&device);
    let mut pair = new_pair(size);
    for white in [None, Some(80.0), Some(203.0), Some(1000.0)] {
        let [a, b] = pair.each_mut().map(|p| render(p, &input, size, rect(size), white));
        assert!(a == b, "half gray codes, white {white:?}");
    }
    // Generated grayscale desktop, same desktop with colored chrome, one-LSB
    // tints that must not take the neutral path, and a full-color control.
    let size = (1280u32, 720u32);
    for scene in ["gray", "desktop", "tinted", "color"] {
        let mut rgba = Vec::with_capacity((size.0 * size.1 * 4) as usize);
        for y in 0..size.1 {
            for x in 0..size.0 {
                let v = if y % 19 < 3 && x % 53 < 42 { 221 } else { (24 + (y / 71) * 3) as u8 };
                let color = [(x * 11 + y * 3) as u8, (x * 7 + y * 13 + 19) as u8, (x * 23 + y + 97) as u8, 255];
                let pixel = match scene {
                    "color" => color,
                    "desktop" if x < 128 || y < 24 => color,
                    "tinted" => [v, v + 1, v, 255],
                    _ => [v, v, v, 255],
                };
                rgba.extend_from_slice(&pixel);
            }
        }
        let input = upload(&device, size, DXGI_FORMAT_R8G8B8A8_UNORM, &rgba);
        let mut paths = new_pair(size);
        for dst in [rect(size), RECT { left: -6, top: 8, right: 1002, bottom: 648 }] {
            let [a, b] = paths.each_mut().map(|p| render(p, &input, size, dst, Some(203.0)));
            assert!(a == b, "{scene}, {dst:?}");
        }
        for path in &mut paths {
            path.convert(&input, size, rect(size), Some(203.0)).unwrap();
            wait(&device);
        }
        let mut samples = [[0u128; 2]; 9];
        for (i, pair) in samples.iter_mut().enumerate() {
            for path in [i % 2, 1 - i % 2] {
                let start = Instant::now();
                for _ in 0..2 {
                    paths[path].convert(&input, size, rect(size), Some(203.0)).unwrap();
                }
                wait(&device);
                pair[path] = start.elapsed().as_micros();
            }
        }
        let medians = [0, 1].map(|p| {
            let mut t = samples.map(|row| row[p]);
            t.sort_unstable();
            t[4]
        });
        let wins = samples.iter().filter(|row| row[1] < row[0]).count();
        let _ = writeln!(
            std::io::stdout().lock(),
            "WARP {scene} P010 720p, median 9 x 2 complete frames [baseline, neutral] us: {medians:?}, {wins}/9"
        );
    }
}
