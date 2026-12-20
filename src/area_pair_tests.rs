// Compare the public single-pass Area path against the separable shader on WARP.
// The extra (unread) source mip keeps the reference on the separable path.
#[test]
fn dyadic_area_pairs_match_the_separable_filter() {
    use std::io::Write;
    use std::time::Instant;

    let device = warp_device();
    let context = unsafe { device.GetImmediateContext().unwrap() };
    let bgra = DXGI_FORMAT_B8G8R8A8_UNORM;
    let rgba = DXGI_FORMAT_R8G8B8A8_UNORM;
    let fp = DXGI_FORMAT_R16G16B16A16_FLOAT;
    let with_extra_mip = |source: &ID3D11Texture2D| {
        let desc = D3D11_TEXTURE2D_DESC { MipLevels: 2, ..description(source) };
        let mut reference = None;
        unsafe {
            device.CreateTexture2D(&desc, None, Some(&mut reference)).unwrap();
            let reference = reference.unwrap();
            context.CopySubresourceRegion(&reference, 0, 0, 0, 0, source, 0, None);
            reference
        }
    };
    // Exercise padded captures, panning, independent ratios and all output formats.
    for (from, to) in [(bgra, bgra), (rgba, bgra), (bgra, rgba), (rgba, fp)] {
        let source = patterned(&device, (67, 45), from);
        let reference = with_extra_mip(&source);
        for (content, extent) in [((60, 40), (48, 32)), ((63, 45), (56, 40)), ((60, 45), (48, 40))] {
            for (x, y) in [(0, 0), (3, 5), (-9, -3)] {
                let dst = RECT { left: x, top: y, right: x + extent.0, bottom: y + extent.1 };
                let mut baseline = Scaler::new(&device, Filter::Area, (50, 37), to).unwrap();
                let mut candidate = Scaler::new(&device, Filter::Area, (50, 37), to).unwrap();
                let before = baseline.apply(&reference, content, dst).unwrap();
                let after = candidate.apply(&source, content, dst).unwrap();
                assert!(baseline.release_scratch());
                assert!(!candidate.release_scratch());
                assert!(read_pixels(&device, &before) == read_pixels(&device, &after), "{content:?} {dst:?}");
            }
        }
    }

    // 1440x900 desktop capture to 1280x800. Alternate path order, with
    // both warmed, wait for the GPU and keep readback outside the timer.
    let content = (1440, 900);
    let output = (1280, 800);
    let dst = RECT { left: 0, top: 0, right: 1280, bottom: 800 };
    let source = patterned(&device, content, bgra);
    let reference = with_extra_mip(&source);
    let mut baseline = Scaler::new(&device, Filter::Area, output, bgra).unwrap();
    let mut candidate = Scaler::new(&device, Filter::Area, output, bgra).unwrap();
    let before = baseline.apply(&reference, content, dst).unwrap();
    let after = candidate.apply(&source, content, dst).unwrap();
    assert!(read_pixels(&device, &before) == read_pixels(&device, &after));
    let mut samples = [[0u128; 2]; 7];
    for (i, pair) in samples.iter_mut().enumerate() {
        for path in [i % 2, 1 - i % 2] {
            let start = Instant::now();
            for _ in 0..3 {
                if path == 0 {
                    baseline.apply(&reference, content, dst).unwrap();
                } else {
                    candidate.apply(&source, content, dst).unwrap();
                }
            }
            wait(&device);
            pair[path] = start.elapsed().as_micros();
        }
    }
    let medians = [0, 1].map(|path| {
        let mut times = samples.map(|pair| pair[path]);
        times.sort_unstable();
        times[times.len() / 2]
    });
    let wins = samples.iter().filter(|pair| pair[1] < pair[0]).count();
    let scratch_kib = texels((baseline.capacity.0, u32::from(baseline.middle_rows))) * 8 / 1024;
    assert!(baseline.release_scratch());
    assert!(!candidate.release_scratch());
    let _ = writeln!(
        std::io::stdout().lock(),
        "WARP Area 1440x900 -> 1280x800, median of 7 x 3 frames [separable, direct] us: {medians:?}; \
         {wins}/7 paired wins, separable scratch {scratch_kib} KiB, direct scratch 0"
    );
}

#[test]
#[ignore = "opt-in benchmark for an unshipped standalone shader"]
fn measure_three_to_one_area_without_changing_the_shipping_shader() {
    use std::io::Write;
    use std::time::Instant;

    // Unused by all normal draws; load this small standalone pixel shader
    // only in the candidate's 3:1 case. The general program stays identical.
    let candidate_source = r#"
Texture2D<float4> frame : register(t0);
cbuffer Box : register(b0) {
    float2 offset;
    float2 scale;
};

float4 area3(float4 position : SV_Position) : SV_Target {
    int3 p = int3((position.xy - offset) * scale, 0);
    precise float4 vertical = 0;
    [unroll] for (int row = 0; row < 3; row++) {
        precise float4 horizontal = 0;
        [unroll] for (int col = 0; col < 3; col++)
            horizontal += frame.Load(p + int3(col, row, 0));
        vertical += f16tof32(f32tof16(horizontal / scale.x));
    }
    return vertical / scale.y;
}
"#;
    let blob = unsafe { compile(candidate_source, s!("area3"), s!("ps_5_0"), &[D3D_SHADER_MACRO::default()]).unwrap() };
    let device = warp_device();
    let mut shader = None;
    unsafe { device.CreatePixelShader(bytes(&blob), None, Some(&mut shader)).unwrap() };
    let shader = shader.unwrap();
    let bgra = DXGI_FORMAT_B8G8R8A8_UNORM;
    let rgba = DXGI_FORMAT_R8G8B8A8_UNORM;
    let fp = DXGI_FORMAT_R16G16B16A16_FLOAT;
    let draw = |scaler: &mut Scaler, input: &ID3D11Texture2D, content, dst: RECT, force: bool| {
        if force {
            let extent = scaler_extent(dst).unwrap();
            assert!(scaler.blit_single(input, &description(input), content, dst, extent, Some((3.0, 3.0))).unwrap());
            scaler.output.as_ref().unwrap().0.clone()
        } else {
            scaler.apply(input, content, dst).unwrap()
        }
    };
    for (from, to) in [(bgra, bgra), (rgba, bgra), (bgra, rgba), (rgba, fp)] {
        let input = patterned(&device, (63, 47), from);
        let mut baseline = Scaler::new(&device, Filter::Area, (19, 13), to).unwrap();
        let mut candidate = Scaler::new(&device, Filter::Area, (19, 13), to).unwrap();
        candidate.program.pixels[0] = shader.clone();
        for (x, y) in [(0, 0), (3, 5), (-9, -3)] {
            let dst = RECT { left: x, top: y, right: x + 20, bottom: y + 15 };
            let before = draw(&mut baseline, &input, (60, 45), dst, false);
            let after = draw(&mut candidate, &input, (60, 45), dst, true);
            assert!(read_pixels(&device, &before) == read_pixels(&device, &after), "panned {dst:?}");
        }
    }
    // Same-size sources, programs, and target formats across each pair;
    // 2:1 controls the existing direct branch and 4:3 the separable path.
    for (size, output, force) in [
        ((3840, 2160), (1280, 720), true),
        ((1920, 1080), (640, 360), true),
        ((1920, 1080), (960, 540), false),
        ((1280, 720), (960, 540), false),
    ] {
        let input = patterned(&device, size, bgra);
        let dst = RECT { left: 0, top: 0, right: output.0 as i32, bottom: output.1 as i32 };
        let mut scalers = [false, true].map(|is_candidate| {
            let mut scaler = Scaler::new(&device, Filter::Area, output, bgra).unwrap();
            if is_candidate && force {
                scaler.program.pixels[0] = shader.clone();
            }
            draw(&mut scaler, &input, size, dst, is_candidate && force);
            wait(&device);
            scaler
        });
        let mut samples = [[0u128; 2]; 7];
        for (i, pair) in samples.iter_mut().enumerate() {
            for path in [i % 2, 1 - i % 2] {
                let start = Instant::now();
                for _ in 0..2 {
                    draw(&mut scalers[path], &input, size, dst, path == 1 && force);
                }
                wait(&device);
                pair[path] = start.elapsed().as_micros();
            }
        }
        let [before, after] = scalers.each_ref().map(|s| read_pixels(&device, &s.output.as_ref().unwrap().0));
        assert!(before == after, "{size:?} -> {output:?}");
        let medians = [0, 1].map(|path| {
            let mut times = samples.map(|pair| pair[path]);
            times.sort_unstable();
            times[times.len() / 2]
        });
        let wins = samples.iter().filter(|pair| pair[1] < pair[0]).count();
        let _ = writeln!(
            std::io::stdout().lock(),
            "WARP Area isolated {size:?} -> {output:?} [shipping, candidate] us for two frames: {medians:?}; {wins}/7"
        );
    }
}

#[test]
fn measure_integer_area_weights_on_the_existing_separable_path() {
    use std::io::Write;
    use std::time::Instant;

    let old = "    float total = 0;\n    [loop] for";
    let new = r#"    [branch] if (FILTER == 1 && areaTaps == k) {
        // At an aligned integer step every covered texel has unit weight.
        [loop] for (int i = first; i < stop; i++)
            sum += frame.Load(int3(across + int2(axis) * clamp(i, 0, last), 0));
        return sum / areaTaps;
    }
    float total = 0;
    [loop] for"#;
    assert_eq!(RESAMPLE.matches(old).count(), 1);
    let source = RESAMPLE.replace(old, new);
    let defines = [D3D_SHADER_MACRO { Name: s!("FILTER"), Definition: s!("1") }, D3D_SHADER_MACRO::default()];
    let blob = unsafe { compile(&source, s!("resample"), s!("ps_5_0"), &defines).unwrap() };
    let device = warp_device();
    let mut shader = None;
    unsafe { device.CreatePixelShader(bytes(&blob), None, Some(&mut shader)).unwrap() };
    let shader = shader.unwrap();
    let bgra = DXGI_FORMAT_B8G8R8A8_UNORM;
    let rgba = DXGI_FORMAT_R8G8B8A8_UNORM;
    let fp = DXGI_FORMAT_R16G16B16A16_FLOAT;
    let scalers = |output, format| {
        let baseline = Scaler::new(&device, Filter::Area, output, format).unwrap();
        let mut candidate = Scaler::new(&device, Filter::Area, output, format).unwrap();
        candidate.program.pixels[0] = shader.clone();
        [baseline, candidate]
    };
    for (from, to) in [(bgra, bgra), (rgba, fp), (fp, fp), (fp, bgra)] {
        let input = patterned(&device, (63, 47), from);
        for (dw, dh) in [(20, 15), (12, 9), (30, 15), (45, 30), (48, 40)] {
            let mut paths = scalers((51, 42), to);
            for (x, y) in [(0, 0), (3, 5), (-9, -3)] {
                let dst = RECT { left: x, top: y, right: x + dw, bottom: y + dh };
                let [a, b] = paths.each_mut().map(|s| read_pixels(&device, &s.apply(&input, (60, 45), dst).unwrap()));
                assert!(a == b, "{dst:?} from {from:?} to {to:?}");
            }
        }
    }
    for (content, output) in [
        ((3840, 2160), (1280, 720)),
        ((1920, 1080), (384, 216)),
        ((1920, 1080), (960, 540)),
        ((1280, 720), (960, 540)),
    ] {
        let dst = RECT { left: 0, top: 0, right: output.0 as i32, bottom: output.1 as i32 };
        let input = patterned(&device, content, bgra);
        let mut paths = scalers(output, bgra);
        let [a, b] = paths.each_mut().map(|s| read_pixels(&device, &s.apply(&input, content, dst).unwrap()));
        assert!(a == b, "{content:?} -> {output:?}");
        let mut samples = [[0u128; 2]; 9];
        for (i, pair) in samples.iter_mut().enumerate() {
            for path in [i % 2, 1 - i % 2] {
                let start = Instant::now();
                for _ in 0..2 {
                    paths[path].apply(&input, content, dst).unwrap();
                }
                wait(&device);
                pair[path] = start.elapsed().as_micros();
            }
        }
        let medians = [0, 1].map(|path| {
            let mut times = samples.map(|pair| pair[path]);
            times.sort_unstable();
            times[times.len() / 2]
        });
        let wins = samples.iter().filter(|p| p[1] < p[0]).count();
        let _ = writeln!(
            std::io::stdout().lock(),
            "WARP integer Area {content:?} -> {output:?}: two frames [shipping, unit weights] us: {medians:?}; {wins}/9"
        );
    }
}
