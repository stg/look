use super::{DEPTH_FORMAT, Draw, GpuScene, InstanceRaw, SourceVertex};
use crate::{camera::PreparedCamera, config::MaterialMode, scene::Vertex};
use glam::{Mat4, Vec4};
use std::{mem, sync::mpsc, time::Duration};
use wgpu::util::DeviceExt;

const MASK: wgpu::TextureFormat = wgpu::TextureFormat::R8Unorm;
const ID: wgpu::TextureFormat = wgpu::TextureFormat::R32Uint;

const SHADER: &str = r#"
@group(0) @binding(0) var<uniform> camera: mat4x4<f32>;
struct Output {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) id: u32,
}
@vertex
fn vertex_main(
    @location(0) point: vec3<f32>,
    @location(1) a: vec4<f32>, @location(2) b: vec4<f32>,
    @location(3) c: vec4<f32>, @location(4) d: vec4<f32>,
    @builtin(instance_index) index: u32,
) -> Output {
    return Output(camera * mat4x4<f32>(a, b, c, d) * vec4(point, 1.0), index + 1u);
}
@fragment
fn mask_main() -> @location(0) f32 { return 1.0; }
@fragment
fn id_main(input: Output) -> @location(0) u32 { return input.id; }
"#;

pub(super) struct Marks {
    mask: wgpu::RenderPipeline,
    pick: wgpu::RenderPipeline,
    targets: Option<(wgpu::Texture, wgpu::Texture, [u32; 2])>,
    samples: u32,
}

impl Marks {
    pub fn new(
        device: &wgpu::Device,
        globals: &wgpu::BindGroupLayout,
        mode: MaterialMode,
        samples: u32,
    ) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("window instance identification"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("window instance identification layout"),
            bind_group_layouts: &[Some(globals)],
            immediate_size: 0,
        });
        let pipeline = |pick| {
            let stride = match mode {
                MaterialMode::Source => mem::size_of::<SourceVertex>(),
                MaterialMode::Technical => mem::size_of::<Vertex>(),
            };
            const POSITION: [wgpu::VertexAttribute; 1] = wgpu::vertex_attr_array![0 => Float32x3];
            const TRANSFORM: [wgpu::VertexAttribute; 4] = wgpu::vertex_attr_array![1 => Float32x4, 2 => Float32x4, 3 => Float32x4, 4 => Float32x4];
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("window instance identification"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vertex_main"),
                    buffers: &[
                        Some(wgpu::VertexBufferLayout {
                            array_stride: stride as u64,
                            step_mode: wgpu::VertexStepMode::Vertex,
                            attributes: &POSITION,
                        }),
                        Some(wgpu::VertexBufferLayout {
                            array_stride: mem::size_of::<InstanceRaw>() as u64,
                            step_mode: wgpu::VertexStepMode::Instance,
                            attributes: &TRANSFORM,
                        }),
                    ],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(if pick { "id_main" } else { "mask_main" }),
                    targets: &[Some(if pick { ID } else { MASK }.into())],
                    compilation_options: Default::default(),
                }),
                primitive: Default::default(),
                depth_stencil: pick.then_some(wgpu::DepthStencilState {
                    format: DEPTH_FORMAT,
                    depth_write_enabled: Some(true),
                    depth_compare: Some(wgpu::CompareFunction::Less),
                    stencil: Default::default(),
                    bias: Default::default(),
                }),
                multisample: wgpu::MultisampleState {
                    count: if pick { 1 } else { samples },
                    ..Default::default()
                },
                multiview_mask: None,
                cache: None,
            })
        };
        Self {
            mask: pipeline(false),
            pick: pipeline(true),
            targets: None,
            samples,
        }
    }

    pub fn highlight(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        scene: &GpuScene,
        selected: &[bool],
        size: [u32; 2],
        camera: &wgpu::BindGroup,
    ) -> wgpu::TextureView {
        if self.targets.as_ref().is_none_or(|(_, _, old)| *old != size) {
            self.targets = Some((
                texture(
                    device,
                    size,
                    MASK,
                    self.samples,
                    wgpu::TextureUsages::empty(),
                ),
                texture(device, size, MASK, 1, wgpu::TextureUsages::TEXTURE_BINDING),
                size,
            ));
        }
        let (multisample, resolved, _) = self.targets.as_ref().unwrap();
        let resolved_view = resolved.create_view(&Default::default());
        let multi_view = multisample.create_view(&Default::default());
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("selected instance mask"),
            color_attachments: &[Some(attachment(
                if self.samples > 1 {
                    &multi_view
                } else {
                    &resolved_view
                },
                (self.samples > 1).then_some(&resolved_view),
            ))],
            ..Default::default()
        });
        draw(
            &mut pass,
            &self.mask,
            camera,
            scene,
            &scene.filter_draws(selected),
        );
        drop(pass);
        resolved_view
    }

    pub fn pick(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        scene: &GpuScene,
        camera: &PreparedCamera,
        globals: &wgpu::BindGroupLayout,
        size: [u32; 2],
        pixel: [u32; 2],
    ) -> wgpu::Buffer {
        // Move the clicked pixel into a one-pixel viewport, preserving its depth.
        let [w, h] = size.map(|v| v as f32);
        let crop = Mat4::from_cols(
            Vec4::new(w, 0.0, 0.0, 0.0),
            Vec4::new(0.0, h, 0.0, 0.0),
            Vec4::Z,
            Vec4::new(
                w - 2.0 * pixel[0] as f32 - 1.0,
                2.0 * pixel[1] as f32 + 1.0 - h,
                0.0,
                1.0,
            ),
        );
        let uniform = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("pick camera"),
            contents: bytemuck::bytes_of(&(crop * camera.view_projection).to_cols_array_2d()),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("pick camera"),
            layout: globals,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform.as_entire_binding(),
            }],
        });
        let id = texture(device, [1, 1], ID, 1, wgpu::TextureUsages::COPY_SRC);
        let depth = texture(
            device,
            [1, 1],
            DEPTH_FORMAT,
            1,
            wgpu::TextureUsages::empty(),
        );
        {
            let view = id.create_view(&Default::default());
            let depth = depth.create_view(&Default::default());
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("pick clicked instance"),
                color_attachments: &[Some(attachment(&view, None))],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Discard,
                    }),
                    stencil_ops: None,
                }),
                ..Default::default()
            });
            draw(&mut pass, &self.pick, &bind, scene, &scene.draws);
        }
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("clicked instance readback"),
            size: 4,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            id.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: Default::default(),
            },
            id.size(),
        );
        buffer
    }
}

pub(super) fn read_pick(
    device: &wgpu::Device,
    buffer: &wgpu::Buffer,
    submission: wgpu::SubmissionIndex,
    order: &[usize],
) -> anyhow::Result<Option<usize>> {
    let (send, receive) = mpsc::sync_channel(1);
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            let _ = send.send(result);
        });
    device.poll(wgpu::PollType::Wait {
        submission_index: Some(submission),
        timeout: Some(Duration::from_millis(500)),
    })?;
    receive.recv_timeout(Duration::from_millis(100))??;
    let bytes = buffer.slice(..).get_mapped_range()?;
    let id = u32::from_le_bytes(bytes[..4].try_into().unwrap());
    Ok(id
        .checked_sub(1)
        .and_then(|index| order.get(index as usize))
        .copied())
}

fn texture(
    device: &wgpu::Device,
    size: [u32; 2],
    format: wgpu::TextureFormat,
    sample_count: u32,
    extra_usage: wgpu::TextureUsages,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("window selection target"),
        size: wgpu::Extent3d {
            width: size[0],
            height: size[1],
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | extra_usage,
        view_formats: &[],
    })
}

fn attachment<'a>(
    view: &'a wgpu::TextureView,
    resolve_target: Option<&'a wgpu::TextureView>,
) -> wgpu::RenderPassColorAttachment<'a> {
    wgpu::RenderPassColorAttachment {
        view,
        depth_slice: None,
        resolve_target,
        ops: wgpu::Operations {
            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            store: wgpu::StoreOp::Store,
        },
    }
}

fn draw(
    pass: &mut wgpu::RenderPass<'_>,
    pipeline: &wgpu::RenderPipeline,
    bind: &wgpu::BindGroup,
    scene: &GpuScene,
    draws: &[Draw],
) {
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, bind, &[]);
    pass.set_vertex_buffer(0, scene.vertex_buffer.slice(..));
    pass.set_vertex_buffer(1, scene.instance_buffer.slice(..));
    pass.set_index_buffer(scene.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
    for draw in draws {
        pass.draw_indexed(draw.indices.clone(), 0, draw.instances.clone());
    }
}
