// HLSL for every program. The library compiles it at run time only when
// the build script could not, and its tests compare both. Shared with
// build.rs through include!, so keep this file free of crate paths.

pub(crate) const VERTEX: &str = r#"
struct Vertex {
    float4 position : SV_Position;
    float2 uv : TEXCOORD;
};

// one triangle covering the viewport, uv runs 0 to 1 across it
Vertex vs(uint id : SV_VertexID) {
    Vertex v;
    v.uv = float2((id << 1) & 2, id & 2);
    v.position = float4(v.uv * float2(2, -2) + float2(-1, 1), 0, 1);
    return v;
}
"#;

pub(crate) const TONEMAP: &str = r#"
Texture2D<float4> frame : register(t0);
cbuffer Curve : register(b0) {
    // scRGB to sdr-relative linear light
    float scale;
    float knee;
    float soft;
};

float4 sdr(float4 position : SV_Position) : SV_Target {
    float3 c = max(frame.Load(int3(position.xy, 0)).rgb * scale, 0);
    float m = max(c.r, max(c.g, c.b));
    // one factor for all channels keeps the hue of bright colors
    if (m > knee) {
        float e = m - knee;
        c *= (knee + e / (1 + e / soft)) / m;
    }
    c = saturate(c);
    return float4(c <= 0.0031308 ? c * 12.92 : 1.055 * pow(c, 1 / 2.4) - 0.055, 1);
}
"#;

pub(crate) const PQ: &str = r#"
Texture2D<float4> frame : register(t0);
SamplerState bilinear : register(s0);
cbuffer Crop : register(b0) {
    float2 scale;
    float shift;
    // nits for sdr white when the frame holds sRGB values, 0 when it holds scRGB
    float white;
    // The sampler only knows the whole texture, not the active region.
    float2 lastCenter;
};

static const float3x3 BT709_TO_BT2020 = {
    0.627404, 0.329283, 0.043313,
    0.069097, 0.919540, 0.011362,
    0.016391, 0.088013, 0.895595,
};

float3 pq(float2 uv) {
    float3 c = frame.SampleLevel(bilinear, min(uv * scale, lastCenter), 0).rgb;
    if (white > 0) {
        c = saturate(c);
        c = (c <= 0.04045 ? c / 12.92 : pow((c + 0.055) / 1.055, 2.4)) * white / 80;
    }
    float3 nits = mul(BT709_TO_BT2020, c) * 80;
    float3 y = pow(saturate(nits / 10000), 0.1593017578125);
    return pow((0.8359375 + 18.8515625 * y) / (1 + 18.6875 * y), 78.84375);
}

// p010 keeps limited range 10 bit codes in the top bits of each 16 bit sample
float code(float v) {
    return round(v) * 64 / 65535;
}

float bt2020_luma(float3 c) {
    return dot(c, float3(0.2627, 0.6780, 0.0593));
}

float luma(float4 position : SV_Position, float2 uv : TEXCOORD) : SV_Target {
    return code(64 + 876 * bt2020_luma(pq(uv)));
}

// left chroma siting: in line with the left luma column, halfway between the two rows
float2 chroma(float4 position : SV_Position, float2 uv : TEXCOORD) : SV_Target {
    float3 c = pq(uv - float2(shift, 0));
    float y = bt2020_luma(c);
    return float2(code(512 + 896 * (c.b - y) / 1.8814), code(512 + 896 * (c.r - y) / 1.4746));
}
"#;

pub(crate) const RESAMPLE: &str = r#"
Texture2D<float4> frame : register(t0);
cbuffer Resample : register(b0) {
    // Destination origin, or the first pixel center for a direct 2x2 box.
    float2 offset;
    // Source step on the filtered axis. The other value is the row step
    // on a horizontal pass or the scratch row offset on a vertical pass.
    float2 scale;
    // the axis this pass filters, the other passes straight through
    float2 axis;
    // Content length on this axis, then the exact area tap count:
    // 0 for a general filter, -1 for a direct average, -2 for
    // a direct pair weighted by the sample position.
    float2 limit;
};

static const float PI = 3.14159265;

// window half width in source texels when each output pixel covers k of them
float radius(float k) {
    if (FILTER == 0) return 1;
    if (FILTER == 1) return k / 2 + 0.5;
    if (FILTER == 2) return 2 * k;
    return 3 * k;
}

// Area measures coverage from the texel's left edge, not its center.
float coverage(float edge, float k) {
    return max(0, min(edge + 1, k / 2) - max(edge, -k / 2));
}

// weight of the texel whose center sits d source texels from the sample point
float weight(float d, float k) {
    if (FILTER == 0) return max(0, 1 - abs(d));
    float x = abs(d) / k;
    // catmull-rom
    if (FILTER == 2) return x < 1 ? (1.5 * x - 2.5) * x * x + 1 : x < 2 ? ((-0.5 * x + 2.5) * x - 4) * x + 2 : 0;
    if (x < 1e-4) return 1;
    return x < 3 ? 3 * sin(PI * x) * sin(PI * x / 3) / (PI * PI * x * x) : 0;
}

float4 bilinearPair(float4 a, float4 b, float first) {
    // Preserve the two-pass accumulation order, including its initial
    // positive zero. Multiplying a by its weight alone can keep -0.
    precise float4 taps = mad(first, a, 0);
    taps = mad(1 - first, b, taps);
    return taps;
}

float4 averagePair(float4 a, float4 b) {
    if (FILTER == 0) return bilinearPair(a, b, 0.5);
    // Keep the second tap first in the mad, and preserve the Area loop's
    // initial positive zero when both samples are negative zero.
    precise float4 sum = mad(1, b, a);
    precise float4 mean = mad(0.5, sum, 0);
    return mean;
}

float4 weightedPair(float4 a, float4 b, float first, float step) {
    if (FILTER == 0) return bilinearPair(a, b, first);
    precise float4 sum = mad(step - first, b, first * a);
    return sum / step;
}

float4 resample(float4 position : SV_Position) : SV_Target {
    if ((FILTER == 0 || FILTER == 1) && limit.y < 0) {
        // Area's offset includes half a pixel, so this gives the left/top
        // edge. For bilinear, floor(center - 0.5) gives the left/top
        // sample and its fractional part gives the right/bottom weight.
        // Preserve the two-pass center rounding before subtracting 0.5
        // for ratios like 4:3 that have no exact binary representation.
        precise float2 edge = (position.xy - offset) * scale;
        if (FILTER == 0) edge -= 0.5;
        int3 p = int3(edge, 0);
        float4 tl = frame.Load(p);
        float4 tr = frame.Load(p, int2(1, 0));
        float4 bl = frame.Load(p, int2(0, 1));
        float4 br = frame.Load(p, int2(1, 1));
        [branch] if (limit.y == -1) {
            float4 a = averagePair(tl, tr);
            float4 b = averagePair(bl, br);
            return averagePair(f16tof32(f32tof16(a)), f16tof32(f32tof16(b)));
        }
        // Area uses the two overlap lengths. Bilinear uses the fractional position
        // on each axis. Keep the zero-weight neighbor at exact centers:
        // 0 * infinity must still propagate a NaN on scRGB.
        float2 first = 1 - frac(edge);
        float4 a = weightedPair(tl, tr, first.x, scale.x);
        float4 b = weightedPair(bl, br, first.x, scale.x);
        return weightedPair(f16tof32(f32tof16(a)), f16tof32(f32tof16(b)), first.y, scale.y);
    }
    float2 pixel = position.xy - offset;
    precise float c = dot(pixel * scale.xx, axis);
    // a kernel never gets narrower than a source texel, so upscaling stays smooth
    float k = max(scale.x, 1);
    float r = radius(k);
    // Horizontal: (0, pixel.y * row step). Vertical: (pixel.x, row offset).
    // Only the final load address changes, never the filter phase or clamp.
    // axis.x is +0 or 1. Pass-through positions are nonnegative, and the
    // negative row offset is already integral, so truncation matches floor.
    int2 across = int2(pixel.x * axis.y, asuint(axis.x) ? pixel.y * scale.y : scale.y);
    int last = int(limit.x) - 1;
    float areaTaps = limit.y;
    // The sample centered at ceil(c+r)+0.5 is always outside the filter window.
    int first = int(floor(c - r));
    int stop = int(ceil(c + r));
    // Linear interpolation needs only the two texel centers bracketing c.
    if (FILTER == 0) {
        first = int(floor(c - 0.5));
        // Keep the loop's operation order: reassociation can change FP16 rounding and signed zero.
        precise float4 taps = 0;
        precise float weights = 0;
        [unroll] for (int j = 0; j < 2; j++) {
            int i = first + j;
            float w = weight((i - c) + 0.5, k);
            float4 texel = frame.Load(int3(across + int2(axis) * clamp(i, 0, last), 0));
            taps = mad(w, texel, taps);
            weights += w;
        }
        return taps / weights;
    } else if (FILTER == 1 && areaTaps > 0) {
        first = int(c - 0.5 * k);
        stop = first + int(areaTaps);
    }
    float4 sum = 0;
    float total = 0;
    [loop] for (int i = first; i < stop; i++) {
        float w = FILTER == 1 ? coverage(i - c, k) : weight(i + 0.5 - c, k);
        sum += w * frame.Load(int3(across + int2(axis) * clamp(i, 0, last), 0));
        total += w;
    }
    return sum / total;
}
"#;

/// Every pixel program in index order: its source, NUL-terminated pixel
/// entry points and the FILTER value it is compiled with, if any.
pub(crate) const PROGRAMS: [(&str, &[&str], Option<f32>); 6] = [
    (TONEMAP, &["sdr\0"], None),
    (PQ, &["luma\0", "chroma\0"], None),
    (RESAMPLE, &["resample\0"], Some(0.0)),
    (RESAMPLE, &["resample\0"], Some(1.0)),
    (RESAMPLE, &["resample\0"], Some(2.0)),
    (RESAMPLE, &["resample\0"], Some(3.0)),
];

#[cfg(test)]
#[path = "pq_chroma_tests.rs"]
mod pq_chroma_tests;
