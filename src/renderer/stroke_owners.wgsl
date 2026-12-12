// SPDX-License-Identifier: MIT OR Apache-2.0
enable primitive_index;

struct CameraLighting {
    view_projection: mat4x4<f32>,
};
@group(0) @binding(0) var<uniform> globals: CameraLighting;
@group(1) @binding(0) var<storage, read> face_ids: array<u32>;

struct Input {
    @location(0) position: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) model_0: vec4<f32>,
    @location(3) model_1: vec4<f32>,
    @location(4) model_2: vec4<f32>,
    @location(5) model_3: vec4<f32>,
    @location(6) normal_0: vec4<f32>,
    @location(7) normal_1: vec4<f32>,
    @location(8) normal_2: vec4<f32>,
    @builtin(instance_index) instance: u32,
};
struct Output {
    @builtin(position) @invariant clip_position: vec4<f32>,
    @location(0) @interpolate(flat) triangle_offset: u32,
    @location(1) @interpolate(flat) instance: u32,
    @location(2) @interpolate(perspective, centroid) normal: vec3<f32>,
};
struct Surface {
    @location(0) owner: vec4<f32>,
    @location(1) normal: vec4<f32>,
};

@vertex fn vertex_main(input: Input) -> Output {
    let model = mat4x4<f32>(input.model_0,input.model_1,input.model_2,input.model_3);
    let world = model * vec4(input.position,1.0);
    let normals = mat3x3<f32>(input.normal_0.xyz, input.normal_1.xyz, input.normal_2.xyz);
    return Output(globals.view_projection * world, u32(input.normal_0.w), input.instance, normals * input.normal);
}

@fragment fn fragment_main(input: Output, @builtin(primitive_index) primitive: u32) -> Surface {
    let owner = (input.instance << 20u) | face_ids[input.triangle_offset + primitive];
    let bytes = (vec4(owner) >> vec4(0u, 8u, 16u, 24u)) & vec4(255u);
    return Surface(vec4<f32>(bytes) / 255.0, vec4(normalize(input.normal) * 0.5 + 0.5, 1.0));
}
