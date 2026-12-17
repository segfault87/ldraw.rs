// Mesh shading of the low-spec rendering mode (RenderingMode::LowSpec).
//
// Blinn-Phong with fixed lights instead of image-based PBR: a hemisphere ambient term, a key
// and a fill light, and for metallic finishes a two-tone horizon reflection. Everything is a
// handful of ALU operations with no texture reads or loops. Glitter and speckle are shaded as
// plastic. Lights are fixed in model space, like the environment of the standard mode.

struct ProjectionData {
    modelMatrix: mat4x4<f32>,
    projectionMatrix: mat4x4<f32>,
    viewMatrix: mat4x4<f32>,
    normalMatrix: mat3x3<f32>,
    isOrthographic: i32,
}

struct MaterialUniforms {
    diffuse: vec3<f32>,
    emissive: vec3<f32>,
    roughness: f32,
    metalness: f32,
    luminanceScale: f32,
}

@group(0) @binding(0)
var<uniform> projection: ProjectionData;

@group(1) @binding(0)
var<uniform> materialUniforms: MaterialUniforms;

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) viewPosition: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) color: vec4<f32>,
    // Finish id in bits 0-7, LDraw LUMINANCE in bits 8-15 (renderer/src/material.rs).
    @location(3) @interpolate(flat) material: u32,
}

const MATERIAL_CHROME: u32 = 1u;
const MATERIAL_PEARLESCENT: u32 = 2u;
const MATERIAL_RUBBER: u32 = 3u;
const MATERIAL_MATTE_METALLIC: u32 = 4u;
const MATERIAL_METAL: u32 = 5u;

// Directions towards the lights in LDraw model space (-Y is up), normalized.
const UP: vec3<f32> = vec3<f32>(0.0, -1.0, 0.0);
// Above, in front (-Z) and slightly left of the model.
const KEY_DIRECTION: vec3<f32> = vec3<f32>(-0.254, -0.847, -0.466);
// Low from the right-hand side, softening the faces the key light misses.
const FILL_DIRECTION: vec3<f32> = vec3<f32>(0.596, -0.298, 0.745);

const KEY_INTENSITY: f32 = 0.75;
const FILL_INTENSITY: f32 = 0.2;
const SKY: f32 = 0.45;
const GROUND: f32 = 0.2;

struct Finish {
    // Weight of the diffuse (Lambert) term.
    diffuse: f32,
    // 0 = white (dielectric) highlights and reflections, 1 = tinted by the base color (metal).
    metallic: f32,
    specular: f32,
    shininess: f32,
    // Strength of the horizon reflection.
    reflection: f32,
}

fn finishFor(material: u32) -> Finish {
    switch material & 0xffu {
        case MATERIAL_CHROME: { return Finish(0.1, 1.0, 1.0, 200.0, 1.0); }
        case MATERIAL_METAL: { return Finish(0.25, 1.0, 0.9, 80.0, 0.7); }
        case MATERIAL_MATTE_METALLIC: { return Finish(0.5, 1.0, 0.5, 20.0, 0.3); }
        case MATERIAL_PEARLESCENT: { return Finish(0.75, 0.5, 0.6, 40.0, 0.35); }
        case MATERIAL_RUBBER: { return Finish(1.0, 0.0, 0.05, 10.0, 0.0); }
        // Plastic; glitter and speckle fall back to it.
        default: { return Finish(1.0, 0.0, 0.5, 60.0, 0.15); }
    }
}

@fragment
fn fs_lowspec(in: VertexOutput, @builtin(front_facing) frontFacing: bool) -> @location(0) vec4<f32> {
    let base = materialUniforms.diffuse * in.color.rgb;
    let alpha = in.color.a;
    let finish = finishFor(in.material);

    let normal = normalize(in.normal);
    let viewDir = select(normalize(in.viewPosition), vec3<f32>(0.0, 0.0, 1.0), projection.isOrthographic == 1);
    let up = projection.normalMatrix * UP;
    let key = projection.normalMatrix * KEY_DIRECTION;
    let fill = projection.normalMatrix * FILL_DIRECTION;

    let hemisphere = mix(GROUND, SKY, dot(normal, up) * 0.5 + 0.5);
    let keyDiffuse = max(dot(normal, key), 0.0);
    let lighting = hemisphere + KEY_INTENSITY * keyDiffuse + FILL_INTENSITY * max(dot(normal, fill), 0.0);
    let diffuse = base * finish.diffuse * lighting;

    let tint = mix(vec3<f32>(1.0), base, finish.metallic);
    let halfway = normalize(key + viewDir);
    let highlight = pow(max(dot(normal, halfway), 0.0), finish.shininess) * select(0.0, 1.0, keyDiffuse > 0.0);
    let specular = tint * (finish.specular * KEY_INTENSITY * highlight);

    // Two-tone horizon seen in the reflection; Schlick-style rim for dielectrics.
    let reflected = reflect(-viewDir, normal);
    let horizon = mix(0.15, 1.2, smoothstep(-0.15, 0.35, dot(reflected, up)));
    let facing = 1.0 - max(dot(normal, viewDir), 0.0);
    let facing2 = facing * facing;
    let fresnel = mix(0.04 + 0.96 * facing2 * facing2 * facing, 1.0, finish.metallic);
    let reflection = tint * (horizon * finish.reflection * fresnel);

    let luminance = f32((in.material >> 8u) & 0xffu) / 255.0;
    let emission = base * luminance * materialUniforms.luminanceScale;

    let color = diffuse + specular + reflection + emission;
    return encodeSceneColor(vec4<f32>(color * alpha, alpha));
}
