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
    @builtin(front_facing) frontFacing: bool,
    @location(0) viewPosition: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) color: vec4<f32>,
    // Finish id in bits 0-7 (see `finishOf`), LDraw LUMINANCE in bits 8-15.
    @location(3) @interpolate(flat) material: u32,
    @location(4) objectPosition: vec3<f32>,
    @location(5) @interpolate(flat) particleColor: vec4<f32>,
    @location(6) @interpolate(flat) particleParams: vec4<f32>,
}

struct ReflectedLight {
    directDiffuse: vec3<f32>,
    directSpecular: vec3<f32>,
    indirectDiffuse: vec3<f32>,
    indirectSpecular: vec3<f32>,
}

struct GeometricContext {
    position: vec3<f32>,
    normal: vec3<f32>,
    viewDir: vec3<f32>,
}

struct PhysicalMaterial {
    diffuseColor: vec3<f32>,
    roughness: f32,
    specularColor: vec3<f32>,
    specularF90: f32,
}

fn getAmbientLightIrradiance(in: vec3<f32>) -> vec3<f32> {
    return in;
}

fn inverseTransformDirection(dir: vec3<f32>, matrix: mat4x4<f32>) -> vec3<f32> {
    return normalize((vec4<f32>(dir, 0.0) * matrix).xyz);
}

// Transform LDraw's Y-negative coordinate to normalized Y-positive coordinate space
fn viewToEnvDirection(dir: vec3<f32>) -> vec3<f32> {
    let world = inverseTransformDirection(dir, projection.viewMatrix);
    return vec3<f32>(world.x, -world.y, -world.z);
}

const PI: f32 = 3.141592653589793;
const RECIPROCAL_PI: f32 = 0.3183098861837907;

const LOBE_SHARPNESS_A: f32 = 0.62368;
const LOBE_SHARPNESS_B: f32 = 3.36493;

const SH0: f32 = 1.72635;
const SH1: f32 = -0.45714;
const SH2: f32 = 0.08415;
const SH3: f32 = 0.04244;
const SH4: f32 = 0.01203;
const SH5: f32 = 0.05258;
const SH6: f32 = -0.10359;
const SH7: f32 = 0.02686;
const SH8: f32 = -0.15165;

fn lobeSharpness(roughness: f32) -> f32 {
    let r2 = roughness * roughness;
    return LOBE_SHARPNESS_A / (r2 * r2) + LOBE_SHARPNESS_B;
}

fn shBackground(d: vec3<f32>) -> f32 {
    return SH0 * 0.282095
        + 0.488603 * (SH1 * d.y + SH2 * d.z + SH3 * d.x)
        + 1.092548 * (SH4 * d.x * d.y + SH5 * d.y * d.z + SH7 * d.x * d.z)
        + SH6 * 0.315392 * (3.0 * d.z * d.z - 1.0)
        + SH8 * 0.546274 * (d.x * d.x - d.y * d.y);
}

// SG light (axis, sharpness, amplitude) convolved with a normalized SG lobe.
fn sgLight(d: vec3<f32>, axis: vec3<f32>, sharpness: f32, amplitude: f32, lobe: f32) -> f32 {
    let inv = 1.0 / (sharpness + lobe);
    return amplitude * lobe * inv * exp(sharpness * lobe * inv * (dot(d, axis) - 1.0));
}

// Prefiltered environment radiance in direction `d` (world space, unit length).
fn envRadiance(d: vec3<f32>, roughness: f32) -> vec3<f32> {
    let lobe = lobeSharpness(roughness);
    var radiance = shBackground(d);
    radiance += sgLight(d, vec3<f32>(-0.0260, 0.5098, 0.8599), 110.45, 52.4530, lobe);
    radiance += sgLight(d, vec3<f32>(0.7768, 0.6244, -0.0819), 94.42, 15.4478, lobe);
    radiance += sgLight(d, vec3<f32>(-0.7033, 0.6223, 0.3436), 254.42, 19.4090, lobe);
    radiance += sgLight(d, vec3<f32>(-0.6371, 0.7065, -0.3080), 261.96, 16.0220, lobe);
    radiance += sgLight(d, vec3<f32>(0.1438, 0.6683, -0.7299), 51.89, 4.4495, lobe);
    radiance += sgLight(d, vec3<f32>(0.0025, 0.9992, 0.0393), 30.89, 3.2824, lobe);
    return vec3<f32>(max(radiance, 0.0));
}

const envMapIntensity: f32 = 1.0;
const ambientLightColor: vec3<f32> = vec3<f32>(0.0, 0.0, 0.0);

fn getIBLIrradiance(normal: vec3<f32>) -> vec3<f32> {
    return PI * envRadiance(viewToEnvDirection(normal), 1.0) * envMapIntensity;
}

// Studio features for reflections of metallic surfaces. The room environment is too uniform
// for mirror-like finishes to read as metal, so their reflections additionally see
//  - a horizon: brighter above, darker below (zero on average),
//  - two tall softbox strips beside the front, which draw the vertical streaks that make
//    chrome cylinders look like chrome.
// Edges are blurred by the reflection lobe width. Only added to specular lookups, weighted
// by metalness, so plastic shading and all diffuse lighting are unchanged.
const HORIZON_CONTRAST: f32 = 0.35;
const STRIP_RADIANCE: f32 = 2.5;
const STRIP_AZIMUTH: f32 = 1.0;     // radians from the front (env +Z)
const STRIP_HALF_WIDTH: f32 = 0.18; // radians
const STRIP_HALF_HEIGHT: f32 = 0.7; // in d.y

fn studio(d: vec3<f32>, roughness: f32) -> f32 {
    let blur = 0.02 + 1.5 * roughness * roughness;
    let horizonTerm = HORIZON_CONTRAST * (2.0 * smoothstep(-blur, blur, d.y) - 1.0);

    let azimuth = abs(atan2(d.x, d.z));
    let across = abs(azimuth - STRIP_AZIMUTH);
    let stripBlur = blur * 2.0;
    let strip = (1.0 - smoothstep(STRIP_HALF_WIDTH - stripBlur, STRIP_HALF_WIDTH + stripBlur, across))
        * (1.0 - smoothstep(STRIP_HALF_HEIGHT - blur, STRIP_HALF_HEIGHT + blur, abs(d.y)));
    // Blurring spreads the strip's energy over a wider lobe.
    let spread = STRIP_HALF_WIDTH / (STRIP_HALF_WIDTH + stripBlur);
    return horizonTerm + STRIP_RADIANCE * spread * strip;
}

fn getIBLRadiance(viewDir: vec3<f32>, normal: vec3<f32>, roughness: f32, studioWeight: f32) -> vec3<f32> {
    var reflectVec: vec3<f32>;
    reflectVec = reflect(-viewDir, normal);
    reflectVec = normalize(mix(reflectVec, normal, roughness * roughness));
    let d = viewToEnvDirection(reflectVec);
    var radiance = envRadiance(d, roughness);
    if (studioWeight > 0.0) {
        radiance += vec3<f32>(studioWeight * studio(d, roughness));
    }
    return max(radiance, vec3<f32>(0.0)) * envMapIntensity;
}

fn F_Schlick(f0: vec3<f32>, f90: f32, dotVH: f32) -> vec3<f32> {
    let fresnel = exp2((-5.55473 * dotVH - 6.98316) * dotVH);
    return f0 * (1.0 - fresnel) + f90 * fresnel;
}

fn BRDF_Lambert(diffuseColor: vec3<f32>) -> vec3<f32> {
    return RECIPROCAL_PI * diffuseColor;
}

fn DFGApprox(normal: vec3<f32>, viewDir: vec3<f32>, roughness: f32) -> vec2<f32> {
    let dotNV = saturate(dot(normal, viewDir));
    let c0 = vec4<f32>(-1.0, -0.0275, -0.572, 0.022);
    let c1 = vec4<f32>(1.0, 0.0425, 1.04, -0.04);
    let r = roughness * c0 + c1;
    let a004 = min(r.x * r.x, exp2(-9.28 * dotNV)) * r.x + r.y;
    let fab = vec2<f32>(-1.04, 1.04) * a004 + r.zw;
    return fab;
}

fn computeMultiscattering(normal: vec3<f32>, viewDir: vec3<f32>, specularColor: vec3<f32>, specularF90: f32, roughness: f32, singleScatter: ptr<function, vec3<f32>>, multiScatter: ptr<function, vec3<f32>>) {
    let fab = DFGApprox(normal, viewDir, roughness);
    let FssEss = specularColor * fab.x + specularF90 * fab.y;
    let Ess = fab.x + fab.y;
    let Ems = 1.0 - Ess;
    let Favg = specularColor + (1.0 - specularColor) * 0.047619;
    let Fms = FssEss * Favg / (1.0 - Ems * Favg);
    *singleScatter += FssEss;
    *multiScatter += Fms * Ems;
}

fn EnvironmentBRDF(normal: vec3<f32>, viewDir: vec3<f32>, specularColor: vec3<f32>, specularF90: f32, roughness: f32) -> vec3<f32> {
    let fab = DFGApprox(normal, viewDir, roughness);
    return specularColor * fab.x + specularF90 * fab.y;
}

fn RE_IndirectDiffuse(irradiance: vec3<f32>, geometry: GeometricContext, material: PhysicalMaterial, reflectedLight: ptr<function, ReflectedLight>) {
    (*reflectedLight).indirectDiffuse += irradiance * BRDF_Lambert(material.diffuseColor);
}

fn RE_IndirectSpecular(radiance: vec3<f32>, irradiance: vec3<f32>, clearcoatRadiance: vec3<f32>, geometry: GeometricContext, material: PhysicalMaterial, reflectedLight: ptr<function, ReflectedLight>) {
    var singleScattering = vec3<f32>(0.0);
    var multiScattering = vec3<f32>(0.0);
    let cosineWeightedIrradiance = irradiance * RECIPROCAL_PI;
    computeMultiscattering(geometry.normal, geometry.viewDir, material.specularColor, material.specularF90, material.roughness, &singleScattering, &multiScattering);
    let diffuse = material.diffuseColor * (1.0 - (singleScattering + multiScattering));
    (*reflectedLight).indirectSpecular += radiance * singleScattering;
    (*reflectedLight).indirectSpecular += multiScattering * cosineWeightedIrradiance;
    (*reflectedLight).indirectDiffuse += diffuse * cosineWeightedIrradiance;
}

// Shading parameters per ShadingMaterial id (renderer/src/material.rs).
const MATERIAL_PLASTIC: u32 = 0u;
const MATERIAL_CHROME: u32 = 1u;
const MATERIAL_PEARLESCENT: u32 = 2u;
const MATERIAL_RUBBER: u32 = 3u;
const MATERIAL_MATTE_METALLIC: u32 = 4u;
const MATERIAL_METAL: u32 = 5u;

struct Surface {
    roughness: f32,
    metalness: f32,
    // Strength and roughness of a glossy dielectric layer on top (pearlescent paint).
    clearcoat: f32,
    clearcoatRoughness: f32,
}

fn finishOf(material: u32) -> u32 {
    return material & 0xffu;
}

// Light emitted by a luminant color (glow-in-the-dark, opal), in its own base color.
fn emissionOf(material: u32, baseColor: vec3<f32>) -> vec3<f32> {
    let luminance = f32((material >> 8u) & 0xffu) / 255.0;
    return baseColor * luminance * materialUniforms.luminanceScale;
}

fn surfaceFor(material: u32) -> Surface {
    switch finishOf(material) {
        // Mirror-like: the color tints the reflection, there is no diffuse term.
        case MATERIAL_CHROME: { return Surface(0.06, 1.0, 0.0, 0.0); }
        // Satin metallic flakes under a glossy clear coat: a soft colored sheen with sharp,
        // faint uncolored reflections on top.
        case MATERIAL_PEARLESCENT: { return Surface(0.4, 0.75, 1.0, 0.05); }
        case MATERIAL_RUBBER: { return Surface(0.8, 0.0, 0.0, 0.0); }
        case MATERIAL_MATTE_METALLIC: { return Surface(0.5, 0.9, 0.0, 0.0); }
        case MATERIAL_METAL: { return Surface(0.2, 1.0, 0.0, 0.0); }
        default: {
            return Surface(materialUniforms.roughness, materialUniforms.metalness, 0.0, 0.0);
        }
    }
}

fn applyGeometryRoughness(roughness: f32, geometryRoughness: f32) -> f32 {
    return min(max(roughness, 0.0525) + geometryRoughness, 1.0);
}

// Geometric roughness from how quickly the normal changes across a pixel, used to widen the
// reflection lobe (specular anti-aliasing). Must be called in uniform control flow.
fn geometryRoughnessOf(normal: vec3<f32>) -> f32 {
    let dxy = max(abs(dpdx(normal)), abs(dpdy(normal)));
    return max(max(dxy.x, dxy.y), dxy.z);
}

fn viewDirectionOf(in: VertexOutput) -> vec3<f32> {
    return select(normalize(in.viewPosition), vec3<f32>(0.0, 0.0, 1.0), projection.isOrthographic == 1);
}

// Outgoing linear radiance of a surface with the given (linear) base color and parameters,
// lit by the environment. `normal` and `viewDir` are in view space.
fn shadeSurface(baseColor: vec3<f32>, surface: Surface, normal: vec3<f32>, viewDir: vec3<f32>, geometryRoughness: f32) -> vec3<f32> {
    var reflectedLight = ReflectedLight(vec3<f32>(0.0), vec3<f32>(0.0), vec3<f32>(0.0), vec3<f32>(0.0));

    var material: PhysicalMaterial;
    material.diffuseColor = baseColor * (1.0 - surface.metalness);
    material.roughness = applyGeometryRoughness(surface.roughness, geometryRoughness);
    material.specularColor = mix(vec3<f32>(0.04), baseColor, surface.metalness);
    material.specularF90 = 1.0;

    var geometry: GeometricContext;
    geometry.position = vec3<f32>(0.0);
    geometry.normal = normal;
    geometry.viewDir = viewDir;
    let irradiance = getAmbientLightIrradiance(ambientLightColor);
    let iblIrradiance = getIBLIrradiance(geometry.normal);
    let radiance = getIBLRadiance(geometry.viewDir, geometry.normal, material.roughness, surface.metalness);
    let clearcoatRadiance = vec3<f32>(0.0);
    RE_IndirectDiffuse(irradiance, geometry, material, &reflectedLight);
    RE_IndirectSpecular(radiance, iblIrradiance, clearcoatRadiance, geometry, material, &reflectedLight);
    let totalDiffuse = reflectedLight.directDiffuse + reflectedLight.indirectDiffuse;
    let totalSpecular = reflectedLight.directSpecular + reflectedLight.indirectSpecular;
    var outgoingLight = totalDiffuse + totalSpecular + materialUniforms.emissive;

    if (surface.clearcoat > 0.0) {
        let ccRoughness = applyGeometryRoughness(surface.clearcoatRoughness, geometryRoughness);
        let ccRadiance = getIBLRadiance(geometry.viewDir, geometry.normal, ccRoughness, 1.0);
        let ccSpecular = ccRadiance * EnvironmentBRDF(geometry.normal, geometry.viewDir, vec3<f32>(0.04), 1.0, ccRoughness);
        let dotNV = saturate(dot(geometry.normal, geometry.viewDir));
        let fcc = F_Schlick(vec3<f32>(0.04), 1.0, dotNV);
        outgoingLight = outgoingLight * (1.0 - surface.clearcoat * fcc) + ccSpecular * surface.clearcoat;
    }
    return outgoingLight;
}

@fragment
fn fs(in: VertexOutput) -> @location(0) vec4<f32> {
    let diffuseColor = vec4<f32>(materialUniforms.diffuse, 1.0) * in.color;
    let normal = normalize(in.normal);
    let geometryRoughness = geometryRoughnessOf(normal);
    let outgoingLight = shadeSurface(diffuseColor.rgb, surfaceFor(in.material), normal, viewDirectionOf(in), geometryRoughness)
        + emissionOf(in.material, diffuseColor.rgb);

    // Linear HDR radiance, premultiplied to match the OVER blend state; tone mapping is
    // applied by the post-processing pass.
    return encodeSceneColor(vec4<f32>(outgoingLight * diffuseColor.a, diffuseColor.a));
}
