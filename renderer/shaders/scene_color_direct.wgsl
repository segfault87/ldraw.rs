// Output encoding of the low-spec rendering mode (RenderingMode::LowSpec), used in place of
// scene_color.wgsl. Shaders write display-ready color straight to the application's output
// (e.g. the swapchain), so no post-processing pass is needed: the scene's linear color is
// tone mapped here (Khronos PBR Neutral at exposure 1, like the default ToneMapper), and
// sRGB-encoded when the target format does not do it in hardware.
//
// The Rust side prepends `const DIRECT_OUTPUT_ENCODE_SRGB: bool = ...;`.

fn directToneMap(input: vec3<f32>) -> vec3<f32> {
    let startCompression = 0.8 - 0.04;
    let desaturation = 0.15;

    var color = input;
    let x = min(color.r, min(color.g, color.b));
    let offset = select(0.04, x - 6.25 * x * x, x < 0.08);
    color -= offset;

    let peak = max(color.r, max(color.g, color.b));
    if (peak < startCompression) {
        return color;
    }

    let d = 1.0 - startCompression;
    let newPeak = 1.0 - d * d / (peak + d - startCompression);
    color *= newPeak / peak;

    let g = 1.0 - 1.0 / (desaturation * (peak - newPeak) + 1.0);
    return mix(color, vec3<f32>(newPeak), g);
}

// Same signature as the scene encoding, so every scene fragment shader works in both modes.
// Input and output are premultiplied.
fn encodeSceneColor(color: vec4<f32>) -> vec4<f32> {
    let alpha = color.a;
    let straight = max(color.rgb, vec3<f32>(0.0)) / max(alpha, 1e-4);
    var rgb = clamp(directToneMap(straight), vec3<f32>(0.0), vec3<f32>(1.0)) * alpha;
    if (DIRECT_OUTPUT_ENCODE_SRGB) {
        rgb = select(1.055 * pow(rgb, vec3<f32>(1.0 / 2.4)) - 0.055, rgb * 12.92, rgb <= vec3<f32>(0.0031308));
    }
    return vec4<f32>(rgb, alpha);
}
