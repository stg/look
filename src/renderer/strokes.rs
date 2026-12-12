// SPDX-License-Identifier: MIT OR Apache-2.0
use std::{collections::HashMap, mem, ops::Range};

use bytemuck::{Pod, Zeroable};
use glam::Vec3;
use rayon::prelude::*;
use wgpu::util::DeviceExt;

use super::{COLOR_FORMAT, DEPTH_FORMAT, GpuScene, InstanceRaw, SourceVertex};
use crate::{
    camera::PreparedCamera,
    config::{MaterialMode, RenderConfig},
    scene::{CompiledScene, Geometry, Vertex},
};

const OWNER_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const MASK_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R8Unorm;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Edge {
    a: [f32; 4],
    b: [f32; 4],
    side_a: [f32; 4],
    side_b: [f32; 4],
    faces: [u32; 4],
}

#[derive(Clone, Copy)]
struct TriangleSide {
    ends: [Vec3; 2],
    normals: [Vec3; 2],
    opposite: Vec3,
    direction: f32,
    geometric: Vec3,
    face: u32,
}

fn crease_strength(a: Vec3, b: Vec3) -> f32 {
    let fraction = ((0.866_025_4 - a.dot(b)) / (0.866_025_4 - 0.5)).clamp(0.0, 1.0);
    fraction * fraction * (3.0 - 2.0 * fraction)
}

fn prepare_geometry(geometry: &Geometry, faces: &[u32], output: &mut Vec<Edge>) {
    // The tessellated STEP faces share trim geometry. Match near-identical
    // positions before flattening them into the GPU edge buffer.
    let span = Vec3::from_array(geometry.bounds.max) - Vec3::from_array(geometry.bounds.min);
    let grid = span.max_element().max(1e-10) * 0.000_001;
    let origin = Vec3::from_array(geometry.bounds.min);
    let key = |p: Vec3| ((p - origin) / grid).round().as_ivec3().to_array();
    let mut adjacency: HashMap<_, (TriangleSide, Option<TriangleSide>)> =
        HashMap::with_capacity(faces.len() * 2);
    for (triangle, &face) in geometry.indices.chunks_exact(3).zip(faces) {
        let v = [triangle[0], triangle[1], triangle[2]].map(|i| geometry.vertices[i as usize]);
        let [a, b, c] = v.map(|v| Vec3::from_array(v.position));
        let Some(geometric) = (b - a).cross(c - a).try_normalize() else {
            continue;
        };
        let keys = [a, b, c].map(key);
        for (i, j, k) in [(0, 1, 2), (1, 2, 0), (2, 0, 1)] {
            if keys[i] == keys[j] {
                continue;
            }
            let (a, b, direction) = if keys[i] < keys[j] {
                (i, j, 1.0)
            } else {
                (j, i, -1.0)
            };
            let side = TriangleSide {
                ends: [a, b].map(|i| Vec3::from_array(v[i].position)),
                normals: if geometry.step_face_ids.is_empty() {
                    [geometric; 2]
                } else {
                    [a, b].map(|i| Vec3::from_array(v[i].normal))
                },
                opposite: Vec3::from_array(v[k].position),
                direction,
                geometric,
                face,
            };
            adjacency
                .entry((keys[a], keys[b]))
                .and_modify(|pair| {
                    // Pick the opposing half-edge at overlapping or non-manifold uses.
                    if pair.1.is_none() || pair.0.direction == pair.1.unwrap().direction {
                        pair.1 = Some(side);
                    }
                })
                .or_insert((side, None));
        }
    }

    for (first, second) in adjacency.into_values() {
        let mut weight = [0.0; 2];
        if let Some(other) = second {
            if first.face != other.face {
                weight =
                    std::array::from_fn(|i| crease_strength(first.normals[i], other.normals[i]));
            }
            if weight == [0.0; 2] && first.geometric.dot(other.geometric) > 0.999_999 {
                continue;
            }
        }
        output.push(Edge {
            a: first.ends[0].extend(weight[0]).to_array(),
            b: first.ends[1].extend(weight[1]).to_array(),
            side_a: first.opposite.extend(first.direction).to_array(),
            side_b: second
                .map(|side| side.opposite.extend(side.direction).to_array())
                .unwrap_or_default(),
            faces: [first.face, second.map_or(0, |side| side.face), 0, 0],
        });
    }
}

pub(super) struct StrokeMesh {
    edges: wgpu::Buffer,
    triangle_faces: wgpu::Buffer,
    ranges: Vec<Range<u32>>,
}

impl StrokeMesh {
    pub(super) fn new(
        device: &wgpu::Device,
        scene: &CompiledScene,
        with_edges: bool,
    ) -> Option<Self> {
        // The visibility buffer packs the instance and face into 12 and 20 bits.
        if scene.instances.len() > 4096 {
            return None;
        }
        let definitions: Vec<_> = scene
            .geometries
            .par_iter()
            .map(|geometry| {
                let face_count = geometry.indices.len() / 3;
                let faces = if geometry.step_face_ids.is_empty() {
                    (1..=face_count as u32).collect::<Vec<_>>()
                } else {
                    geometry.step_face_ids.clone()
                };
                if faces.len() != face_count || faces.iter().any(|&id| id == 0 || id >= 1 << 20) {
                    return None;
                }
                let mut edges = Vec::new();
                if with_edges {
                    prepare_geometry(geometry, &faces, &mut edges);
                }
                Some((faces, edges))
            })
            .collect::<Option<_>>()?;
        let mut edges = Vec::with_capacity(definitions.iter().map(|(_, edges)| edges.len()).sum());
        let mut faces = Vec::with_capacity(definitions.iter().map(|(faces, _)| faces.len()).sum());
        let mut ranges = Vec::with_capacity(definitions.len());
        for (face_ids, definition_edges) in definitions {
            let edge_start = edges.len() as u32;
            faces.extend(face_ids);
            edges.extend(definition_edges);
            ranges.push(edge_start * 6..edges.len() as u32 * 6);
        }
        if edges.is_empty() {
            edges.push(Edge::zeroed());
        }
        let limits = device.limits();
        let max_storage = limits
            .max_buffer_size
            .min(u64::from(limits.max_storage_buffer_binding_size));
        if faces.is_empty()
            || mem::size_of_val(edges.as_slice()) as u64 > max_storage
            || mem::size_of_val(faces.as_slice()) as u64 > max_storage
        {
            return None;
        }
        let upload = |label, contents: &[u8]| {
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some(label),
                contents,
                usage: wgpu::BufferUsages::STORAGE,
            })
        };
        Some(Self {
            edges: upload("feature edge segments", bytemuck::cast_slice(&edges)),
            triangle_faces: upload("STEP face per triangle", bytemuck::cast_slice(&faces)),
            ranges,
        })
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Params {
    inverse_view_projection: [[f32; 4]; 4],
    camera: [f32; 4],
    viewport: [f32; 4],
    effect: [f32; 4],
    background: [f32; 4],
}

struct Target {
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
}

impl Target {
    fn new(
        device: &wgpu::Device,
        label: &str,
        size: [u32; 2],
        format: wgpu::TextureFormat,
        samples: u32,
    ) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: samples,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        Self {
            _texture: texture,
            view,
        }
    }
}

pub(super) struct StrokeTargets {
    owner: Target,
    normal: Target,
    mask: Target,
}

impl StrokeTargets {
    pub(super) fn new(device: &wgpu::Device, size: [u32; 2], samples: u32) -> Self {
        Self {
            owner: Target::new(device, "surface owners", size, OWNER_FORMAT, samples),
            normal: Target::new(
                device,
                "smooth surface normals",
                size,
                OWNER_FORMAT,
                samples,
            ),
            mask: Target::new(device, "stroke mask", size, MASK_FORMAT, samples),
        }
    }
}

pub(super) struct Strokes {
    owners: wgpu::RenderPipeline,
    owner_layout: wgpu::BindGroupLayout,
    stroke: wgpu::RenderPipeline,
    stroke_layout: wgpu::BindGroupLayout,
    compose: wgpu::RenderPipeline,
    compose_layout: wgpu::BindGroupLayout,
}

fn buffer_entry(
    binding: u32,
    visibility: wgpu::ShaderStages,
    ty: wgpu::BufferBindingType,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn texture_entry(
    binding: u32,
    sample_type: wgpu::TextureSampleType,
    samples: u32,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type,
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: samples > 1,
        },
        count: None,
    }
}

fn pipeline(
    device: &wgpu::Device,
    label: &str,
    source: &str,
    layouts: &[Option<&wgpu::BindGroupLayout>],
    buffers: &[Option<wgpu::VertexBufferLayout>],
    targets: &[wgpu::TextureFormat],
    blend: Option<wgpu::BlendState>,
    depth: Option<wgpu::DepthStencilState>,
    samples: u32,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: layouts,
        immediate_size: 0,
    });
    let targets: Vec<_> = targets
        .iter()
        .map(|&format| {
            Some(wgpu::ColorTargetState {
                format,
                blend,
                write_mask: wgpu::ColorWrites::ALL,
            })
        })
        .collect();
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(&layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vertex_main"),
            compilation_options: Default::default(),
            buffers,
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fragment_main"),
            compilation_options: Default::default(),
            targets: &targets,
        }),
        primitive: Default::default(),
        depth_stencil: depth,
        multisample: wgpu::MultisampleState {
            count: samples,
            ..Default::default()
        },
        multiview_mask: None,
        cache: None,
    })
}

fn shader_source(source: &str, samples: u32) -> String {
    let msaa = samples > 1;
    source
        .replace(
            "COLOUR_TYPE",
            if msaa {
                "texture_multisampled_2d<f32>"
            } else {
                "texture_2d<f32>"
            },
        )
        .replace(
            "DEPTH_TYPE",
            if msaa {
                "texture_depth_multisampled_2d"
            } else {
                "texture_depth_2d"
            },
        )
        .replace("SAMPLE_COUNT", &samples.to_string())
}

impl Strokes {
    pub(super) fn new(
        device: &wgpu::Device,
        camera: &wgpu::BindGroupLayout,
        mode: MaterialMode,
        samples: u32,
    ) -> Self {
        use wgpu::{
            BufferBindingType as Buffer, ShaderStages as Stage, TextureSampleType as Texture,
        };
        let layout = |label: &str, entries: &[wgpu::BindGroupLayoutEntry]| {
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some(label),
                entries,
            })
        };
        let storage = Buffer::Storage { read_only: true };
        let float = Texture::Float { filterable: false };
        let texture = |binding, sample_type| texture_entry(binding, sample_type, samples);
        let owner_layout = layout(
            "surface owner inputs",
            &[buffer_entry(0, Stage::FRAGMENT, storage)],
        );
        let stroke_layout = layout(
            "stroke inputs",
            &[
                buffer_entry(0, Stage::VERTEX, storage),
                buffer_entry(1, Stage::VERTEX_FRAGMENT, Buffer::Uniform),
                texture(2, float),
                texture(3, Texture::Depth),
            ],
        );
        let compose_layout = layout(
            "stroke resolve inputs",
            &[
                texture(0, float),
                texture(1, Texture::Depth),
                buffer_entry(2, Stage::FRAGMENT, Buffer::Uniform),
                texture(3, float),
                texture(4, float),
            ],
        );
        let position = wgpu::vertex_attr_array![0 => Float32x3, 1 => Float32x3];
        let transforms = wgpu::vertex_attr_array![2 => Float32x4, 3 => Float32x4, 4 => Float32x4, 5 => Float32x4, 6 => Float32x4, 7 => Float32x4, 8 => Float32x4];
        let instance = wgpu::VertexBufferLayout {
            array_stride: mem::size_of::<InstanceRaw>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &transforms,
        };
        let vertex = wgpu::VertexBufferLayout {
            array_stride: (if mode == MaterialMode::Source {
                mem::size_of::<SourceVertex>()
            } else {
                mem::size_of::<Vertex>()
            }) as u64,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &position,
        };
        let depth = wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(false),
            depth_compare: Some(wgpu::CompareFunction::Equal),
            stencil: Default::default(),
            bias: Default::default(),
        };
        let owners = pipeline(
            device,
            "surface owners",
            include_str!("stroke_owners.wgsl"),
            &[Some(camera), Some(&owner_layout)],
            &[Some(vertex), Some(instance.clone())],
            &[OWNER_FORMAT, OWNER_FORMAT],
            None,
            Some(depth),
            samples,
        );
        let max = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Max,
        };
        let blend = wgpu::BlendState {
            color: max,
            alpha: max,
        };
        let msaa = samples > 1;
        let source = shader_source(include_str!("strokes.wgsl"), samples)
            .replace(
                "SAMPLE_INTERPOLATION",
                if msaa {
                    "@interpolate(linear, sample)"
                } else {
                    "@interpolate(linear)"
                },
            )
            .replace(
                "SAMPLE_PARAMETER",
                if msaa {
                    ", @builtin(sample_index) sample_index: u32"
                } else {
                    ""
                },
            )
            .replace("SAMPLE_INDEX", if msaa { "sample_index" } else { "0u" });
        let stroke = pipeline(
            device,
            "projected CAD strokes",
            &source,
            &[Some(camera), Some(&stroke_layout)],
            &[Some(instance)],
            &[MASK_FORMAT],
            Some(blend),
            None,
            samples,
        );
        let ao = include_str!("ssao.wgsl")
            .split("@fragment fn fragment_main")
            .next()
            .unwrap()
            .replace("EDGE_SHADER", "")
            .replace(
                "let normal = normal_at(pixel,p);",
                "let normal = surface_normal_at(pixel,p);",
            )
            .replace("texture_2d<f32>", "COLOUR_TYPE");
        let source = shader_source(&(ao + include_str!("stroke_resolve.wgsl")), samples);
        let compose = pipeline(
            device,
            "linear stroke and surface resolve",
            &source,
            &[Some(&compose_layout)],
            &[],
            &[COLOR_FORMAT],
            None,
            None,
            1,
        );
        Self {
            owners,
            owner_layout,
            stroke,
            stroke_layout,
            compose,
            compose_layout,
        }
    }

    pub(super) fn draw(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        scene: &GpuScene,
        mesh: &StrokeMesh,
        camera: &PreparedCamera,
        globals: &wgpu::BindGroup,
        render: &RenderConfig,
        background: [f32; 4],
        targets: &StrokeTargets,
        fill: &wgpu::TextureView,
        depth: &wgpu::TextureView,
        output: &wgpu::TextureView,
    ) {
        let StrokeTargets {
            owner,
            normal,
            mask,
        } = targets;
        let params = Params {
            inverse_view_projection: camera.view_projection.inverse().to_cols_array_2d(),
            camera: Vec3::from_array(camera.position).extend(0.0).to_array(),
            viewport: [
                0.0,
                0.0,
                render.resolution[0] as f32,
                render.resolution[1] as f32,
            ],
            effect: [
                if render.ambient_occlusion {
                    render.ao_strength
                } else {
                    0.0
                },
                render.ao_radius,
                render.edge_strength,
                render.edge_width,
            ],
            background,
        };
        let uniform = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("stroke parameters"),
            contents: bytemuck::bytes_of(&params),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let bind = |layout: &wgpu::BindGroupLayout, entries: &[wgpu::BindGroupEntry]| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout,
                entries,
            })
        };
        let tex = |binding, view| wgpu::BindGroupEntry {
            binding,
            resource: wgpu::BindingResource::TextureView(view),
        };
        let attachment = |view| wgpu::RenderPassColorAttachment {
            view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                store: wgpu::StoreOp::Store,
            },
        };
        let owner_inputs = bind(
            &self.owner_layout,
            &[wgpu::BindGroupEntry {
                binding: 0,
                resource: mesh.triangle_faces.as_entire_binding(),
            }],
        );
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("visible STEP faces"),
                color_attachments: &[
                    Some(attachment(&owner.view)),
                    Some(attachment(&normal.view)),
                ],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: depth,
                    depth_ops: None,
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.owners);
            pass.set_bind_group(0, globals, &[]);
            pass.set_bind_group(1, &owner_inputs, &[]);
            pass.set_vertex_buffer(0, scene.vertex_buffer.slice(..));
            pass.set_vertex_buffer(1, scene.instance_buffer.slice(..));
            pass.set_index_buffer(scene.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
            for draw in &scene.draws {
                pass.draw_indexed(draw.indices.clone(), 0, draw.instances.clone());
            }
        }
        let stroke_inputs = bind(
            &self.stroke_layout,
            &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: mesh.edges.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: uniform.as_entire_binding(),
                },
                tex(2, &owner.view),
                tex(3, depth),
            ],
        );
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("visible antialiased CAD strokes"),
                color_attachments: &[Some(attachment(&mask.view))],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.stroke);
            pass.set_bind_group(0, globals, &[]);
            pass.set_bind_group(1, &stroke_inputs, &[]);
            pass.set_vertex_buffer(0, scene.instance_buffer.slice(..));
            if render.edges && render.edge_strength > 0.0 {
                for draw in &scene.draws {
                    pass.draw(mesh.ranges[draw.geometry].clone(), draw.instances.clone());
                }
            }
        }
        let resolve_inputs = bind(
            &self.compose_layout,
            &[
                tex(0, fill),
                tex(1, depth),
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: uniform.as_entire_binding(),
                },
                tex(3, &mask.view),
                tex(4, &normal.view),
            ],
        );
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("resolve fill, AO and ink"),
            color_attachments: &[Some(attachment(output))],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&self.compose);
        pass.set_bind_group(0, &resolve_inputs, &[]);
        pass.draw(0..3, 0..1);
    }
}
