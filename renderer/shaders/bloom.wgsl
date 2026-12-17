// Bloom (appended to postprocess_common.wgsl).
//
// A thresholded copy of the scene is downsampled into a chain of half-size levels with the
// 13-tap filter from Jimenez, "Next Generation Post Processing in Call of Duty: Advanced
// Warfare" (2014), then upsampled back with a 3x3 tent filter, each level added onto the next
// larger one. The result is added to the scene in `fs_bloom_composite`.
//
// All colors are linear and premultiplied, so transparent pixels contribute nothing.

struct BloomUniforms {
    // Brightness (max RGB component) where bloom starts.
    threshold: f32,
    // Width of the soft transition below `threshold`.
    knee: f32,
    // Strength of the bloom added to the scene, already divided by the number of levels.
    intensity: f32,
    _padding: f32,
};

@group(1) @binding(0) var<uniform> bloom: BloomUniforms;

// Only bound for `fs_bloom_composite`: the first (largest) bloom level.
@group(0) @binding(2) var bloomTexture: texture_2d<f32>;

fn bloomLuma(c: vec3<f32>) -> f32 {
    return dot(c, vec3<f32>(0.2126, 0.7152, 0.0722));
}

fn tap(uv: vec2<f32>, texel: vec2<f32>, x: f32, y: f32) -> vec4<f32> {
    return textureSampleLevel(inputTexture, inputSampler, uv + texel * vec2<f32>(x, y), 0.0);
}

// 13 bilinear taps forming five overlapping 4-tap boxes. With `karis`, each box is weighted
// by 1 / (1 + luma) so single very bright pixels (specular sparkles on chrome) do not turn
// into flickering blobs.
fn downsample13(uv: vec2<f32>, karis: bool) -> vec4<f32> {
    let texel = 1.0 / vec2<f32>(textureDimensions(inputTexture));
    let a = tap(uv, texel, -2.0, -2.0);
    let b = tap(uv, texel, 0.0, -2.0);
    let c = tap(uv, texel, 2.0, -2.0);
    let d = tap(uv, texel, -1.0, -1.0);
    let e = tap(uv, texel, 1.0, -1.0);
    let f = tap(uv, texel, -2.0, 0.0);
    let g = tap(uv, texel, 0.0, 0.0);
    let h = tap(uv, texel, 2.0, 0.0);
    let i = tap(uv, texel, -1.0, 1.0);
    let j = tap(uv, texel, 1.0, 1.0);
    let k = tap(uv, texel, -2.0, 2.0);
    let l = tap(uv, texel, 0.0, 2.0);
    let m = tap(uv, texel, 2.0, 2.0);

    var boxes = array<vec4<f32>, 5>(
        (d + e + i + j) * 0.25,
        (a + b + f + g) * 0.25,
        (b + c + g + h) * 0.25,
        (f + g + k + l) * 0.25,
        (g + h + l + m) * 0.25,
    );
    var weights = array<f32, 5>(0.5, 0.125, 0.125, 0.125, 0.125);

    var sum = vec4<f32>(0.0);
    var total = 0.0;
    for (var n = 0; n < 5; n++) {
        var w = weights[n];
        if (karis) {
            w /= 1.0 + bloomLuma(boxes[n].rgb);
        }
        sum += boxes[n] * w;
        total += w;
    }
    return sum / total;
}

// 3x3 tent filter, `radius` in source texels.
fn upsampleTent(source: texture_2d<f32>, uv: vec2<f32>, radius: f32) -> vec4<f32> {
    let t = radius / vec2<f32>(textureDimensions(source));
    var sum = textureSampleLevel(source, inputSampler, uv, 0.0) * 4.0;
    sum += textureSampleLevel(source, inputSampler, uv + vec2<f32>(-t.x, 0.0), 0.0) * 2.0;
    sum += textureSampleLevel(source, inputSampler, uv + vec2<f32>(t.x, 0.0), 0.0) * 2.0;
    sum += textureSampleLevel(source, inputSampler, uv + vec2<f32>(0.0, -t.y), 0.0) * 2.0;
    sum += textureSampleLevel(source, inputSampler, uv + vec2<f32>(0.0, t.y), 0.0) * 2.0;
    sum += textureSampleLevel(source, inputSampler, uv + vec2<f32>(-t.x, -t.y), 0.0);
    sum += textureSampleLevel(source, inputSampler, uv + vec2<f32>(t.x, -t.y), 0.0);
    sum += textureSampleLevel(source, inputSampler, uv + vec2<f32>(-t.x, t.y), 0.0);
    sum += textureSampleLevel(source, inputSampler, uv + vec2<f32>(t.x, t.y), 0.0);
    return sum / 16.0;
}

// Scene -> first bloom level: downsample and keep only what is brighter than the threshold.
@fragment
fn fs_bloom_prefilter(in: FullscreenVertexOutput) -> @location(0) vec4<f32> {
    let color = downsample13(in.uv, true);
    let brightness = max(color.r, max(color.g, color.b));
    let knee = max(bloom.knee, 1e-4);
    var soft = clamp(brightness - bloom.threshold + knee, 0.0, 2.0 * knee);
    soft = soft * soft / (4.0 * knee);
    let contribution = max(soft, brightness - bloom.threshold) / max(brightness, 1e-4);
    return color * contribution;
}

@fragment
fn fs_bloom_downsample(in: FullscreenVertexOutput) -> @location(0) vec4<f32> {
    return downsample13(in.uv, false);
}

// Drawn with additive blending onto the next larger level.
@fragment
fn fs_bloom_upsample(in: FullscreenVertexOutput) -> @location(0) vec4<f32> {
    return upsampleTent(inputTexture, in.uv, 1.0);
}

@fragment
fn fs_bloom_composite(in: FullscreenVertexOutput) -> @location(0) vec4<f32> {
    let scene = loadInput(in.position);
    let glow = upsampleTent(bloomTexture, in.uv, 1.0).rgb * bloom.intensity;
    // Glow spilling onto empty (transparent) pixels is light without a surface; give it
    // coverage so it survives compositing over the background and in transparent output.
    let glowCoverage = clamp(max(glow.r, max(glow.g, glow.b)), 0.0, 1.0);
    return vec4<f32>(scene.rgb + glow, scene.a + (1.0 - scene.a) * glowCoverage);
}
