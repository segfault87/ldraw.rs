// Glitter and speckle: procedural particles on top of the regular surface shading.
// Appended to scene_color.wgsl + model_fragment_pbr.wgsl, whose functions it reuses.
//
// Particles are spheres scattered on a jittered 3D grid in part-local space (so they stick to
// the part) and seen where the surface cuts through them. Each cell holds at most one sphere,
// fully inside the cell, so a fragment only has to test its own cell. The probability of a
// cell being occupied is chosen so the covered *area* fraction equals FRACTION: a plane
// through randomly placed spheres covers the same fraction of its area as the spheres fill
// of the volume.
//
// particleColor: linear particle color, vfraction
// particleParams: fraction, min radius, max radius (LDraw units), unused

const MATERIAL_GLITTER: u32 = 6u;

// PCG3D hash (Jarzynski & Olano, "Hash Functions for GPU Rendering").
fn pcg3d(input: vec3<u32>) -> vec3<u32> {
    var v = input * 1664525u + 1013904223u;
    v.x += v.y * v.z;
    v.y += v.z * v.x;
    v.z += v.x * v.y;
    v ^= v >> vec3<u32>(16u);
    v.x += v.y * v.z;
    v.y += v.z * v.x;
    v.z += v.x * v.y;
    return v;
}

fn random3(cell: vec3<i32>, seed: u32) -> vec3<f32> {
    let h = pcg3d(bitcast<vec3<u32>>(cell) + vec3<u32>(seed * 0x9E3779B9u));
    return vec3<f32>(h >> vec3<u32>(8u)) * (1.0 / 16777216.0);
}

struct Particle {
    // Fraction of the pixel covered by a particle (anti-aliased).
    coverage: f32,
    // Per-particle randomness, e.g. for tilting flakes; 0.5 where particles are unresolved.
    jitter: vec3<f32>,
}

// Particles per cell. More than one keeps dense, small particles from lining up on the grid.
const PARTICLES_PER_CELL: u32 = 3u;

// `footprint`: size of a pixel in part-local units.
fn particleLayer(p: vec3<f32>, footprint: f32, fraction: f32, minRadius: f32, maxRadius: f32, seed: u32) -> Particle {
    var result = Particle(0.0, vec3<f32>(0.5));
    if (fraction <= 0.0) {
        return result;
    }

    let rMax = max(maxRadius, 1e-3);
    let rMin = clamp(minRadius, 1e-3, rMax);
    // Mean sphere volume for radii uniform in [rMin, rMax]: E[r^3] = (b^4 - a^4) / (4 (b - a)).
    var meanCube = rMax * rMax * rMax;
    if (rMax - rMin > 1e-4) {
        meanCube = (pow(rMax, 4.0) - pow(rMin, 4.0)) / (4.0 * (rMax - rMin));
    }
    let meanVolume = 4.18879 * meanCube;
    let n = f32(PARTICLES_PER_CELL);
    let cell = max(3.0 * rMax, pow(n * meanVolume / fraction, 1.0 / 3.0));
    let occupancy = min(fraction * cell * cell * cell / (n * meanVolume), 1.0);

    let cellId = vec3<i32>(floor(p / cell));
    var exact = 0.0;
    var jitter = vec3<f32>(0.5);
    for (var i = 0u; i < PARTICLES_PER_CELL; i++) {
        let s = seed + i * 3u;
        let h0 = random3(cellId, s);
        if (h0.x >= occupancy) {
            continue;
        }
        let h1 = random3(cellId, s + 1u);
        let radius = mix(rMin, rMax, h0.y);
        let center = (vec3<f32>(cellId) + 0.5) * cell + (h1 - 0.5) * (cell - 2.0 * radius);
        let distance = length(p - center);
        let edge = 1.0 - smoothstep(radius - 0.5 * footprint, radius + 0.5 * footprint, distance);
        if (edge > exact) {
            exact = edge;
            jitter = random3(cellId, s + 2u);
        }
    }

    // Particles much smaller than a pixel would flicker; fade them to their average coverage
    // and an untilted orientation.
    let resolved = smoothstep(0.5, 2.0, 2.0 * rMax / max(footprint, 1e-6));
    result.coverage = mix(fraction, exact, resolved);
    result.jitter = mix(vec3<f32>(0.5), jitter, resolved);
    return result;
}

@fragment
fn fs_particles(in: VertexOutput) -> @location(0) vec4<f32> {
    let baseColor = vec4<f32>(materialUniforms.diffuse, 1.0) * in.color;
    let normal = normalize(in.normal);
    let viewDir = viewDirectionOf(in);
    let geometryRoughness = geometryRoughnessOf(normal);
    let footprint = length(fwidth(in.objectPosition));

    let isGlitter = finishOf(in.material) == MATERIAL_GLITTER;
    let fraction = in.particleParams.x;
    let vfraction = in.particleColor.a;

    // Surface particles, plus for glitter a dimmer layer of particles inside the volume.
    let surfaceLayer = particleLayer(in.objectPosition, footprint, fraction, in.particleParams.y, in.particleParams.z, 0u);
    let volumeLayer = particleLayer(in.objectPosition, footprint, select(0.0, vfraction, isGlitter), in.particleParams.y, in.particleParams.z, 7u);
    var coverage = surfaceLayer.coverage;
    var jitter = surfaceLayer.jitter;
    if (0.6 * volumeLayer.coverage > coverage) {
        coverage = 0.6 * volumeLayer.coverage;
        jitter = volumeLayer.jitter;
    }

    // Glitter flakes are mirror-like and randomly tilted, so each catches the light
    // differently and sparkles; speckles are smaller, satin metallic grains.
    let tilt = select(0.25, 0.5, isGlitter);
    let flakeNormal = normalize(normal + (jitter - 0.5) * 2.0 * tilt);
    var flakeSurface = Surface(0.45, 0.8, 0.0, 0.0);
    if (isGlitter) {
        flakeSurface = Surface(0.2, 1.0, 0.0, 0.0);
    }

    let base = shadeSurface(baseColor.rgb, surfaceFor(0u), normal, viewDir, geometryRoughness);
    let flake = shadeSurface(in.particleColor.rgb, flakeSurface, flakeNormal, viewDir, geometryRoughness);

    // Glitter flakes sit in the plastic: ones not angled toward a light show as faint dots of
    // their own color, the others sparkle. Speckles are pigment and keep their own color.
    var flakeColor = flake;
    var flakeAlpha = 1.0;
    if (isGlitter) {
        let tint = shadeSurface(in.particleColor.rgb, surfaceFor(0u), normal, viewDir, geometryRoughness);
        flakeColor = max(flake, mix(base * baseColor.a, tint, 0.6));
        flakeAlpha = mix(baseColor.a, 1.0, 0.6);
    }
    let alpha = mix(baseColor.a, flakeAlpha, coverage);
    // Luminant plastic (opal) glows through between the particles.
    let emission = emissionOf(in.material, baseColor.rgb) * baseColor.a * (1.0 - coverage);
    let color = base * baseColor.a * (1.0 - coverage) + flakeColor * coverage + emission;
    return encodeSceneColor(vec4<f32>(color, alpha));
}
