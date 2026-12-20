// Compare the existing two-tap shader against the public Area path on WARP.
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
    let direct = |scaler: &mut Scaler, src: &ID3D11Texture2D, content: (u32, u32), dest: RECT| {
        let extent = scaler_extent(dest).unwrap();
        let steps = (content.0 as f32 / extent.0 as f32, content.1 as f32 / extent.1 as f32);
        assert!(scaler.blit_single(src, &description(src), content, dest, extent, Some(steps)).unwrap());
        scaler.output.as_ref().unwrap().0.clone()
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
                let after = direct(&mut candidate, &source, content, dst);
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
    let after = direct(&mut candidate, &source, content, dst);
    assert!(read_pixels(&device, &before) == read_pixels(&device, &after));
    let mut samples = [[0u128; 2]; 7];
    for (i, pair) in samples.iter_mut().enumerate() {
        for path in [i % 2, 1 - i % 2] {
            let start = Instant::now();
            for _ in 0..3 {
                if path == 0 {
                    baseline.apply(&reference, content, dst).unwrap();
                } else {
                    direct(&mut candidate, &source, content, dst);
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
