use std::{
    collections::BTreeMap,
    mem,
    ops::Range,
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use anyhow::Context;
use bytemuck::{Pod, Zeroable};
use glam::Vec3;
use wgpu::util::DeviceExt;

use crate::{
    camera::PreparedCamera,
    config::{
        CameraKind, LightingConfig, LightingPreset, MaterialMode, RenderConfig, parse_hex_color,
    },
    renderer::{HardwareFingerprint, RenderBatch, RenderedImage, RenderedTile, Renderer},
    scene::{
        AlphaMode, CompiledScene, SourceMaterial, SourceVertexAttributes, TextureWrap, Vertex,
    },
    timing::Timings,
};

#[path = "strokes.rs"]
mod strokes;
#[path = "window_marks.rs"]
mod window_marks;

const COLOR_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;
const COPY_ALIGNMENT: u32 = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct GlobalsRaw {
    view_projection: [[f32; 4]; 4],
    light_directions: [[f32; 4]; 5],
    light_colors: [[f32; 4]; 5],
    base_color: [f32; 4],
    camera_position: [f32; 4],
    ambient: [f32; 4],
    camera_basis: [[f32; 4]; 3],
    model_center: [f32; 4],
    lighting_settings: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct MaterialRaw {
    base_color_factor: [f32; 4],
    emissive_alpha_cutoff: [f32; 4],
    metallic_roughness_normal_occlusion: [f32; 4],
    tex_coord_sets: [f32; 4],
    occlusion_alpha_mode: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct SourceVertex {
    position: [f32; 3],
    normal: [f32; 3],
    tex_coord_0: [f32; 2],
    tex_coord_1: [f32; 2],
    color: [f32; 4],
}

fn source_vertex(vertex: Vertex, attributes: SourceVertexAttributes) -> SourceVertex {
    SourceVertex {
        position: vertex.position,
        normal: vertex.normal,
        tex_coord_0: attributes.tex_coord_0,
        tex_coord_1: attributes.tex_coord_1,
        color: attributes.color,
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct InstanceRaw {
    model: [[f32; 4]; 4],
    normal_0: [f32; 4],
    normal_1: [f32; 4],
    normal_2: [f32; 4],
}

#[derive(Clone)]
struct Draw {
    geometry: usize,
    indices: Range<u32>,
    instances: Range<u32>,
    material: usize,
}

struct GpuTexture {
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    sampler: wgpu::Sampler,
}

/// glTF fixes the color space of each material slot: base color and emissive
/// are sRGB, while metallic-roughness, normal, and occlusion are raw data.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ColorSpace {
    Linear,
    Srgb,
}

impl ColorSpace {
    fn format(self) -> wgpu::TextureFormat {
        match self {
            ColorSpace::Linear => wgpu::TextureFormat::Rgba8Unorm,
            ColorSpace::Srgb => wgpu::TextureFormat::Rgba8UnormSrgb,
        }
    }
}

struct GpuMaterial {
    bind_group: wgpu::BindGroup,
    _uniform: wgpu::Buffer,
    alpha_mode: AlphaMode,
    double_sided: bool,
}

struct GpuScene {
    vertex_buffer: wgpu::Buffer,
    index_buffer: wgpu::Buffer,
    instance_buffer: wgpu::Buffer,
    draws: Vec<Draw>,
    materials: Arc<Vec<GpuMaterial>>,
    _textures: Arc<Vec<GpuTexture>>,
    instance_order: Arc<Vec<usize>>,
}

impl GpuScene {
    fn filter_draws(&self, mask: &[bool]) -> Vec<Draw> {
        let mut draws = Vec::new();
        for draw in &self.draws {
            let mut start = draw.instances.start;
            while start < draw.instances.end {
                let visible = mask[self.instance_order[start as usize]];
                let mut end = start + 1;
                while end < draw.instances.end && mask[self.instance_order[end as usize]] == visible
                {
                    end += 1;
                }
                if visible {
                    draws.push(Draw {
                        instances: start..end,
                        ..draw.clone()
                    });
                }
                start = end;
            }
        }
        draws
    }

    fn visible(&self, mask: &[bool]) -> Option<Self> {
        (!mask.is_empty() && mask.iter().any(|visible| !visible)).then(|| Self {
            vertex_buffer: self.vertex_buffer.clone(),
            index_buffer: self.index_buffer.clone(),
            instance_buffer: self.instance_buffer.clone(),
            draws: self.filter_draws(mask),
            materials: self.materials.clone(),
            _textures: self._textures.clone(),
            instance_order: self.instance_order.clone(),
        })
    }
}

struct CachedGpuScene {
    source_hash: String,
    material_mode: MaterialMode,
    scene: Arc<GpuScene>,
}

struct SourcePipelines {
    opaque_culled: wgpu::RenderPipeline,
    opaque_double_sided: wgpu::RenderPipeline,
    blend_culled: wgpu::RenderPipeline,
    blend_double_sided: wgpu::RenderPipeline,
}

impl SourcePipelines {
    fn select(&self, alpha_mode: AlphaMode, double_sided: bool) -> &wgpu::RenderPipeline {
        match (alpha_mode == AlphaMode::Blend, double_sided) {
            (false, false) => &self.opaque_culled,
            (false, true) => &self.opaque_double_sided,
            (true, false) => &self.blend_culled,
            (true, true) => &self.blend_double_sided,
        }
    }
}

struct ViewResources {
    id: String,
    width: u32,
    height: u32,
    sample_count: u32,
    output_texture: wgpu::Texture,
    output_view: wgpu::TextureView,
    _surface_texture: Option<wgpu::Texture>,
    surface_view: Option<wgpu::TextureView>,
    stroke_targets: Option<strokes::StrokeTargets>,
    _depth_texture: wgpu::Texture,
    depth_view: wgpu::TextureView,
    readback: Option<wgpu::Buffer>,
    bind_group: wgpu::BindGroup,
    uniform: wgpu::Buffer,
}

pub struct WgpuRenderer {
    stroke_pipelines: Vec<(MaterialMode, u32, strokes::Strokes)>,
    stroke_mesh: Option<(String, bool, Option<strokes::StrokeMesh>)>,
    normal_pipelines: Vec<(MaterialMode, u32, wgpu::RenderPipeline)>,
    ao_single: [Option<super::ssao::Ssao>; 2],
    ao_multisample: [Option<super::ssao::Ssao>; 2],
    device: wgpu::Device,
    queue: wgpu::Queue,
    fingerprint: HardwareFingerprint,
    bind_group_layout: wgpu::BindGroupLayout,
    material_bind_group_layout: wgpu::BindGroupLayout,
    pipeline_single_sample: Option<wgpu::RenderPipeline>,
    pipeline_multisample: Option<wgpu::RenderPipeline>,
    source_single_sample: Option<SourcePipelines>,
    source_multisample: Option<SourcePipelines>,
    cached_scenes: Vec<CachedGpuScene>,
    view_pool: Vec<ViewResources>,
    window_marks: Vec<(MaterialMode, u32, window_marks::Marks)>,
    timestamp_queries: bool,
    initialization_timings: Timings,
    device_errors: Arc<Mutex<Vec<String>>>,
}

impl WgpuRenderer {
    pub fn new() -> anyhow::Result<Self> {
        Self::initialize(&Self::instance(), None).map(|(renderer, _)| renderer)
    }

    fn instance() -> wgpu::Instance {
        let mut instance_descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        #[cfg(target_os = "windows")]
        {
            instance_descriptor.backends = wgpu::Backends::DX12;
        }
        wgpu::Instance::new(instance_descriptor.with_env())
    }

    /// Connect a renderer to a window.
    ///
    /// # Safety
    /// The caller must uphold the platform and lifetime requirements of the surface target.
    pub unsafe fn for_window(
        target: wgpu::SurfaceTargetUnsafe,
        size: [u32; 2],
    ) -> anyhow::Result<(Self, wgpu::Surface<'static>, wgpu::SurfaceConfiguration)> {
        let instance = Self::instance();
        let surface = unsafe { instance.create_surface_unsafe(target) }?;
        let (renderer, adapter) = Self::initialize(&instance, Some(&surface))?;
        let mut configuration = surface
            .get_default_config(&adapter, size[0], size[1])
            .context("the GPU cannot present to this window")?;
        if let Some(format) = surface
            .get_capabilities(&adapter)
            .formats
            .into_iter()
            .find(wgpu::TextureFormat::is_srgb)
        {
            configuration.format = format;
        }
        surface.configure(&renderer.device, &configuration);
        Ok((renderer, surface, configuration))
    }

    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    pub fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    fn initialize(
        instance: &wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
    ) -> anyhow::Result<(Self, wgpu::Adapter)> {
        let mut timings = Timings::default();
        let adapter_started = Instant::now();
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: false,
            compatible_surface,
            apply_limit_buckets: false,
        }))
        .context("no compatible GPU adapter was found")?;
        timings.record("gpu_adapter", adapter_started.elapsed());

        let device_started = Instant::now();
        let memory_hints = match std::env::var("LOOK_MEMORY_HINT")
            .ok()
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("performance") => wgpu::MemoryHints::Performance,
            _ => wgpu::MemoryHints::MemoryUsage,
        };
        let timestamp_queries = std::env::var_os("LOOK_GPU_TIMESTAMPS").is_some()
            && adapter.features().contains(wgpu::Features::TIMESTAMP_QUERY);
        let mut required_features = if timestamp_queries {
            wgpu::Features::TIMESTAMP_QUERY
        } else {
            wgpu::Features::empty()
        };
        required_features |= adapter.features() & wgpu::Features::PRIMITIVE_INDEX;
        // wgpu's portable default is 256 MiB, but large photogrammetry and
        // foliage scenes can legitimately need a larger packed vertex buffer.
        // Request only the adapter's native buffer-size limit; keep every
        // other portable default unchanged.
        let required_limits = wgpu::Limits {
            max_buffer_size: adapter.limits().max_buffer_size,
            ..Default::default()
        };
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("look device"),
            required_features,
            required_limits,
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints,
            trace: wgpu::Trace::Off,
        }))
        .context("failed to create GPU device")?;
        // wgpu reports validation failures asynchronously and its default
        // handler panics, which took the session server down with it. Record
        // them instead so a render can fail with a message and a non-zero exit
        // rather than aborting or silently producing a wrong image.
        let device_errors = Arc::new(Mutex::new(Vec::new()));
        {
            let device_errors = Arc::clone(&device_errors);
            device.on_uncaptured_error(Arc::new(move |error: wgpu::Error| {
                if let Ok(mut errors) = device_errors.lock() {
                    errors.push(error.to_string());
                }
            }));
        }
        timings.record("gpu_device", device_started.elapsed());

        let info = adapter.get_info();
        let fingerprint = HardwareFingerprint {
            backend: format!("{:?}", info.backend).to_ascii_lowercase(),
            adapter: info.name,
            vendor_id: info.vendor,
            device_id: info.device,
            device_type: format!("{:?}", info.device_type).to_ascii_lowercase(),
            driver: info.driver,
            driver_info: info.driver_info,
        };

        let pipeline_started = Instant::now();
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("look globals layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let material_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("look source material layout"),
                entries: &source_material_layout_entries(),
            });
        timings.record("gpu_layout", pipeline_started.elapsed());

        let renderer = Self {
            stroke_pipelines: Vec::new(),
            stroke_mesh: None,
            normal_pipelines: Vec::new(),
            ao_single: [None, None],
            ao_multisample: [None, None],
            device,
            queue,
            fingerprint,
            bind_group_layout,
            material_bind_group_layout,
            pipeline_single_sample: None,
            pipeline_multisample: None,
            source_single_sample: None,
            source_multisample: None,
            cached_scenes: Vec::new(),
            view_pool: Vec::new(),
            window_marks: Vec::new(),
            timestamp_queries,
            initialization_timings: timings,
            device_errors,
        };
        Ok((renderer, adapter))
    }

    pub fn initialization_timings(&self) -> &Timings {
        &self.initialization_timings
    }

    /// Fails if the device reported a validation error since the last check.
    /// Call after work is submitted and awaited, so a backend that cannot run
    /// what look asked for is reported rather than passed off as a good render.
    fn check_device_errors(&self, stage: &str) -> anyhow::Result<()> {
        let mut errors = match self.device_errors.lock() {
            Ok(errors) => errors,
            Err(poisoned) => poisoned.into_inner(),
        };
        if errors.is_empty() {
            return Ok(());
        }
        let joined = mem::take(&mut *errors).join("; ");
        anyhow::bail!("GPU reported an error during {stage}: {joined}");
    }

    fn ensure_pipeline(
        &mut self,
        material_mode: MaterialMode,
        sample_count: u32,
        timings: &mut Timings,
    ) {
        let already_created = match (material_mode, sample_count) {
            (MaterialMode::Technical, 1) => self.pipeline_single_sample.is_some(),
            (MaterialMode::Technical, _) => self.pipeline_multisample.is_some(),
            (MaterialMode::Source, 1) => self.source_single_sample.is_some(),
            (MaterialMode::Source, _) => self.source_multisample.is_some(),
        };
        if already_created {
            return;
        }
        let started = Instant::now();
        match material_mode {
            MaterialMode::Technical => {
                let shader = self
                    .device
                    .create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some("look technical shader"),
                        source: wgpu::ShaderSource::Wgsl(
                            concat!(
                                include_str!("thumbnail_lighting.wgsl"),
                                include_str!("technical.wgsl"),
                            )
                            .into(),
                        ),
                    });
                let layout = self
                    .device
                    .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: Some("look technical pipeline layout"),
                        bind_group_layouts: &[Some(&self.bind_group_layout)],
                        immediate_size: 0,
                    });
                let pipeline = create_pipeline(&self.device, &shader, &layout, sample_count);
                if sample_count == 1 {
                    self.pipeline_single_sample = Some(pipeline);
                } else {
                    self.pipeline_multisample = Some(pipeline);
                }
            }
            MaterialMode::Source => {
                let shader = self
                    .device
                    .create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some("look source material shader"),
                        source: wgpu::ShaderSource::Wgsl(
                            concat!(
                                include_str!("thumbnail_lighting.wgsl"),
                                include_str!("source_material.wgsl"),
                            )
                            .into(),
                        ),
                    });
                let layout = self
                    .device
                    .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: Some("look source material pipeline layout"),
                        bind_group_layouts: &[
                            Some(&self.bind_group_layout),
                            Some(&self.material_bind_group_layout),
                        ],
                        immediate_size: 0,
                    });
                let pipelines =
                    create_source_pipelines(&self.device, &shader, &layout, sample_count);
                if sample_count == 1 {
                    self.source_single_sample = Some(pipelines);
                } else {
                    self.source_multisample = Some(pipelines);
                }
            }
        }
        timings.record("gpu_pipeline", started.elapsed());
    }

    fn draw_normals(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        scene: &GpuScene,
        depth: &wgpu::TextureView,
        cameras: &[&wgpu::BindGroup],
        render: &RenderConfig,
        columns: u32,
        width: u32,
        height: u32,
        samples: u32,
    ) -> wgpu::Texture {
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("look visible face normal buffer"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: samples,
            dimension: wgpu::TextureDimension::D2,
            format: super::normals::FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        let pipeline = &self
            .normal_pipelines
            .iter()
            .find(|(mode, count, _)| *mode == render.material_mode && *count == samples)
            .expect("normal pipeline initialized")
            .2;
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("look geometric normals for edges"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: depth,
                depth_ops: None,
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_vertex_buffer(0, scene.vertex_buffer.slice(..));
        pass.set_vertex_buffer(1, scene.instance_buffer.slice(..));
        pass.set_index_buffer(scene.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
        for (i, camera) in cameras.iter().enumerate() {
            let x = i as u32 % columns * render.resolution[0];
            let y = i as u32 / columns * render.resolution[1];
            pass.set_viewport(
                x as f32,
                y as f32,
                render.resolution[0] as f32,
                render.resolution[1] as f32,
                0.0,
                1.0,
            );
            pass.set_scissor_rect(x, y, render.resolution[0], render.resolution[1]);
            pass.set_bind_group(0, *camera, &[]);
            for draw in &scene.draws {
                pass.draw_indexed(draw.indices.clone(), 0, draw.instances.clone());
            }
        }
        drop(pass);
        texture
    }

    fn upload_scene(
        &self,
        scene: &CompiledScene,
        material_mode: MaterialMode,
        timings: &mut Timings,
    ) -> anyhow::Result<GpuScene> {
        let mut vertices = Vec::<Vertex>::new();
        let mut source_vertices = Vec::<SourceVertex>::new();
        let mut indices = Vec::<u32>::new();
        let mut index_ranges = Vec::<Range<u32>>::with_capacity(scene.geometries.len());
        for geometry in &scene.geometries {
            let vertex_base = match material_mode {
                MaterialMode::Technical => vertices.len() as u32,
                MaterialMode::Source => source_vertices.len() as u32,
            };
            let index_start = indices.len() as u32;
            match material_mode {
                MaterialMode::Technical => vertices.extend_from_slice(&geometry.vertices),
                MaterialMode::Source => {
                    let attributes = geometry
                        .source_attributes
                        .as_deref()
                        .context("source material geometry is missing UV/color attributes")?;
                    source_vertices.extend(
                        geometry
                            .vertices
                            .iter()
                            .zip(attributes)
                            .map(|(vertex, attributes)| source_vertex(*vertex, *attributes)),
                    );
                }
            }
            indices.extend(
                geometry
                    .indices
                    .iter()
                    .map(|index| index.saturating_add(vertex_base)),
            );
            index_ranges.push(index_start..indices.len() as u32);
        }

        let mut instances = Vec::<InstanceRaw>::new();
        let mut draws = Vec::<Draw>::new();
        let mut batches = BTreeMap::<(usize, usize), Vec<(usize, &crate::scene::Instance)>>::new();
        for (index, instance) in scene.instances.iter().enumerate() {
            batches
                .entry((instance.geometry, instance.material))
                .or_default()
                .push((index, instance));
        }
        let mut instance_order = Vec::with_capacity(scene.instances.len());
        for ((geometry, material), batch) in batches {
            let instance_start = instances.len() as u32;
            for (index, instance) in batch {
                instance_order.push(index);
                let normal = instance.normal_transform.to_cols_array_2d();
                instances.push(InstanceRaw {
                    model: instance.transform.to_cols_array_2d(),
                    normal_0: [
                        normal[0][0],
                        normal[0][1],
                        normal[0][2],
                        (index_ranges[geometry].start / 3) as f32,
                    ],
                    normal_1: [normal[1][0], normal[1][1], normal[1][2], 0.0],
                    normal_2: [normal[2][0], normal[2][1], normal[2][2], 0.0],
                });
            }
            draws.push(Draw {
                geometry,
                indices: index_ranges[geometry].clone(),
                instances: instance_start..instances.len() as u32,
                material,
            });
        }

        if (vertices.is_empty() && source_vertices.is_empty())
            || indices.is_empty()
            || instances.is_empty()
        {
            anyhow::bail!("compiled scene contains no GPU data");
        }
        let vertex_bytes = match material_mode {
            MaterialMode::Technical => vertices.len() * mem::size_of::<Vertex>(),
            MaterialMode::Source => source_vertices.len() * mem::size_of::<SourceVertex>(),
        };
        for (label, bytes) in [
            ("vertex", vertex_bytes),
            ("index", indices.len() * mem::size_of::<u32>()),
            ("instance", instances.len() * mem::size_of::<InstanceRaw>()),
        ] {
            if bytes as u64 > self.device.limits().max_buffer_size {
                anyhow::bail!(
                    "{label} buffer requires {bytes} bytes, exceeding the adapter limit of {} bytes",
                    self.device.limits().max_buffer_size
                );
            }
        }
        let vertex_buffer = match material_mode {
            MaterialMode::Technical => {
                self.device
                    .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                        label: Some("look compact technical vertices"),
                        contents: bytemuck::cast_slice(&vertices),
                        usage: wgpu::BufferUsages::VERTEX,
                    })
            }
            MaterialMode::Source => {
                self.device
                    .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                        label: Some("look source vertices"),
                        contents: bytemuck::cast_slice(&source_vertices),
                        usage: wgpu::BufferUsages::VERTEX,
                    })
            }
        };
        let index_buffer = self
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("look indices"),
                contents: bytemuck::cast_slice(&indices),
                usage: wgpu::BufferUsages::INDEX,
            });
        let instance_buffer = self
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("look instances"),
                contents: bytemuck::cast_slice(&instances),
                usage: wgpu::BufferUsages::VERTEX,
            });
        let (materials, textures) = if material_mode == MaterialMode::Source {
            self.upload_materials(scene, timings)?
        } else {
            (Vec::new(), Vec::new())
        };
        Ok(GpuScene {
            vertex_buffer,
            index_buffer,
            instance_buffer,
            draws,
            materials: Arc::new(materials),
            _textures: Arc::new(textures),
            instance_order: Arc::new(instance_order),
        })
    }

    fn upload_materials(
        &self,
        scene: &CompiledScene,
        timings: &mut Timings,
    ) -> anyhow::Result<(Vec<GpuMaterial>, Vec<GpuTexture>)> {
        // A glTF texture can be referenced from an sRGB slot by one material
        // and a linear slot by another, so record which color spaces each one
        // is actually sampled in and upload a copy for each.
        let mut required = vec![[false; 2]; scene.textures.len()];
        for material in &scene.materials {
            let mut require = |reference: Option<crate::scene::TextureReference>, space| {
                if let Some(reference) = reference
                    && let Some(slot) = required.get_mut(reference.texture)
                {
                    slot[space as usize] = true;
                }
            };
            require(material.base_color_texture, ColorSpace::Srgb);
            require(material.emissive_texture, ColorSpace::Srgb);
            require(material.metallic_roughness_texture, ColorSpace::Linear);
            require(material.normal_texture, ColorSpace::Linear);
            require(material.occlusion_texture, ColorSpace::Linear);
        }

        let mut textures = Vec::with_capacity(scene.textures.len() + 4);
        let mut slots: BTreeMap<(usize, usize), usize> = BTreeMap::new();
        for (index, texture) in scene.textures.iter().enumerate() {
            let spaces = [ColorSpace::Linear, ColorSpace::Srgb]
                .into_iter()
                .filter(|space| required[index][*space as usize])
                .collect::<Vec<_>>();
            if spaces.is_empty() {
                continue;
            }
            let fallback = if texture.decoded.is_none() {
                let decode_started = Instant::now();
                let decoded = image::load_from_memory(&texture.encoded)
                    .with_context(|| format!("failed to decode look texture {index}"))?
                    .to_rgba8();
                timings.accumulate("texture_decode", decode_started.elapsed());
                Some(crate::scene::DecodedTexture {
                    width: decoded.width(),
                    height: decoded.height(),
                    rgba: decoded.into_raw(),
                })
            } else {
                None
            };
            let decoded = texture
                .decoded
                .as_ref()
                .or(fallback.as_ref())
                .with_context(|| format!("texture {index} was not decoded"))?;
            let texture_started = Instant::now();
            for space in spaces {
                slots.insert((index, space as usize), textures.len());
                textures.push(self.upload_rgba_texture(
                    decoded.width,
                    decoded.height,
                    &decoded.rgba,
                    texture.sampler,
                    space,
                    &format!("look texture {index}"),
                ));
            }
            timings.accumulate("texture_upload", texture_started.elapsed());
        }

        let fallback_sampler = crate::scene::TextureSampler {
            mag_linear: true,
            min_linear: true,
            mipmap_linear: false,
            wrap_u: TextureWrap::Repeat,
            wrap_v: TextureWrap::Repeat,
        };
        // White stands in for both an sRGB base color and linear
        // metallic-roughness or occlusion, so it needs a copy per color space.
        let white_srgb_index = textures.len();
        textures.push(self.upload_rgba_texture(
            1,
            1,
            &[255, 255, 255, 255],
            fallback_sampler,
            ColorSpace::Srgb,
            "look white fallback",
        ));
        let white_linear_index = textures.len();
        textures.push(self.upload_rgba_texture(
            1,
            1,
            &[255, 255, 255, 255],
            fallback_sampler,
            ColorSpace::Linear,
            "look white linear fallback",
        ));
        let normal_index = textures.len();
        textures.push(self.upload_rgba_texture(
            1,
            1,
            &[128, 128, 255, 255],
            fallback_sampler,
            ColorSpace::Linear,
            "look normal fallback",
        ));
        let black_index = textures.len();
        textures.push(self.upload_rgba_texture(
            1,
            1,
            &[0, 0, 0, 255],
            fallback_sampler,
            ColorSpace::Srgb,
            "look black fallback",
        ));

        let mut materials = Vec::with_capacity(scene.materials.len());
        for material in &scene.materials {
            let slot = |reference: Option<crate::scene::TextureReference>,
                        space: ColorSpace,
                        fallback: usize| {
                reference
                    .and_then(|reference| slots.get(&(reference.texture, space as usize)).copied())
                    .unwrap_or(fallback)
            };
            let base_index = slot(
                material.base_color_texture,
                ColorSpace::Srgb,
                white_srgb_index,
            );
            let metallic_index = slot(
                material.metallic_roughness_texture,
                ColorSpace::Linear,
                white_linear_index,
            );
            let material_normal_index =
                slot(material.normal_texture, ColorSpace::Linear, normal_index);
            let emissive_index = slot(material.emissive_texture, ColorSpace::Srgb, black_index);
            let occlusion_index = slot(
                material.occlusion_texture,
                ColorSpace::Linear,
                white_linear_index,
            );
            let raw = material_raw(material);
            let uniform = self
                .device
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("look source material uniform"),
                    contents: bytemuck::bytes_of(&raw),
                    usage: wgpu::BufferUsages::UNIFORM,
                });
            let base = &textures[base_index];
            let metallic = &textures[metallic_index];
            let normal = &textures[material_normal_index];
            let emissive = &textures[emissive_index];
            let occlusion = &textures[occlusion_index];
            let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("look source material bind group"),
                layout: &self.material_bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: uniform.as_entire_binding(),
                    },
                    texture_entry(1, &base.view),
                    sampler_entry(2, &base.sampler),
                    texture_entry(3, &metallic.view),
                    sampler_entry(4, &metallic.sampler),
                    texture_entry(5, &normal.view),
                    sampler_entry(6, &normal.sampler),
                    texture_entry(7, &emissive.view),
                    sampler_entry(8, &emissive.sampler),
                    texture_entry(9, &occlusion.view),
                    sampler_entry(10, &occlusion.sampler),
                ],
            });
            materials.push(GpuMaterial {
                bind_group,
                _uniform: uniform,
                alpha_mode: material.alpha_mode,
                double_sided: material.double_sided,
            });
        }
        Ok((materials, textures))
    }

    fn upload_rgba_texture(
        &self,
        width: u32,
        height: u32,
        rgba: &[u8],
        sampler: crate::scene::TextureSampler,
        color_space: ColorSpace,
        label: &str,
    ) -> GpuTexture {
        // Storing the texture in the color space it will be sampled in keeps a
        // single view per texture. Reinterpreting one texture through both a
        // linear and an sRGB view instead needs the VIEW_FORMATS downlevel
        // flag, which the GL backend does not provide.
        let format = color_space.format();
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        let view = texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some("look texture view"),
            format: Some(format),
            ..Default::default()
        });
        let sampler = self.device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("look glTF sampler"),
            address_mode_u: address_mode(sampler.wrap_u),
            address_mode_v: address_mode(sampler.wrap_v),
            mag_filter: filter_mode(sampler.mag_linear),
            min_filter: filter_mode(sampler.min_linear),
            mipmap_filter: mipmap_filter_mode(sampler.mipmap_linear),
            ..Default::default()
        });
        GpuTexture {
            _texture: texture,
            view,
            sampler,
        }
    }

    fn render_atlas(
        &self,
        gpu_scene: &GpuScene,
        cameras: &[PreparedCamera],
        render: &RenderConfig,
        lighting: &LightingConfig,
        columns: u32,
        timings: &mut Timings,
    ) -> anyhow::Result<RenderedImage> {
        let tile_width = render.resolution[0];
        let tile_height = render.resolution[1];
        let columns = columns.min(cameras.len() as u32).max(1);
        let rows = (cameras.len() as u32).div_ceil(columns);
        let width = tile_width
            .checked_mul(columns)
            .context("atlas width overflowed")?;
        let height = tile_height
            .checked_mul(rows)
            .context("atlas height overflowed")?;
        let limit = self.device.limits().max_texture_dimension_2d;
        if width > limit || height > limit {
            anyhow::bail!(
                "atlas {}x{} exceeds GPU texture limit {} ({} columns of {}x{} tiles)",
                width,
                height,
                limit,
                columns,
                tile_width,
                tile_height
            );
        }

        let sample_count = if render.antialias { 4 } else { 1 };
        let background = parse_hex_color(&render.background)?;
        let base_color = parse_hex_color(&render.base_color)?;
        let light_color = parse_hex_color(&lighting.color)?;
        let target_started = Instant::now();
        let output_texture =
            create_color_texture(&self.device, width, height, 1, "look atlas output");
        let output_view = output_texture.create_view(&Default::default());
        let multisample_texture = (sample_count > 1).then(|| {
            create_color_texture(
                &self.device,
                width,
                height,
                sample_count,
                "look atlas multisample color",
            )
        });
        let multisample_view = multisample_texture
            .as_ref()
            .map(|texture| texture.create_view(&Default::default()));
        let depth_texture = create_depth_texture(&self.device, width, height, sample_count);
        let depth_view = depth_texture.create_view(&Default::default());
        let padded_bytes_per_row = align_to(width * 4, COPY_ALIGNMENT);
        let readback_size = u64::from(padded_bytes_per_row) * u64::from(height);
        let readback = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("look atlas readback"),
            size: readback_size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let uniforms = cameras
            .iter()
            .map(|camera| {
                let globals = globals_raw(camera, lighting, base_color, light_color);
                self.device
                    .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                        label: Some("look atlas camera and lighting"),
                        contents: bytemuck::bytes_of(&globals),
                        usage: wgpu::BufferUsages::UNIFORM,
                    })
            })
            .collect::<Vec<_>>();
        let bind_groups = uniforms
            .iter()
            .map(|uniform| {
                self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("look atlas camera bind group"),
                    layout: &self.bind_group_layout,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: uniform.as_entire_binding(),
                    }],
                })
            })
            .collect::<Vec<_>>();
        timings.record("gpu_target_prepare", target_started.elapsed());

        let technical_pipeline = if render.material_mode == MaterialMode::Technical {
            Some(
                if sample_count > 1 {
                    self.pipeline_multisample.as_ref()
                } else {
                    self.pipeline_single_sample.as_ref()
                }
                .context("technical pipeline was not initialized")?,
            )
        } else {
            None
        };
        let source_pipelines = if sample_count > 1 {
            self.source_multisample.as_ref()
        } else {
            self.source_single_sample.as_ref()
        };
        let render_started = Instant::now();
        let timestamp_query_set = self.timestamp_queries.then(|| {
            self.device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("look atlas render timestamps"),
                ty: wgpu::QueryType::Timestamp,
                count: 2,
            })
        });
        let timestamp_size = 2 * mem::size_of::<u64>() as u64;
        let timestamp_resolve = timestamp_query_set.as_ref().map(|_| {
            self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("look atlas timestamp resolve"),
                size: timestamp_size,
                usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            })
        });
        let timestamp_readback = timestamp_query_set.as_ref().map(|_| {
            self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("look atlas timestamp readback"),
                size: timestamp_size,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            })
        });
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("look atlas render"),
            });
        {
            let color_view = multisample_view.as_ref().unwrap_or(&output_view);
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("look atlas render pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: color_view,
                    depth_slice: None,
                    resolve_target: multisample_view.as_ref().map(|_| &output_view),
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: f64::from(background[0] * background[3]),
                            g: f64::from(background[1] * background[3]),
                            b: f64::from(background[2] * background[3]),
                            a: f64::from(background[3]),
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &depth_view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: if render.ambient_occlusion || render.edges {
                            wgpu::StoreOp::Store
                        } else {
                            wgpu::StoreOp::Discard
                        },
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: timestamp_query_set.as_ref().map(|query_set| {
                    wgpu::RenderPassTimestampWrites {
                        query_set,
                        beginning_of_pass_write_index: Some(0),
                        end_of_pass_write_index: Some(1),
                    }
                }),
                occlusion_query_set: None,
                multiview_mask: None,
            });
            for (index, bind_group) in bind_groups.iter().enumerate() {
                let column = index as u32 % columns;
                let row = index as u32 / columns;
                let x = column * tile_width;
                let y = row * tile_height;
                pass.set_viewport(
                    x as f32,
                    y as f32,
                    tile_width as f32,
                    tile_height as f32,
                    0.0,
                    1.0,
                );
                pass.set_scissor_rect(x, y, tile_width, tile_height);
                pass.set_bind_group(0, bind_group, &[]);
                draw_gpu_scene(
                    &mut pass,
                    gpu_scene,
                    render.material_mode,
                    technical_pipeline,
                    source_pipelines,
                )?;
            }
            // The multisample resolve runs when this pass ends. On GL that
            // resolve is a scissor-clipped blit, so a leftover per-tile scissor
            // would resolve only the final tile and leave every other tile
            // unwritten. Restore full coverage before the pass closes.
            if multisample_view.is_some() {
                pass.set_viewport(0.0, 0.0, width as f32, height as f32, 0.0, 1.0);
                pass.set_scissor_rect(0, 0, width, height);
            }
        }
        let normals = render.edges.then(|| {
            self.draw_normals(
                &mut encoder,
                gpu_scene,
                &depth_view,
                &bind_groups.iter().collect::<Vec<_>>(),
                render,
                columns,
                width,
                height,
                sample_count,
            )
        });
        let normal_view = normals
            .as_ref()
            .map(|texture| texture.create_view(&Default::default()));
        let occluded = (render.ambient_occlusion || render.edges).then(|| {
            let effect = if sample_count > 1 {
                self.ao_multisample[usize::from(render.edges)].as_ref()
            } else {
                self.ao_single[usize::from(render.edges)].as_ref()
            }
            .expect("AO pipeline initialized");
            effect.apply(
                &self.device,
                &mut encoder,
                &output_texture,
                &depth_view,
                normal_view.as_ref(),
                cameras,
                render,
                columns,
            )
        });
        encoder.copy_texture_to_buffer(
            occluded.as_ref().unwrap_or(&output_texture).as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bytes_per_row),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        if let (Some(query_set), Some(resolve), Some(timestamp_readback)) = (
            timestamp_query_set.as_ref(),
            timestamp_resolve.as_ref(),
            timestamp_readback.as_ref(),
        ) {
            encoder.resolve_query_set(query_set, 0..2, resolve, 0);
            encoder.copy_buffer_to_buffer(resolve, 0, timestamp_readback, 0, timestamp_size);
        }
        self.queue.submit([encoder.finish()]);
        timings.record("gpu_encode_submit", render_started.elapsed());

        let readback_started = Instant::now();
        let (sender, receiver) = mpsc::sync_channel(1);
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = sender.send(result);
            });
        let timestamp_receiver = timestamp_readback.as_ref().map(|timestamp_readback| {
            let (sender, receiver) = mpsc::sync_channel(1);
            timestamp_readback
                .slice(..)
                .map_async(wgpu::MapMode::Read, move |result| {
                    let _ = sender.send(result);
                });
            receiver
        });
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(Duration::from_secs(30)),
            })
            .context("GPU atlas polling failed")?;
        receiver
            .recv_timeout(Duration::from_secs(5))
            .context("GPU atlas readback callback was dropped")?
            .context("GPU atlas readback mapping failed")?;
        if let Some(receiver) = timestamp_receiver {
            receiver
                .recv_timeout(Duration::from_secs(5))
                .context("GPU atlas timestamp callback was dropped")?
                .context("GPU atlas timestamp mapping failed")?;
        }
        let mapped = readback
            .slice(..)
            .get_mapped_range()
            .context("failed to access mapped atlas")?;
        let mut rgba = vec![0_u8; width as usize * height as usize * 4];
        for row in 0..height as usize {
            let source_start = row * padded_bytes_per_row as usize;
            let source_end = source_start + width as usize * 4;
            let target_start = row * width as usize * 4;
            rgba[target_start..target_start + width as usize * 4]
                .copy_from_slice(&mapped[source_start..source_end]);
        }
        drop(mapped);
        readback.unmap();
        if background[3] < 1.0 {
            straight_alpha_png(&mut rgba);
        }
        if let Some(timestamp_readback) = timestamp_readback {
            let mapped = timestamp_readback
                .slice(..)
                .get_mapped_range()
                .context("failed to access GPU atlas timestamps")?;
            let timestamps = bytemuck::cast_slice::<u8, u64>(&mapped);
            let ticks = timestamps[1].saturating_sub(timestamps[0]);
            let milliseconds = ticks as f64 * f64::from(self.queue.get_timestamp_period()) / 1.0e6;
            timings.set_ms("gpu_render", milliseconds);
            drop(mapped);
            timestamp_readback.unmap();
        }
        timings.record("gpu_readback", readback_started.elapsed());
        self.check_device_errors("atlas render")?;

        let tiles = cameras
            .iter()
            .enumerate()
            .map(|(index, camera)| RenderedTile {
                view: camera.id.clone(),
                x: index as u32 % columns * tile_width,
                y: index as u32 / columns * tile_height,
                width: tile_width,
                height: tile_height,
            })
            .collect();
        Ok(RenderedImage {
            view: "atlas".to_owned(),
            width,
            height,
            rgba,
            tiles,
        })
    }
}

fn globals_raw(
    camera: &PreparedCamera,
    lighting: &LightingConfig,
    base_color: [f32; 4],
    light_color: [f32; 4],
) -> GlobalsRaw {
    let (light_directions, light_colors, ambient) = match lighting.preset {
        LightingPreset::Technical
        | LightingPreset::Directional
        | LightingPreset::Softbox
        | LightingPreset::Studio => {
            let mut directions = [[0.0; 4]; 5];
            let mut colors = [[0.0; 4]; 5];
            directions[0] = [
                lighting.direction[0],
                lighting.direction[1],
                lighting.direction[2],
                0.0,
            ];
            colors[0] = [
                light_color[0],
                light_color[1],
                light_color[2],
                lighting.intensity,
            ];
            (directions, colors, lighting.ambient)
        }
        LightingPreset::F3dMatch => f3d_35_light_kit(camera, lighting.intensity),
    };
    let mode = match lighting.preset {
        LightingPreset::Technical | LightingPreset::F3dMatch => 0.0,
        LightingPreset::Directional => 1.0,
        LightingPreset::Softbox => 2.0,
        LightingPreset::Studio => 3.0,
    };
    let center = Vec3::from_array(camera.target);
    let forward = (Vec3::from_array(camera.position) - center).normalize_or_zero();
    let right = Vec3::from_array(camera.up)
        .cross(forward)
        .normalize_or_zero();
    let up = forward.cross(right);
    GlobalsRaw {
        view_projection: camera.view_projection.to_cols_array_2d(),
        light_directions,
        light_colors,
        base_color,
        camera_position: [
            camera.position[0],
            camera.position[1],
            camera.position[2],
            1.0,
        ],
        ambient: [ambient, 0.0, 0.0, 0.0],
        camera_basis: [right, up, forward].map(|axis| axis.extend(0.0).to_array()),
        model_center: center.extend(camera.radius.recip()).to_array(),
        lighting_settings: [
            mode,
            lighting.surface_roughness.unwrap_or(-1.0),
            if camera.kind == CameraKind::Orthographic {
                1.0
            } else {
                0.0
            },
            0.0,
        ],
    }
}

/// Reproduces vtkLightKit's defaults as used by F3D 3.5. Camera-light angles
/// are elevation/azimuth pairs and all five directions are stored as rays
/// traveling from the light toward the model.
fn f3d_35_light_kit(
    camera: &PreparedCamera,
    intensity_scale: f32,
) -> ([[f32; 4]; 5], [[f32; 4]; 5], f32) {
    let position = Vec3::from_array(camera.position);
    let target = Vec3::from_array(camera.target);
    let back = (position - target).normalize_or_zero();
    let configured_up = Vec3::from_array(camera.up).normalize_or_zero();
    let forward = -back;
    let right = forward.cross(configured_up).normalize_or_zero();
    let up = right.cross(forward).normalize_or_zero();
    let ray = |elevation: f32, azimuth: f32| {
        let elevation = elevation.to_radians();
        let azimuth = azimuth.to_radians();
        let toward_light = back * elevation.cos() * azimuth.cos()
            + right * elevation.cos() * azimuth.sin()
            + up * elevation.sin();
        (-toward_light.normalize_or_zero()).extend(0.0).to_array()
    };
    let directions = [
        // vtkLightKit adds the headlight first, followed by key, fill, backs.
        (-back).extend(0.0).to_array(),
        ray(50.0, 10.0),
        ray(-75.0, -10.0),
        ray(0.0, 110.0),
        ray(0.0, -110.0),
    ];
    // Exact linear interpolation of vtkLightKit's 64-entry warmth table at
    // warmth 0.5 (neutral), 0.6 (key), and 0.4 (fill).
    let neutral = [0.9998, 0.9998, 0.9998];
    let warm = [1.0, 0.97232, 0.90222];
    let cool = [0.90824, 0.93314, 1.0];
    let color =
        |rgb: [f32; 3], intensity: f32| [rgb[0], rgb[1], rgb[2], intensity * intensity_scale];
    let colors = [
        color(neutral, 0.75 / 3.0),
        color(warm, 0.75),
        color(cool, 0.75 / 3.0),
        color(neutral, 0.75 / 3.5),
        color(neutral, 0.75 / 3.5),
    ];
    (directions, colors, 0.0)
}

fn draw_gpu_scene<'a>(
    pass: &mut wgpu::RenderPass<'a>,
    gpu_scene: &'a GpuScene,
    material_mode: MaterialMode,
    technical_pipeline: Option<&'a wgpu::RenderPipeline>,
    source_pipelines: Option<&'a SourcePipelines>,
) -> anyhow::Result<()> {
    pass.set_vertex_buffer(0, gpu_scene.vertex_buffer.slice(..));
    pass.set_vertex_buffer(1, gpu_scene.instance_buffer.slice(..));
    pass.set_index_buffer(gpu_scene.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
    if material_mode == MaterialMode::Technical {
        pass.set_pipeline(technical_pipeline.context("technical pipeline was not initialized")?);
        for draw in &gpu_scene.draws {
            pass.draw_indexed(draw.indices.clone(), 0, draw.instances.clone());
        }
    } else {
        let source_pipelines =
            source_pipelines.context("source material pipelines were not initialized")?;
        for blend_phase in [false, true] {
            for draw in &gpu_scene.draws {
                let material = gpu_scene
                    .materials
                    .get(draw.material)
                    .with_context(|| format!("material {} was not uploaded", draw.material))?;
                if (material.alpha_mode == AlphaMode::Blend) != blend_phase {
                    continue;
                }
                pass.set_pipeline(
                    source_pipelines.select(material.alpha_mode, material.double_sided),
                );
                pass.set_bind_group(1, &material.bind_group, &[]);
                pass.draw_indexed(draw.indices.clone(), 0, draw.instances.clone());
            }
        }
    }
    Ok(())
}

impl Renderer for WgpuRenderer {
    fn fingerprint(&self) -> &HardwareFingerprint {
        &self.fingerprint
    }

    fn render_views(
        &mut self,
        scene: &CompiledScene,
        cameras: &[PreparedCamera],
        render: &RenderConfig,
        lighting: &LightingConfig,
    ) -> anyhow::Result<RenderBatch> {
        self.render_frames(scene, cameras, render, lighting, None, None)
            .map(|(batch, _)| batch)
    }
}

type FrameComposer<'a> = dyn FnMut(
        &wgpu::Device,
        &wgpu::Queue,
        &mut wgpu::CommandEncoder,
        &wgpu::Texture,
        Option<&wgpu::TextureView>,
    ) + 'a;

#[derive(Clone, Copy, Default)]
pub struct ViewInstances<'a> {
    pub visible: &'a [bool],
    pub selected: &'a [bool],
    pub pick: Option<[u32; 2]>,
}

impl WgpuRenderer {
    /// Encode one window frame and append the caller's GPU composition pass.
    pub fn render_to_window(
        &mut self,
        scene: &CompiledScene,
        camera: &PreparedCamera,
        render: &RenderConfig,
        lighting: &LightingConfig,
        instances: ViewInstances<'_>,
        compose: &mut FrameComposer<'_>,
    ) -> anyhow::Result<Option<usize>> {
        anyhow::ensure!(
            render.atlas_columns.is_none(),
            "a window frame cannot use an atlas"
        );
        anyhow::ensure!(
            [instances.visible, instances.selected]
                .iter()
                .all(|mask| mask.is_empty() || mask.len() == scene.instances.len()),
            "invalid viewer instance mask"
        );
        self.render_frames(
            scene,
            std::slice::from_ref(camera),
            render,
            lighting,
            Some(compose),
            Some(instances),
        )
        .map(|(_, picked)| picked)
    }

    fn render_frames(
        &mut self,
        scene: &CompiledScene,
        cameras: &[PreparedCamera],
        render: &RenderConfig,
        lighting: &LightingConfig,
        mut compose: Option<&mut FrameComposer<'_>>,
        instances: Option<ViewInstances<'_>>,
    ) -> anyhow::Result<(RenderBatch, Option<usize>)> {
        if cameras.is_empty() {
            anyhow::bail!("render batch contains no cameras");
        }
        let mut timings = Timings::default();

        let width = render.resolution[0];
        let height = render.resolution[1];
        let sample_count = if render.antialias { 4 } else { 1 };
        let draw_edges = render.edges && render.edge_strength > 0.0;
        let draw_ao = render.ambient_occlusion && render.ao_strength > 0.0;
        let projected_effects = (draw_edges || draw_ao)
            && render.atlas_columns.is_none()
            && self.device.features().contains(wgpu::Features::PRIMITIVE_INDEX)
            // Transparent and two-sided materials keep the screen-space effects.
            && (render.material_mode != MaterialMode::Source
                || scene.materials.iter().all(|material| {
                    material.alpha_mode == AlphaMode::Opaque && !material.double_sided
                }));
        if projected_effects
            && self
                .stroke_mesh
                .as_ref()
                .is_none_or(|(hash, has_edges, mesh)| {
                    hash != &scene.source_hash
                        || (*has_edges != draw_edges && (mesh.is_none() || draw_edges))
                })
        {
            let start = Instant::now();
            self.stroke_mesh = Some((
                scene.source_hash.clone(),
                draw_edges,
                strokes::StrokeMesh::new(&self.device, scene, draw_edges),
            ));
            timings.record("stroke_mesh", start.elapsed());
        }
        let use_strokes = projected_effects
            && self
                .stroke_mesh
                .as_ref()
                .is_some_and(|(_, _, mesh)| mesh.is_some());
        let legacy_edges = render.edges && !use_strokes;
        if use_strokes
            && !self
                .stroke_pipelines
                .iter()
                .any(|(mode, samples, _)| *mode == render.material_mode && *samples == sample_count)
        {
            self.stroke_pipelines.push((
                render.material_mode,
                sample_count,
                strokes::Strokes::new(
                    &self.device,
                    &self.bind_group_layout,
                    render.material_mode,
                    sample_count,
                ),
            ));
        }
        self.ensure_pipeline(render.material_mode, sample_count, &mut timings);
        if !use_strokes && (render.ambient_occlusion || legacy_edges) {
            let slot = if sample_count > 1 {
                &mut self.ao_multisample[usize::from(legacy_edges)]
            } else {
                &mut self.ao_single[usize::from(legacy_edges)]
            };
            if slot.is_none() {
                *slot = Some(super::ssao::Ssao::new(
                    &self.device,
                    sample_count,
                    legacy_edges,
                ));
            }
        }
        if legacy_edges
            && !self
                .normal_pipelines
                .iter()
                .any(|(mode, samples, _)| *mode == render.material_mode && *samples == sample_count)
        {
            let stride = if render.material_mode == MaterialMode::Source {
                mem::size_of::<SourceVertex>()
            } else {
                mem::size_of::<Vertex>()
            } as u64;
            self.normal_pipelines.push((
                render.material_mode,
                sample_count,
                super::normals::pipeline(
                    &self.device,
                    &self.bind_group_layout,
                    stride,
                    mem::size_of::<InstanceRaw>() as u64,
                    sample_count,
                ),
            ));
        }

        let cache_started = Instant::now();
        let cached_scene = self
            .cached_scenes
            .iter()
            .find(|cached| {
                cached.source_hash == scene.source_hash
                    && cached.material_mode == render.material_mode
            })
            .map(|cached| Arc::clone(&cached.scene));
        timings.record("gpu_scene_cache_lookup", cache_started.elapsed());
        let gpu_scene = if let Some(cached_scene) = cached_scene {
            cached_scene
        } else {
            let upload_started = Instant::now();
            let uploaded =
                Arc::new(self.upload_scene(scene, render.material_mode, &mut timings)?);
            timings.record("gpu_upload", upload_started.elapsed());
            // Resource creation validates eagerly, so an unsupported texture or
            // buffer is caught here rather than after a wrong image is written.
            self.check_device_errors("scene upload")?;
            self.cached_scenes.push(CachedGpuScene {
                source_hash: scene.source_hash.clone(),
                material_mode: render.material_mode,
                scene: Arc::clone(&uploaded),
            });
            // The daemon keeps a small multi-session GPU working set. A full
            // byte-aware LRU can replace this bound without changing the
            // renderer/session contract.
            if self.cached_scenes.len() > 4 {
                self.cached_scenes.remove(0);
            }
            uploaded
        };

        if let Some(columns) = render.atlas_columns {
            let image = self.render_atlas(
                gpu_scene.as_ref(),
                cameras,
                render,
                lighting,
                columns,
                &mut timings,
            )?;
            return Ok((
                RenderBatch {
                    images: vec![image],
                    timings,
                },
                None,
            ));
        }

        let instances = instances.unwrap_or_default();
        let filtered = gpu_scene.visible(instances.visible);
        let gpu_scene = filtered.as_ref().unwrap_or(&gpu_scene);
        let selected = instances
            .selected
            .iter()
            .enumerate()
            .any(|(index, marked)| {
                *marked && instances.visible.get(index).copied().unwrap_or(true)
            });
        let pick = instances.pick.filter(|[x, y]| *x < width && *y < height);
        let mut pick_buffer = None;
        if (selected || pick.is_some())
            && !self
                .window_marks
                .iter()
                .any(|(mode, samples, _)| *mode == render.material_mode && *samples == sample_count)
        {
            self.window_marks.push((
                render.material_mode,
                sample_count,
                window_marks::Marks::new(
                    &self.device,
                    &self.bind_group_layout,
                    render.material_mode,
                    sample_count,
                ),
            ));
        }
        let padded_bytes_per_row = align_to(width * 4, COPY_ALIGNMENT);
        let readback_size = u64::from(padded_bytes_per_row) * u64::from(height);
        let background = parse_hex_color(&render.background)?;
        let clear = if use_strokes { [0.0; 4] } else { background };
        let base_color = parse_hex_color(&render.base_color)?;
        let light_color = parse_hex_color(&lighting.color)?;
        let stroke_pipeline = self
            .stroke_pipelines
            .iter()
            .find(|(mode, samples, _)| *mode == render.material_mode && *samples == sample_count)
            .map(|(_, _, p)| p);
        let stroke_mesh = self
            .stroke_mesh
            .as_ref()
            .and_then(|(_, _, mesh)| mesh.as_ref());
        let separate_surface = sample_count > 1 || use_strokes;
        let target_started = Instant::now();
        let mut available_resources = mem::take(&mut self.view_pool);
        let mut resources = Vec::with_capacity(cameras.len());
        let window_model_center = compose.is_some().then(|| {
            ((Vec3::from_array(scene.bounds.min) + Vec3::from_array(scene.bounds.max)) * 0.5)
                .to_array()
        });

        for camera in cameras {
            let mut globals = globals_raw(camera, lighting, base_color, light_color);
            if let Some(center) = window_model_center {
                globals.model_center[..3].copy_from_slice(&center);
            }
            if let Some(index) = available_resources.iter().position(|resource| {
                resource.width == width
                    && resource.height == height
                    && resource.sample_count == sample_count
                    && resource.stroke_targets.is_some() == use_strokes
                    && resource.readback.is_some() == compose.is_none()
            }) {
                let mut resource = available_resources.swap_remove(index);
                resource.id.clone_from(&camera.id);
                self.queue
                    .write_buffer(&resource.uniform, 0, bytemuck::bytes_of(&globals));
                resources.push(resource);
                continue;
            }

            let output_texture =
                create_color_texture(&self.device, width, height, 1, "look output");
            let output_view = output_texture.create_view(&Default::default());
            let surface_texture = separate_surface.then(|| {
                create_color_texture(
                    &self.device,
                    width,
                    height,
                    sample_count,
                    "look surface color",
                )
            });
            let surface_view = surface_texture
                .as_ref()
                .map(|texture| texture.create_view(&Default::default()));
            let depth_texture = create_depth_texture(&self.device, width, height, sample_count);
            let depth_view = depth_texture.create_view(&Default::default());
            let readback = compose.is_none().then(|| {
                self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("look readback"),
                    size: readback_size,
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                })
            });
            let uniform = self
                .device
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("look camera and lighting"),
                    contents: bytemuck::bytes_of(&globals),
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                });
            let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("look camera and lighting bind group"),
                layout: &self.bind_group_layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform.as_entire_binding(),
                }],
            });
            resources.push(ViewResources {
                id: camera.id.clone(),
                width,
                height,
                sample_count,
                output_texture,
                output_view,
                _surface_texture: surface_texture,
                surface_view,
                stroke_targets: use_strokes.then(|| {
                    strokes::StrokeTargets::new(&self.device, render.resolution, sample_count)
                }),
                _depth_texture: depth_texture,
                depth_view,
                readback,
                bind_group,
                uniform,
            });
        }
        timings.record("gpu_target_prepare", target_started.elapsed());

        let render_started = Instant::now();
        let timestamp_count = resources.len() as u32 * 2;
        let timestamp_query_set = (self.timestamp_queries && compose.is_none()).then(|| {
            self.device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("look render timestamps"),
                ty: wgpu::QueryType::Timestamp,
                count: timestamp_count,
            })
        });
        let timestamp_size = u64::from(timestamp_count) * mem::size_of::<u64>() as u64;
        let timestamp_resolve = timestamp_query_set.as_ref().map(|_| {
            self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("look timestamp resolve"),
                size: timestamp_size,
                usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            })
        });
        let timestamp_readback = timestamp_query_set.as_ref().map(|_| {
            self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("look timestamp readback"),
                size: timestamp_size,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            })
        });
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("look render batch"),
            });
        let technical_pipeline = if render.material_mode == MaterialMode::Technical {
            Some(
                if sample_count > 1 {
                    self.pipeline_multisample.as_ref()
                } else {
                    self.pipeline_single_sample.as_ref()
                }
                .context("technical pipeline was not initialized")?,
            )
        } else {
            None
        };
        let source_pipelines = if sample_count > 1 {
            self.source_multisample.as_ref()
        } else {
            self.source_single_sample.as_ref()
        };
        for (resource_index, resource) in resources.iter().enumerate() {
            let color_view = resource
                .surface_view
                .as_ref()
                .unwrap_or(&resource.output_view);
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("look render pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: color_view,
                        depth_slice: None,
                        resolve_target: (sample_count > 1 && !use_strokes)
                            .then_some(&resource.output_view),
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color {
                                r: f64::from(clear[0] * clear[3]),
                                g: f64::from(clear[1] * clear[3]),
                                b: f64::from(clear[2] * clear[3]),
                                a: f64::from(clear[3]),
                            }),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                        view: &resource.depth_view,
                        depth_ops: Some(wgpu::Operations {
                            load: wgpu::LoadOp::Clear(1.0),
                            store: if render.ambient_occlusion || render.edges {
                                wgpu::StoreOp::Store
                            } else {
                                wgpu::StoreOp::Discard
                            },
                        }),
                        stencil_ops: None,
                    }),
                    timestamp_writes: timestamp_query_set.as_ref().map(|query_set| {
                        wgpu::RenderPassTimestampWrites {
                            query_set,
                            beginning_of_pass_write_index: Some(resource_index as u32 * 2),
                            end_of_pass_write_index: Some(resource_index as u32 * 2 + 1),
                        }
                    }),
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_bind_group(0, &resource.bind_group, &[]);
                pass.set_vertex_buffer(0, gpu_scene.vertex_buffer.slice(..));
                pass.set_vertex_buffer(1, gpu_scene.instance_buffer.slice(..));
                pass.set_index_buffer(gpu_scene.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
                if render.material_mode == MaterialMode::Technical {
                    pass.set_pipeline(
                        technical_pipeline.context("technical pipeline was not initialized")?,
                    );
                    for draw in &gpu_scene.draws {
                        pass.draw_indexed(draw.indices.clone(), 0, draw.instances.clone());
                    }
                } else {
                    let source_pipelines = source_pipelines
                        .context("source material pipelines were not initialized")?;
                    // Draw opaque and alpha-masked material batches first, then
                    // blended batches. Geometry remains shared between both.
                    for blend_phase in [false, true] {
                        for draw in &gpu_scene.draws {
                            let material =
                                gpu_scene.materials.get(draw.material).with_context(|| {
                                    format!("material {} was not uploaded", draw.material)
                                })?;
                            if (material.alpha_mode == AlphaMode::Blend) != blend_phase {
                                continue;
                            }
                            pass.set_pipeline(
                                source_pipelines.select(material.alpha_mode, material.double_sided),
                            );
                            pass.set_bind_group(1, &material.bind_group, &[]);
                            pass.draw_indexed(draw.indices.clone(), 0, draw.instances.clone());
                        }
                    }
                }
            }
            if let Some(targets) = &resource.stroke_targets {
                stroke_pipeline.unwrap().draw(
                    &self.device,
                    &mut encoder,
                    &gpu_scene,
                    stroke_mesh.unwrap(),
                    &cameras[resource_index],
                    &resource.bind_group,
                    render,
                    background,
                    targets,
                    color_view,
                    &resource.depth_view,
                    &resource.output_view,
                );
            }
            let normals = legacy_edges.then(|| {
                self.draw_normals(
                    &mut encoder,
                    &gpu_scene,
                    &resource.depth_view,
                    &[&resource.bind_group],
                    render,
                    1,
                    width,
                    height,
                    sample_count,
                )
            });
            let normal_view = normals
                .as_ref()
                .map(|texture| texture.create_view(&Default::default()));
            let occluded =
                (!use_strokes && (render.ambient_occlusion || legacy_edges)).then(|| {
                    let effect = if sample_count > 1 {
                        self.ao_multisample[usize::from(legacy_edges)].as_ref()
                    } else {
                        self.ao_single[usize::from(legacy_edges)].as_ref()
                    }
                    .expect("AO pipeline initialized");
                    effect.apply(
                        &self.device,
                        &mut encoder,
                        &resource.output_texture,
                        &resource.depth_view,
                        normal_view.as_ref(),
                        &cameras[resource_index..resource_index + 1],
                        render,
                        1,
                    )
                });
            let output = occluded.as_ref().unwrap_or(&resource.output_texture);
            if let Some(compose) = compose.as_mut() {
                let marks = self.window_marks.iter_mut().find(|(mode, samples, _)| {
                    *mode == render.material_mode && *samples == sample_count
                });
                let highlight = if let Some((_, _, marks)) = marks {
                    if let Some(pixel) = pick {
                        pick_buffer = Some(marks.pick(
                            &self.device,
                            &mut encoder,
                            gpu_scene,
                            &cameras[resource_index],
                            &self.bind_group_layout,
                            [width, height],
                            pixel,
                        ));
                    }
                    selected.then(|| {
                        marks.highlight(
                            &self.device,
                            &mut encoder,
                            gpu_scene,
                            instances.selected,
                            [width, height],
                            &resource.bind_group,
                        )
                    })
                } else {
                    None
                };
                compose(
                    &self.device,
                    &self.queue,
                    &mut encoder,
                    output,
                    highlight.as_ref(),
                );
            } else {
                encoder.copy_texture_to_buffer(
                    output.as_image_copy(),
                    wgpu::TexelCopyBufferInfo {
                        buffer: resource.readback.as_ref().unwrap(),
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(padded_bytes_per_row),
                            rows_per_image: Some(height),
                        },
                    },
                    wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                );
            }
        }
        if let (Some(query_set), Some(resolve), Some(readback)) = (
            timestamp_query_set.as_ref(),
            timestamp_resolve.as_ref(),
            timestamp_readback.as_ref(),
        ) {
            encoder.resolve_query_set(query_set, 0..timestamp_count, resolve, 0);
            encoder.copy_buffer_to_buffer(resolve, 0, readback, 0, timestamp_size);
        }
        let submission = self.queue.submit([encoder.finish()]);
        timings.record("gpu_encode_submit", render_started.elapsed());
        if compose.is_some() {
            self.view_pool = resources;
            let picked = match pick_buffer {
                Some(buffer) => window_marks::read_pick(
                    &self.device,
                    &buffer,
                    submission,
                    &gpu_scene.instance_order,
                )?,
                None => None,
            };
            self.check_device_errors("window render")?;
            return Ok((
                RenderBatch {
                    images: Vec::new(),
                    timings,
                },
                picked,
            ));
        }

        let readback_started = Instant::now();
        let mut receivers = Vec::with_capacity(resources.len());
        for resource in &resources {
            let (sender, receiver) = mpsc::sync_channel(1);
            resource.readback.as_ref().unwrap().slice(..).map_async(
                wgpu::MapMode::Read,
                move |result| {
                    let _ = sender.send(result);
                },
            );
            receivers.push(receiver);
        }
        let timestamp_receiver = timestamp_readback.as_ref().map(|readback| {
            let (sender, receiver) = mpsc::sync_channel(1);
            readback
                .slice(..)
                .map_async(wgpu::MapMode::Read, move |result| {
                    let _ = sender.send(result);
                });
            receiver
        });
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(Duration::from_secs(30)),
            })
            .context("GPU polling failed")?;
        for receiver in receivers {
            receiver
                .recv_timeout(Duration::from_secs(5))
                .context("GPU readback callback was dropped")?
                .context("GPU readback mapping failed")?;
        }
        if let Some(receiver) = timestamp_receiver {
            receiver
                .recv_timeout(Duration::from_secs(5))
                .context("GPU timestamp callback was dropped")?
                .context("GPU timestamp mapping failed")?;
        }

        let mut images = Vec::with_capacity(resources.len());
        for resource in &resources {
            let mapped = resource
                .readback
                .as_ref()
                .unwrap()
                .slice(..)
                .get_mapped_range()
                .context("failed to access mapped GPU readback")?;
            let mut rgba = vec![0_u8; width as usize * height as usize * 4];
            for row in 0..height as usize {
                let source_start = row * padded_bytes_per_row as usize;
                let source_end = source_start + width as usize * 4;
                let target_start = row * width as usize * 4;
                rgba[target_start..target_start + width as usize * 4]
                    .copy_from_slice(&mapped[source_start..source_end]);
            }
            drop(mapped);
            resource.readback.as_ref().unwrap().unmap();
            if background[3] < 1.0 {
                straight_alpha_png(&mut rgba);
            }
            images.push(RenderedImage {
                view: resource.id.clone(),
                width,
                height,
                rgba,
                tiles: Vec::new(),
            });
        }
        self.view_pool = resources;
        if let Some(readback) = timestamp_readback {
            let mapped = readback
                .slice(..)
                .get_mapped_range()
                .context("failed to access GPU timestamps")?;
            let timestamps = bytemuck::cast_slice::<u8, u64>(&mapped);
            let ticks = timestamps
                .chunks_exact(2)
                .map(|pair| pair[1].saturating_sub(pair[0]))
                .sum::<u64>();
            let milliseconds = ticks as f64 * f64::from(self.queue.get_timestamp_period()) / 1.0e6;
            timings.set_ms("gpu_render", milliseconds);
            drop(mapped);
            readback.unmap();
        }
        timings.record("gpu_readback", readback_started.elapsed());
        self.check_device_errors("view render")?;
        Ok((RenderBatch { images, timings }, None))
    }
}

fn source_material_layout_entries() -> Vec<wgpu::BindGroupLayoutEntry> {
    let mut entries = vec![wgpu::BindGroupLayoutEntry {
        binding: 0,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }];
    for (texture_binding, sampler_binding) in [(1, 2), (3, 4), (5, 6), (7, 8), (9, 10)] {
        entries.push(wgpu::BindGroupLayoutEntry {
            binding: texture_binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        });
        entries.push(wgpu::BindGroupLayoutEntry {
            binding: sampler_binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        });
    }
    entries
}

fn material_raw(material: &SourceMaterial) -> MaterialRaw {
    let texture_set = |reference: Option<crate::scene::TextureReference>| {
        reference
            .map(|reference| reference.tex_coord as f32)
            .unwrap_or(0.0)
    };
    let alpha_mode = match material.alpha_mode {
        AlphaMode::Opaque => 0.0,
        AlphaMode::Mask => 1.0,
        AlphaMode::Blend => 2.0,
    };
    MaterialRaw {
        base_color_factor: material.base_color_factor,
        emissive_alpha_cutoff: [
            material.emissive_factor[0],
            material.emissive_factor[1],
            material.emissive_factor[2],
            material.alpha_cutoff,
        ],
        metallic_roughness_normal_occlusion: [
            material.metallic_factor,
            material.roughness_factor,
            material.normal_scale,
            material.occlusion_strength,
        ],
        tex_coord_sets: [
            texture_set(material.base_color_texture),
            texture_set(material.metallic_roughness_texture),
            texture_set(material.normal_texture),
            texture_set(material.emissive_texture),
        ],
        occlusion_alpha_mode: [
            texture_set(material.occlusion_texture),
            alpha_mode,
            if material.unlit { 1.0 } else { 0.0 },
            0.0,
        ],
    }
}

fn texture_entry(binding: u32, view: &wgpu::TextureView) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::TextureView(view),
    }
}

fn sampler_entry(binding: u32, sampler: &wgpu::Sampler) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::Sampler(sampler),
    }
}

fn address_mode(wrap: TextureWrap) -> wgpu::AddressMode {
    match wrap {
        TextureWrap::ClampToEdge => wgpu::AddressMode::ClampToEdge,
        TextureWrap::MirroredRepeat => wgpu::AddressMode::MirrorRepeat,
        TextureWrap::Repeat => wgpu::AddressMode::Repeat,
    }
}

fn filter_mode(linear: bool) -> wgpu::FilterMode {
    if linear {
        wgpu::FilterMode::Linear
    } else {
        wgpu::FilterMode::Nearest
    }
}

fn mipmap_filter_mode(linear: bool) -> wgpu::MipmapFilterMode {
    if linear {
        wgpu::MipmapFilterMode::Linear
    } else {
        wgpu::MipmapFilterMode::Nearest
    }
}

fn create_source_pipelines(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    sample_count: u32,
) -> SourcePipelines {
    SourcePipelines {
        opaque_culled: create_source_pipeline(device, shader, layout, sample_count, false, false),
        opaque_double_sided: create_source_pipeline(
            device,
            shader,
            layout,
            sample_count,
            false,
            true,
        ),
        blend_culled: create_source_pipeline(device, shader, layout, sample_count, true, false),
        blend_double_sided: create_source_pipeline(
            device,
            shader,
            layout,
            sample_count,
            true,
            true,
        ),
    }
}

fn create_source_pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    sample_count: u32,
    blend: bool,
    double_sided: bool,
) -> wgpu::RenderPipeline {
    const VERTEX_ATTRIBUTES: [wgpu::VertexAttribute; 5] = [
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x3,
            offset: 0,
            shader_location: 0,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x3,
            offset: 12,
            shader_location: 1,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x2,
            offset: 24,
            shader_location: 9,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x2,
            offset: 32,
            shader_location: 10,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 40,
            shader_location: 11,
        },
    ];
    const INSTANCE_ATTRIBUTES: [wgpu::VertexAttribute; 7] = [
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 0,
            shader_location: 2,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 16,
            shader_location: 3,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 32,
            shader_location: 4,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 48,
            shader_location: 5,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 64,
            shader_location: 6,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 80,
            shader_location: 7,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 96,
            shader_location: 8,
        },
    ];
    let buffers = [
        Some(wgpu::VertexBufferLayout {
            array_stride: mem::size_of::<SourceVertex>() as u64,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &VERTEX_ATTRIBUTES,
        }),
        Some(wgpu::VertexBufferLayout {
            array_stride: mem::size_of::<InstanceRaw>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &INSTANCE_ATTRIBUTES,
        }),
    ];
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("look source material pipeline"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vertex_main"),
            compilation_options: Default::default(),
            buffers: &buffers,
        },
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            strip_index_format: None,
            front_face: wgpu::FrontFace::Ccw,
            cull_mode: if double_sided {
                None
            } else {
                Some(wgpu::Face::Back)
            },
            unclipped_depth: false,
            polygon_mode: wgpu::PolygonMode::Fill,
            conservative: false,
        },
        depth_stencil: Some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(!blend),
            depth_compare: Some(wgpu::CompareFunction::Less),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: wgpu::MultisampleState {
            count: sample_count,
            mask: !0,
            alpha_to_coverage_enabled: false,
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fragment_main"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: COLOR_FORMAT,
                blend: blend.then_some(wgpu::BlendState::ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn create_pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    sample_count: u32,
) -> wgpu::RenderPipeline {
    const VERTEX_ATTRIBUTES: [wgpu::VertexAttribute; 2] = [
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x3,
            offset: 0,
            shader_location: 0,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x3,
            offset: 12,
            shader_location: 1,
        },
    ];
    const INSTANCE_ATTRIBUTES: [wgpu::VertexAttribute; 7] = [
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 0,
            shader_location: 2,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 16,
            shader_location: 3,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 32,
            shader_location: 4,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 48,
            shader_location: 5,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 64,
            shader_location: 6,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 80,
            shader_location: 7,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 96,
            shader_location: 8,
        },
    ];
    let vertex_buffers = [
        Some(wgpu::VertexBufferLayout {
            array_stride: mem::size_of::<Vertex>() as u64,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &VERTEX_ATTRIBUTES,
        }),
        Some(wgpu::VertexBufferLayout {
            array_stride: mem::size_of::<InstanceRaw>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &INSTANCE_ATTRIBUTES,
        }),
    ];
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("look technical pipeline"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vertex_main"),
            compilation_options: Default::default(),
            buffers: &vertex_buffers,
        },
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            strip_index_format: None,
            front_face: wgpu::FrontFace::Ccw,
            cull_mode: Some(wgpu::Face::Back),
            unclipped_depth: false,
            polygon_mode: wgpu::PolygonMode::Fill,
            conservative: false,
        },
        depth_stencil: Some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::Less),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: wgpu::MultisampleState {
            count: sample_count,
            mask: !0,
            alpha_to_coverage_enabled: false,
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fragment_main"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: COLOR_FORMAT,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

pub(super) fn create_color_texture(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    sample_count: u32,
    label: &str,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count,
        dimension: wgpu::TextureDimension::D2,
        format: COLOR_FORMAT,
        usage: if sample_count == 1 {
            wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::TEXTURE_BINDING
        } else {
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING
        },
        view_formats: &[],
    })
}

fn create_depth_texture(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    sample_count: u32,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("look depth"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count,
        dimension: wgpu::TextureDimension::D2,
        format: DEPTH_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    })
}

fn align_to(value: u32, alignment: u32) -> u32 {
    value.div_ceil(alignment) * alignment
}

// Render-target blending/MSAA resolves associate linear RGB with coverage.
// PNG and WIC expect unassociated sRGB, so remove that association once after
// GPU effects/readback, rather than darkening translucent edge pixels twice.
fn straight_alpha_png(rgba: &mut [u8]) {
    for pixel in rgba.chunks_exact_mut(4) {
        let alpha = f32::from(pixel[3]) / 255.0;
        if pixel[3] == 0 {
            pixel[..3].fill(0);
            continue;
        }
        if pixel[3] == 255 {
            continue;
        }
        for channel in &mut pixel[..3] {
            let encoded = f32::from(*channel) / 255.0;
            let linear = if encoded <= 0.04045 {
                encoded / 12.92
            } else {
                ((encoded + 0.055) / 1.055).powf(2.4)
            };
            let straight = (linear / alpha).clamp(0.0, 1.0);
            let encoded = if straight <= 0.0031308 {
                straight * 12.92
            } else {
                1.055 * straight.powf(1.0 / 2.4) - 0.055
            };
            *channel = (encoded * 255.0).round() as u8;
        }
    }
}

#[cfg(test)]
mod alpha_tests {
    #[test]
    fn coverage_is_removed_in_linear_space_and_alpha_is_preserved() {
        let mut pixels = [137, 0, 0, 128, 99, 33, 11, 0, 12, 22, 33, 255];
        super::straight_alpha_png(&mut pixels);
        assert!((i32::from(pixels[0]) - 188).abs() <= 1);
        assert_eq!(&pixels[1..4], &[0, 0, 128]);
        assert_eq!(&pixels[4..8], &[0, 0, 0, 0]);
        assert_eq!(&pixels[8..], &[12, 22, 33, 255]);
    }
}
