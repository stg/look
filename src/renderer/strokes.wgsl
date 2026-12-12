// SPDX-License-Identifier: MIT OR Apache-2.0
struct CameraLighting {
    view_projection: mat4x4<f32>,
};
struct Params {
    inverse_view_projection: mat4x4<f32>,
    camera: vec4<f32>,
    viewport: vec4<f32>,
    effect: vec4<f32>,
    background: vec4<f32>,
};
struct Edge {
    a: vec4<f32>,
    b: vec4<f32>,
    side_a: vec4<f32>,
    side_b: vec4<f32>,
    faces: vec4<u32>,
};

@group(0) @binding(0) var<uniform> globals: CameraLighting;
@group(1) @binding(0) var<storage, read> edges: array<Edge>;
@group(1) @binding(1) var<uniform> params: Params;
@group(1) @binding(2) var owners: COLOUR_TYPE;
@group(1) @binding(3) var depth: DEPTH_TYPE;

const SAMPLE_POSITIONS = array<vec2<f32>, 4>(
    vec2(0.375, 0.125), vec2(0.875, 0.375), vec2(0.125, 0.625), vec2(0.625, 0.875));

fn sample_offset(index: i32) -> vec2<f32> {
    return select(vec2(0.5), SAMPLE_POSITIONS[index], SAMPLE_COUNT > 1);
}


struct Input {
    @location(2) model_0: vec4<f32>,
    @location(3) model_1: vec4<f32>,
    @location(4) model_2: vec4<f32>,
    @location(5) model_3: vec4<f32>,
    @builtin(vertex_index) vertex: u32,
    @builtin(instance_index) instance: u32,
};
struct Output {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) a: vec3<f32>,
    @location(1) @interpolate(flat) b: vec3<f32>,
    @location(2) @interpolate(flat) gradients: vec4<f32>,
    @location(3) @interpolate(flat) faces: vec2<u32>,
    @location(4) @interpolate(flat) weights: vec2<f32>,
    @location(5) @interpolate(flat) outside: vec2<f32>,
    @location(6) SAMPLE_INTERPOLATION point: vec2<f32>,
    @location(7) @interpolate(flat) grazing_boundary: u32,
};

fn to_screen(clip: vec4<f32>) -> vec3<f32> {
    let ndc = clip.xyz / clip.w;
    return vec3((ndc.xy * vec2(0.5, -0.5) + 0.5) * params.viewport.zw, ndc.z);
}
fn cross_2d(a: vec2<f32>, b: vec2<f32>) -> f32 {
    return a.x * b.y - a.y * b.x;
}
fn front_facing(area: f32, winding: f32, ab: vec2<f32>, ac: vec2<f32>) -> bool {
    // Dividing the signed area by the longest side gives the triangle's
    // smallest projected altitude. Edge-on faces have no stable winding.
    let longest_side = max(length(ab), max(length(ac), length(ac - ab)));
    return area * winding < -longest_side / 1024.0;
}
fn depth_gradient(ab: vec3<f32>, ac: vec3<f32>, det: f32) -> vec2<f32> {
    if abs(det) < 0.00001 { return vec2(0.0); }
    return vec2(ac.y * ab.z - ab.y * ac.z, ab.x * ac.z - ac.x * ab.z) / det;
}

@vertex fn vertex_main(input: Input) -> Output {
    let edge = edges[input.vertex / 6u];
    let model = mat4x4<f32>(input.model_0,input.model_1,input.model_2,input.model_3);
    let matrix = globals.view_projection * model;
    let a_clip = matrix * vec4(edge.a.xyz, 1.0);
    let b_clip = matrix * vec4(edge.b.xyz, 1.0);
    let a = to_screen(a_clip);
    let b = to_screen(b_clip);
    let ab = b - a;
    let ac = to_screen(matrix * vec4(edge.side_a.xyz, 1.0)) - a;
    var ad = vec3(0.0);
    if edge.faces.y != 0u {
        ad = to_screen(matrix * vec4(edge.side_b.xyz, 1.0)) - a;
    }
    let det_a = cross_2d(ab.xy, ac.xy);
    let det_b = cross_2d(ab.xy, ad.xy);
    let front_a = front_facing(det_a, edge.side_a.w, ab.xy, ac.xy);
    let front_b = front_facing(det_b, edge.side_b.w, ab.xy, ad.xy);
    let silhouette = front_a != front_b;
    let crease = vec2(edge.a.w, edge.b.w);
    // A grazing exterior can fall between tessellated faces that both
    // project as front-facing. Keep those candidates for a coverage check.
    var grazing_boundary = false;
    if front_a && front_b && max(crease.x, crease.y) <= 0.0 {
        let z_scale = length(params.inverse_view_projection[2].xyz) * params.viewport.z /
            (2.0 * length(params.inverse_view_projection[0].xyz));
        let metric = vec3(1.0, 1.0, z_scale);
        let normal_a = normalize(cross(ab * metric, ac * metric));
        let normal_b = normalize(cross(ab * metric, ad * metric));
        grazing_boundary = min(abs(normal_a.z), abs(normal_b.z)) < 0.1;
    }
    let weights = select(crease, vec2(1.0), silhouette || grazing_boundary);
    var out: Output;
    out.a = a;
    out.b = b;
    out.gradients = vec4(depth_gradient(ab, ac, det_a), depth_gradient(ab, ad, det_b));
    let instance = input.instance << 20u;
    out.faces = vec2(instance | edge.faces.x, select(0u, instance | edge.faces.y, edge.faces.y != 0u));
    out.weights = weights;
    out.grazing_boundary = u32(grazing_boundary);
    out.outside = vec2(0.0);
    if (!front_a && !front_b) || max(weights.x, weights.y) <= 0.0 || dot(ab.xy, ab.xy) < 1e-8 ||
        min(a_clip.w, b_clip.w) <= 0.0 || min(a.z,b.z) > 1.0 || max(a.z,b.z) < 0.0 {
        out.position = vec4(2.0, 2.0, 0.0, 1.0);
        out.point = vec2(0.0);
        return out;
    }
    let along = normalize(ab.xy);
    let across = vec2(-along.y, along.x);
    if edge.faces.y == 0u {
        out.outside = select(across, -across, det_a > 0.0);
    }
    let coordinates = array<vec2<f32>,6>(
        vec2(-1,-1), vec2(1,-1), vec2(1,1),
        vec2(-1,-1), vec2(1,1), vec2(-1,1));
    let corner = coordinates[input.vertex % 6u];
    let extend = params.effect.w * 0.5 + 0.5;
    let pixel = select(a.xy, b.xy, corner.x > 0.0) + (along * corner.x + across * corner.y) * extend;
    out.position = vec4((pixel / params.viewport.zw - 0.5) * vec2(2.0, -2.0), 0.5, 1.0);
    out.point = pixel;
    return out;
}

fn bounded_pixel(p: vec2<i32>) -> vec2<i32> {
    return clamp(p, vec2(0), vec2<i32>(params.viewport.zw) - 1);
}
fn owner_at(pixel: vec2<i32>, sample_index: i32) -> u32 {
    let bytes = vec4<u32>(round(textureLoad(owners, pixel, sample_index) * 255.0));
    return bytes.x | (bytes.y << 8u) | (bytes.z << 16u) | (bytes.w << 24u);
}
fn ours(id: u32, faces: vec2<u32>) -> bool {
    return id != 0u && (id == faces.x || id == faces.y);
}

fn visible_near_center(input: Output, center: vec2<f32>, center_depth: f32) -> bool {
    // At an occlusion stop, validate the centerline near the same longitudinal
    // position before allowing the wider stroke to extend away from it.
    let base = vec2<i32>(floor(center - 0.5));
    let delta = input.b.xy - input.a.xy;
    for (var y = 0; y <= 1; y++) {
        for (var x = 0; x <= 1; x++) {
            let at = bounded_pixel(base + vec2(x,y));
            for (var s = 0; s < SAMPLE_COUNT; s++) {
                let p = vec2<f32>(at) + sample_offset(s);
                let offset = p - center;
                if dot(offset, offset) > 0.52 { continue; }
                let z = textureLoad(depth, at, s);
                let along_depth = center_depth + (input.b.z - input.a.z) * dot(offset, delta) / dot(delta, delta);
                if z > along_depth + 0.000006 { return true; }
                let id = owner_at(at,s);
                if ours(id, input.faces) {
                    let grad = select(input.gradients.zw, input.gradients.xy, id == input.faces.x);
                    let expected = center_depth + dot(grad, offset);
                    if z >= expected - 0.000012 { return true; }
                }
            }
        }
    }
    return false;
}

// Verify a subpixel transition from the candidate's visible surface to the
// background. Probe both sides because triangle ordering is arbitrary.
fn bounds_background(input: Output, center: vec2<f32>, across: vec2<f32>) -> bool {
    let base = vec2<i32>(floor(center - 0.5));
    var inside_min = 100.0;
    var inside_max = -100.0;
    var outside_min = 100.0;
    var outside_max = -100.0;
    var found_owner = false;
    for (var y = 0; y <= 1; y++) {
        for (var x = 0; x <= 1; x++) {
            let pixel = bounded_pixel(base + vec2(x,y));
            for (var sample = 0; sample < SAMPLE_COUNT; sample++) {
                let offset = vec2<f32>(pixel) + sample_offset(sample) - center;
                if dot(offset, offset) > 0.81 { continue; }
                let distance = dot(offset, across);
                if textureLoad(depth, pixel, sample) >= 1.0 {
                    outside_min = min(outside_min, distance);
                    outside_max = max(outside_max, distance);
                } else {
                    inside_min = min(inside_min, distance);
                    inside_max = max(inside_max, distance);
                    found_owner = found_owner || ours(owner_at(pixel, sample), input.faces);
                }
            }
        }
    }

    let forward = inside_max > -0.75 && outside_min < 0.75 &&
        inside_max <= outside_min + 0.12 && abs((inside_max + outside_min) * 0.5) <= 0.5;
    let reverse = outside_max > -0.75 && inside_min < 0.75 &&
        outside_max <= inside_min + 0.12 && abs((outside_max + inside_min) * 0.5) <= 0.5;
    return found_owner && (forward || reverse);
}

@fragment fn fragment_main(input: Output SAMPLE_PARAMETER) -> @location(0) vec4<f32> {
    let sample = SAMPLE_INDEX;
    let delta = input.b - input.a;
    let t = clamp(dot(input.point - input.a.xy, delta.xy) / dot(delta.xy,delta.xy), 0.0, 1.0);
    let center = input.a + t * delta;
    let distance = length(input.point - center.xy);
    let radius = params.effect.w * 0.5;
    // A compact analytic filter per visibility sample. Wide strokes saturate
    // in the center while subpixel strokes retain continuous coverage.
    let coverage = clamp((radius + 0.25 - distance) * 2.0, 0.0, 1.0);
    if coverage <= 0.0 { discard; }

    let pixel = bounded_pixel(vec2<i32>(input.position.xy));
    let z = textureLoad(depth, pixel, i32(sample));
    let id = owner_at(pixel,i32(sample));
    let local_grad = select(input.gradients.zw, input.gradients.xy, id == input.faces.x);
    let expected = center.z + dot(local_grad, input.point - center.xy);
    let local_owner = ours(id, input.faces);
    // An unrelated coplanar fill already owns this sample. Only let the
    // stroke extend across that surface when the edge is closer.
    if !local_owner && z <= center.z + 0.000006 { discard; }
    // A tangent triangle's depth plane is poorly conditioned several pixels
    // inward on a curved face. In that case establish visibility at the edge,
    // where it is meaningful, rather than clipping the inside of its stroke.
    if (!local_owner || z < expected - 0.00002) && !visible_near_center(input, center.xy, center.z) { discard; }

    if !local_owner && z < 1.0 {
        // A projected fold that has the same unrelated visible surface on
        // both sides is embedded in that surface. Leave a real depth break
        // intact, including a contour over another part.
        let across = normalize(vec2(-delta.y, delta.x));
        let a_pixel = bounded_pixel(vec2<i32>(floor(center.xy + across * 1.25)));
        let b_pixel = bounded_pixel(vec2<i32>(floor(center.xy - across * 1.25)));
        let id_a = owner_at(a_pixel, i32(sample));
        let id_b = owner_at(b_pixel, i32(sample));
        if id_a != 0u && id_a == id_b && !ours(id_a, input.faces) {
            let za = textureLoad(depth, a_pixel, i32(sample));
            let zb = textureLoad(depth, b_pixel, i32(sample));
            let pixel_depth = 2.0 * length(params.inverse_view_projection[0].xyz) /
                (params.viewport.z * length(params.inverse_view_projection[2].xyz));
            if abs(za - zb) <= pixel_depth * 6.0 { discard; }
        }
    }
    if input.grazing_boundary != 0u {
        let across = normalize(vec2(-delta.y, delta.x));
        if !bounds_background(input, center.xy, across) { discard; }
    }

    let weight = mix(input.weights.x, input.weights.y, t);
    if input.faces.y == 0u {
        let look = center.xy + input.outside * 1.1;
        let outside_pixel = bounded_pixel(vec2<i32>(floor(look)));
        let outside_id = owner_at(outside_pixel, i32(sample));
        let outside_z = textureLoad(depth, outside_pixel, i32(sample));
        let plane_z = center.z + dot(input.gradients.xy, vec2<f32>(outside_pixel) + 0.5 - center.xy);
        let tolerance = 0.000018 + min(length(input.gradients.xy) * 0.7, 0.001);
        if outside_id != 0u && abs(plane_z - outside_z) <= tolerance { discard; }
    }
    let alpha = coverage * params.effect.z * weight;
    return vec4(alpha);
}
