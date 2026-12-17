// Output stage: exposure, tone mapping and compositing over the background.
// Appended to postprocess_common.wgsl.

struct ToneMappingUniforms {
    // Background in display space (sRGB-encoded, straight alpha). Its color fills whatever the
    // scene does not cover; its alpha only feeds the output alpha.
    background: vec4<f32>,
    exposure: f32,
    toneMapper: u32,
    // 1 when the output target is not an sRGB format and the shader has to encode itself.
    encodeSrgb: u32,
    // 1 when the input is a SceneTarget (scene color encoding), 0 when it is already linear.
    decodeInput: u32,
    // Output value for diffuse white: 1 for SDR, > 1 on HDR outputs (e.g. 203 nits / 80 in
    // scRGB).
    paperWhite: f32,
    // Brightest output relative to paper white: 1 for SDR. Tone mappers compress highlights
    // into [0, headroom] instead of [0, 1].
    headroom: f32,
};

@group(1) @binding(0) var<uniform> uniforms: ToneMappingUniforms;

const OPERATOR_NONE: u32 = 0u;
const OPERATOR_REINHARD: u32 = 1u;
const OPERATOR_ACES_FILMIC: u32 = 2u;
const OPERATOR_PBR_NEUTRAL: u32 = 3u;

fn reinhardToneMapping(color: vec3<f32>, headroom: f32) -> vec3<f32> {
    return color / (vec3<f32>(1.0) + color / headroom);
}

// ACES filmic fit by Stephen Hill (as used by three.js), with the sRGB -> AP1 -> sRGB matrices.
fn rrtAndOdtFit(v: vec3<f32>) -> vec3<f32> {
    let a = v * (v + 0.0245786) - 0.000090537;
    let b = v * (0.983729 * v + 0.4329510) + 0.238081;
    return a / b;
}

fn acesFilmicToneMapping(input: vec3<f32>) -> vec3<f32> {
    // Column-major: these are the transposes of the row-major matrices in the reference.
    let acesInput = mat3x3<f32>(
        vec3<f32>(0.59719, 0.07600, 0.02840),
        vec3<f32>(0.35458, 0.90834, 0.13383),
        vec3<f32>(0.04823, 0.01566, 0.83777),
    );
    let acesOutput = mat3x3<f32>(
        vec3<f32>(1.60475, -0.10208, -0.00327),
        vec3<f32>(-0.53108, 1.10813, -0.07276),
        vec3<f32>(-0.07367, -0.00605, 1.07602),
    );
    // three.js pre-scales by 1 / 0.6 so exposure 1.0 matches its other operators.
    let color = rrtAndOdtFit(acesInput * (input / 0.6));
    return clamp(acesOutput * color, vec3<f32>(0.0), vec3<f32>(1.0));
}

// Khronos PBR Neutral tone mapping
// (https://github.com/KhronosGroup/ToneMapping/tree/main/PBR_Neutral).
// Leaves colors below the compression threshold practically unchanged, so base colors stay
// faithful to their LDraw definitions, and rolls highlights off smoothly instead of clipping.
// For HDR the highlights roll off towards `headroom` instead of 1; with headroom 1 this is
// the reference implementation.
fn pbrNeutralToneMapping(input: vec3<f32>, headroom: f32) -> vec3<f32> {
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

    let d = headroom - startCompression;
    let newPeak = headroom - d * d / (peak + d - startCompression);
    color *= newPeak / peak;

    let g = 1.0 - 1.0 / (desaturation * (peak - newPeak) + 1.0);
    return mix(color, vec3<f32>(newPeak), g);
}

fn toneMap(color: vec3<f32>) -> vec3<f32> {
    let exposed = max(color * uniforms.exposure, vec3<f32>(0.0));
    switch uniforms.toneMapper {
        case OPERATOR_REINHARD: { return reinhardToneMapping(exposed, uniforms.headroom); }
        case OPERATOR_ACES_FILMIC: {
            // ACES is a fixed curve; stretch it over the available headroom.
            return acesFilmicToneMapping(exposed / uniforms.headroom) * uniforms.headroom;
        }
        case OPERATOR_PBR_NEUTRAL: { return pbrNeutralToneMapping(exposed, uniforms.headroom); }
        default: { return exposed; }
    }
}

fn srgbToLinear(c: vec3<f32>) -> vec3<f32> {
    let low = c / 12.92;
    let high = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    return select(high, low, c <= vec3<f32>(0.04045));
}

fn linearToSrgb(c: vec3<f32>) -> vec3<f32> {
    let low = c * 12.92;
    let high = 1.055 * pow(c, vec3<f32>(1.0 / 2.4)) - 0.055;
    return select(high, low, c <= vec3<f32>(0.0031308));
}

@fragment
fn fs_tone_mapping(in: FullscreenVertexOutput) -> @location(0) vec4<f32> {
    var scene = loadInput(in.position);
    if (uniforms.decodeInput == 1u) {
        scene = decodeSceneColor(scene);
    }
    // The scene is cleared to transparent black and blended with OVER, so its color is
    // already weighted by coverage. The background bypasses tone mapping so its color is
    // reproduced exactly regardless of the operator.
    let mapped = toneMap(scene.rgb);
    let coverage = clamp(scene.a, 0.0, 1.0);
    let background = srgbToLinear(uniforms.background.rgb);
    let rgb = (mapped + background * (1.0 - coverage)) * uniforms.paperWhite;
    let alpha = coverage + uniforms.background.a * (1.0 - coverage);
    if (uniforms.encodeSrgb == 1u) {
        return vec4<f32>(linearToSrgb(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0))), alpha);
    }
    return vec4<f32>(rgb, alpha);
}
