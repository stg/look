// SPDX-License-Identifier: MIT OR Apache-2.0
struct CameraLighting {
    view_projection: mat4x4<f32>,
    light_directions: array<vec4<f32>, 5>,
    light_colors: array<vec4<f32>, 5>,
    base_color: vec4<f32>,
    camera_position: vec4<f32>,
    ambient: vec4<f32>,
    camera_basis: array<vec4<f32>, 3>,
    model_center: vec4<f32>,
    lighting_settings: vec4<f32>,
};

@group(0) @binding(0) var<uniform> globals: CameraLighting;

const PI: f32 = 3.141592653589793;

struct Surface {
    position: vec3<f32>,
    normal: vec3<f32>,
    view: vec3<f32>,
    diffuse: vec3<f32>,
    reflectance: vec3<f32>,
    roughness: f32,
};

struct Spotlight {
    position: vec3<f32>,
    aim: vec3<f32>,
    strength: f32,
    inner_outer_degrees: vec2<f32>,
};

const KEY = vec3(-1.75, 1.4, 1.75);
const STUDIO_SPOTS = array<Spotlight, 5>(
    Spotlight(KEY, vec3(-0.15, 0.23, 0.0), 1.0428, vec2(14.0, 32.0)),
    Spotlight(vec3(1.85, 0.22, 1.35), vec3(0.0, -0.22, 0.14), 0.3713, vec2(15.0, 33.0)),
    Spotlight(vec3(0.1, 0.3, 3.4), vec3(0.0), 0.158, vec2(18.0, 40.0)),
    Spotlight(vec3(-2.2, 0.95, -1.45), vec3(0.0, 0.27, 0.0), 0.2054, vec2(13.0, 31.0)),
    Spotlight(vec3(1.75, 1.25, -1.65), vec3(0.0, 0.2, 0.0), 0.2449, vec2(14.0, 32.0)),
);

fn surface_roughness(authored: f32) -> f32 {
    let override_roughness = globals.lighting_settings.y;
    return clamp(select(authored, override_roughness, override_roughness >= 0.0), 0.045, 1.0);
}

fn geometry_schlick_ggx(n_dot_v: f32, roughness: f32) -> f32 {
    let r = roughness + 1.0;
    let k = r * r / 8.0;
    return n_dot_v / max(n_dot_v * (1.0 - k) + k, 0.0001);
}

fn fresnel_schlick(cos_theta: f32, f0: vec3<f32>) -> vec3<f32> {
    return f0 + (vec3<f32>(1.0) - f0) * pow(1.0 - cos_theta, 5.0);
}

fn punctual_light(surface: Surface, light: vec3<f32>) -> vec3<f32> {
    let ndotl = max(dot(surface.normal, light), 0.0);
    if ndotl == 0.0 { return vec3(0.0); }
    let half_vector = normalize(surface.view + light);
    let ndoth = max(dot(surface.normal, half_vector), 0.0);
    let ndotv = max(dot(surface.normal, surface.view), 0.0);
    let a2 = pow(surface.roughness, 4.0);
    let denominator = 1.0 - ndoth * ndoth + ndoth * ndoth * a2;
    let distribution = a2 / max(PI * denominator * denominator, 1e-8);
    let fresnel = fresnel_schlick(max(dot(half_vector, surface.view), 0.0), surface.reflectance);
    let geometry = geometry_schlick_ggx(ndotv, surface.roughness) *
        geometry_schlick_ggx(ndotl, surface.roughness);
    let specular = distribution * geometry * fresnel / max(4.0 * ndotv * ndotl, 1e-4);
    return ((1.0 - fresnel) * surface.diffuse / PI + specular) * ndotl;
}

fn spotlight(surface: Surface, light: Spotlight) -> vec3<f32> {
    let offset = light.position - surface.position;
    let direction = normalize(offset);
    let cutoff = cos(radians(light.inner_outer_degrees));
    let aim = normalize(light.position - light.aim);
    let beam = smoothstep(cutoff.y, cutoff.x, dot(direction, aim));
    let falloff = dot(light.position, light.position) / dot(offset, offset);
    return punctual_light(surface, direction) * (light.strength * beam * falloff);
}

fn filtered_panel_axis(offset: f32, half_width: f32, blur: f32) -> f32 {
    return smoothstep(-blur, blur, offset + half_width) -
        smoothstep(-blur, blur, offset - half_width);
}

fn softbox(surface: Surface, center: vec3<f32>, half_size: vec2<f32>, radiance: f32) -> vec3<f32> {
    let offset = center - surface.position;
    let distance = length(offset);
    let direction = offset / distance;
    let axis = normalize(center);
    let ndotl = max(0.0, dot(surface.normal, direction));
    let area = 4.0 * half_size.x * half_size.y;
    let projected_area = area * max(0.0, dot(direction, axis));
    let solid_angle = projected_area / (distance * distance + area * 0.25);
    let fresnel = fresnel_schlick(max(dot(surface.normal, surface.view), 0.0), surface.reflectance);
    let reflected = reflect(-surface.view, surface.normal);
    let incidence = dot(reflected, axis);
    var coverage = 0.0;
    if incidence > 0.001 {
        let tangent = normalize(cross(vec3(0.0, 1.0, 0.0), axis));
        let bitangent = cross(axis, tangent);
        let hit = reflected * (dot(offset, axis) / incidence) - offset;
        // Approximate a rough reflection by filtering the rectangular emitter.
        let blur = distance * (0.008 + surface.roughness * surface.roughness * 1.45);
        coverage = filtered_panel_axis(dot(hit, tangent), half_size.x, blur) *
            filtered_panel_axis(dot(hit, bitangent), half_size.y, blur);
        coverage *= smoothstep(0.0, 0.4, incidence);
    }
    return radiance * ((1.0 - fresnel) * surface.diffuse * (ndotl * solid_angle / PI) + fresnel * coverage);
}

fn thumbnail_direct(world_position: vec3<f32>, world_normal: vec3<f32>,
                    base: vec3<f32>, metallic: f32, roughness: f32) -> vec3<f32> {
    let basis = transpose(mat3x3<f32>(
        globals.camera_basis[0].xyz, globals.camera_basis[1].xyz, globals.camera_basis[2].xyz,
    ));
    let view = select(
        normalize(basis * (globals.camera_position.xyz - world_position)),
        vec3(0.0, 0.0, 1.0),
        globals.lighting_settings.z > 0.5,
    );
    let surface = Surface(
        basis * (world_position - globals.model_center.xyz) * globals.model_center.w,
        basis * world_normal, view, base * (1.0 - metallic),
        mix(vec3(0.04), base, metallic), roughness,
    );
    var direct: vec3<f32>;
    switch u32(globals.lighting_settings.x) {
        case 1u: {
            let direction = normalize(basis * -globals.light_directions[0].xyz);
            direct = punctual_light(surface, direction) * 1.48;
        }
        case 2u: {
            direct = softbox(surface, KEY, vec2(1.0, 0.65), 4.2) +
                softbox(surface, vec3(0.2, 2.6, -0.95), vec2(0.92, 0.48), 2.05);
        }
        default: {
            direct = vec3(0.0);
            for (var index = 0u; index < 5u; index++) {
                direct += spotlight(surface, STUDIO_SPOTS[index]);
            }
        }
    }
    let light = globals.light_colors[0];
    return direct * light.rgb * (light.w / 1.2);
}
