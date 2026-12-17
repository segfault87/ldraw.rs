struct FullscreenVertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@group(0) @binding(0) var inputTexture: texture_2d<f32>;
@group(0) @binding(1) var inputSampler: sampler;

@vertex
fn vs_fullscreen(@builtin(vertex_index) index: u32) -> FullscreenVertexOutput {
    let uv = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    var out: FullscreenVertexOutput;
    out.position = vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    out.uv = uv;
    return out;
}

// Inverse of encodeSceneColor() (shaders/scene_color.wgsl): SceneTarget contents -> linear
// premultiplied color. PostProcessor decodes before running effects, so effects only need
// this when reading a scene target directly.
//
// Translucent layers are blended in encoded space, so a stack of bright layers can reach an
// encoded peak of 1 or more, which has no inverse. Decoding is capped at 64x the encoded
// value (linear 63) so such pixels stay bright without exploding (e.g. into a huge bloom).
const SCENE_DECODE_MAX_SCALE: f32 = 64.0;

fn decodeSceneColor(color: vec4<f32>) -> vec4<f32> {
    let peak = max(color.r, max(color.g, color.b));
    return vec4<f32>(color.rgb / max(1.0 - peak, 1.0 / SCENE_DECODE_MAX_SCALE), color.a);
}

@fragment
fn fs_decode_scene(in: FullscreenVertexOutput) -> @location(0) vec4<f32> {
    return decodeSceneColor(loadInput(in.position));
}

// Exact texel fetch for passes whose input and output have the same size.
fn loadInput(position: vec4<f32>) -> vec4<f32> {
    return textureLoad(inputTexture, vec2<i32>(position.xy), 0);
}
