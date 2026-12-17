struct VertexOutput {
    @location(0) color: vec4<f32>,
    @location(1) discardFlag: f32,
}

@fragment
fn fs(in: VertexOutput) -> @location(0) vec4<f32> {
    if (in.discardFlag >= 0.5) {
        discard;
    }

    // Premultiplied alpha, as the post-processing pass treats alpha as coverage.
    return encodeSceneColor(vec4<f32>(in.color.rgb * in.color.a, in.color.a));
}
