struct ProjectionData {
    modelMatrix: mat4x4<f32>,
    projectionMatrix: mat4x4<f32>,
    viewMatrix: mat4x4<f32>,
    normalMatrix: mat3x3<f32>,
    isOrthographic: i32,
}

@group(0) @binding(0)
var<uniform> projection: ProjectionData;

struct VertexInput {
    @location(0) position: vec3<f32>,
    @location(1) normal: vec4<f32>,
    @location(2) color: vec4<f32>,
}

struct InstanceInput {
    @location(10) modelMatrix0: vec4<f32>,
    @location(11) modelMatrix1: vec4<f32>,
    @location(12) modelMatrix2: vec4<f32>,
    @location(13) modelMatrix3: vec4<f32>,
    @location(14) instanceColor: vec4<f32>,
    @location(15) instanceEdgeColor: vec4<f32>,
    @location(7) instanceMaterialColor: vec4<f32>,
    @location(8) instanceMaterialParams: vec4<f32>,
    @location(9) instanceMaterial: u32,
}

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) viewPosition: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) color: vec4<f32>,
    // ShadingMaterial id (renderer/src/material.rs).
    @location(3) @interpolate(flat) material: u32,
    // Part-local position and particle parameters for glitter/speckle.
    @location(4) objectPosition: vec3<f32>,
    @location(5) @interpolate(flat) particleColor: vec4<f32>,
    @location(6) @interpolate(flat) particleParams: vec4<f32>,
}

// LDraw colors are sRGB-encoded; lighting and blending happen in linear space and the
// sRGB render target encodes the result.
fn srgbToLinear(c: vec3<f32>) -> vec3<f32> {
    let low = c / 12.92;
    let high = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    return select(high, low, c <= vec3<f32>(0.04045));
}

fn transformVertex(
    vertex: VertexInput,
    instance: InstanceInput,
) -> VertexOutput {
    var out: VertexOutput;

    let instanceModelMatrix = mat4x4<f32>(
        instance.modelMatrix0,
        instance.modelMatrix1,
        instance.modelMatrix2,
        instance.modelMatrix3,
    );

    let instanceNormalMatrix = mat3x3<f32>(
        instanceModelMatrix[0].xyz,
        instanceModelMatrix[1].xyz,
        instanceModelMatrix[2].xyz,
    );
    var transformedNormal = vertex.normal.xyz;
    transformedNormal /= vec3<f32>(
        dot(instanceNormalMatrix[0], instanceNormalMatrix[0]),
        dot(instanceNormalMatrix[1], instanceNormalMatrix[1]),
        dot(instanceNormalMatrix[2], instanceNormalMatrix[2])
    );
    transformedNormal = instanceNormalMatrix * transformedNormal;

    var mvPosition = vec4<f32>(vertex.position, 1.0);
    mvPosition = projection.viewMatrix * projection.modelMatrix * instanceModelMatrix * mvPosition;

    // Alpha 0 marks a placeholder: red 0 = instance color, red 1 = instance edge color.
    // Baked colors carry their material in the normal's w component as
    // `finish | luminance << 3`; it is passed on as `finish | luminance << 8` like instances.
    if (vertex.color.a > 0.0) {
        out.color = vertex.color;
        let baked = u32(round(vertex.normal.w * 32767.0));
        out.material = (baked & 7u) | ((baked >> 3u) << 8u);
    } else if (vertex.color.r > 0.5) {
        out.color = instance.instanceEdgeColor;
        out.material = instance.instanceMaterial;
    } else {
        out.color = instance.instanceColor;
        out.material = instance.instanceMaterial;
    }
    out.color = vec4<f32>(srgbToLinear(out.color.rgb), out.color.a);
    out.normal = normalize(projection.normalMatrix * transformedNormal);
    out.viewPosition = -mvPosition.xyz;
    out.objectPosition = vertex.position;
    out.particleColor = vec4<f32>(srgbToLinear(instance.instanceMaterialColor.rgb), instance.instanceMaterialColor.a);
    out.particleParams = instance.instanceMaterialParams;
    out.position = projection.projectionMatrix * mvPosition;

    return out;
}

@vertex
fn vs(vertex: VertexInput, instance: InstanceInput) -> VertexOutput {
    return transformVertex(vertex, instance);
}

// Varyings of the low-spec pipeline (model_fragment_lowspec.wgsl): no particle inputs.
struct LowSpecVertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) viewPosition: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) color: vec4<f32>,
    @location(3) @interpolate(flat) material: u32,
}

@vertex
fn vs_lowspec(vertex: VertexInput, instance: InstanceInput) -> LowSpecVertexOutput {
    let full = transformVertex(vertex, instance);
    return LowSpecVertexOutput(full.position, full.viewPosition, full.normal, full.color, full.material);
}
