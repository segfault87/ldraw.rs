// Scene color encoding, prepended to every fragment shader that writes to a SceneTarget.
//
// Scene targets store premultiplied linear color through a reversible tone map
// (c / (1 + max(c))). MSAA resolve and blending then average perceptually reasonable values,
// so anti-aliased edges against bright surfaces don't wash out once the tone mapper runs,
// and 8-bit fallback targets don't clip highlights. The post-processing pass decodes with
// decodeSceneColor() before any effect sees the image.

fn encodeSceneColor(color: vec4<f32>) -> vec4<f32> {
    let rgb = max(color.rgb, vec3<f32>(0.0));
    return vec4<f32>(rgb / (1.0 + max(rgb.r, max(rgb.g, rgb.b))), color.a);
}
