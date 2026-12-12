// SPDX-License-Identifier: MIT OR Apache-2.0
@group(0) @binding(3) var stroke_mask: COLOUR_TYPE;
@group(0) @binding(4) var surface_normals: COLOUR_TYPE;

fn surface_normal_at(pixel: vec2<i32>, p: vec3<f32>) -> vec3<f32> {
    var closest = 1.0;
    var index = 0;
    for (var s = 0; s < SAMPLE_COUNT; s++) {
        let z = textureLoad(depth, pixel, s);
        if z < closest {
            closest = z;
            index = s;
        }
    }
    let encoded = textureLoad(surface_normals, pixel, index);
    if encoded.a == 0.0 { return normal_at(pixel, p); }
    let normal = normalize(encoded.xyz * 2.0 - 1.0);
    return select(-normal, normal, dot(normal, params.camera.xyz - p) >= 0.0);
}

@fragment fn fragment_main(@builtin(position) screen: vec4<f32>) -> @location(0) vec4<f32> {
    let pixel = vec2<i32>(screen.xy);
    let z = depth_at(pixel);
    var ao = 1.0;
    if z < 0.999999 {
        ao = occlusion_factor(pixel, z);
    }
    // Model and strokes are combined at the same sample locations. The
    // background follows their union, including the exterior half of a stroke.
    let background = vec4(params.background.rgb * params.background.a, params.background.a);
    let ink = vec3(0.006);
    var result = vec4(0.0);
    for (var s = 0; s < SAMPLE_COUNT; s++) {
        let fill = textureLoad(colour, pixel, s);
        let stroke = textureLoad(stroke_mask, pixel, s).r;
        let model = vec4(fill.rgb * ao, fill.a);
        let over = vec4(ink * stroke, stroke) + model * (1.0 - stroke);
        result += over + background * (1.0 - over.a);
    }
    return result / f32(SAMPLE_COUNT);
}
