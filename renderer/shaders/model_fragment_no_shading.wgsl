struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) viewPosition: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) color: vec4<f32>,
}

@fragment
fn fs(in: VertexOutput) -> @location(0) vec4<f32> {
    // Premultiplied alpha, as the post-processing pass treats alpha as coverage.
    return encodeSceneColor(vec4<f32>(in.color.rgb * in.color.a, in.color.a));
}
