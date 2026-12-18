use std::borrow::Cow;

use bytemuck::{Pod, Zeroable};

use super::{COMMON_SHADER, PostProcessEffect, PostProcessIo};

pub(super) const BLOOM_SHADER: &str = include_str!("../../shaders/bloom.wgsl");

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BloomSettings {
    pub threshold: f32,
    pub knee: f32,
    pub intensity: f32,
    pub max_levels: u32,
}

impl Default for BloomSettings {
    fn default() -> Self {
        Self {
            threshold: 2.0,
            knee: 0.5,
            intensity: 3.0,
            max_levels: 6,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct BloomUniforms {
    threshold: f32,
    knee: f32,
    intensity: f32,
    _padding: f32,
}

struct Level {
    view: wgpu::TextureView,
    source: wgpu::BindGroup,
}

pub struct Bloom {
    settings: BloomSettings,
    enabled: bool,
    format: wgpu::TextureFormat,

    sampler: wgpu::Sampler,
    source_layout: wgpu::BindGroupLayout,
    composite_layout: wgpu::BindGroupLayout,
    uniform_buffer: wgpu::Buffer,
    uniform_bind_group: wgpu::BindGroup,
    uploaded: Option<BloomSettings>,

    prefilter: wgpu::RenderPipeline,
    downsample: wgpu::RenderPipeline,
    upsample: wgpu::RenderPipeline,
    composite: wgpu::RenderPipeline,

    // width, height, levels
    size: (u32, u32, u32),
    levels: Vec<Level>,
}

impl Bloom {
    pub fn new(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        settings: BloomSettings,
    ) -> Self {
        let source = format!("{COMMON_SHADER}\n{BLOOM_SHADER}");
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Bloom"),
            source: wgpu::ShaderSource::Wgsl(Cow::Owned(source)),
        });

        let texture_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let sampler_entry = wgpu::BindGroupLayoutEntry {
            binding: 1,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        };
        let source_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Bloom source"),
            entries: &[texture_entry(0), sampler_entry],
        });
        let composite_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Bloom composite"),
            entries: &[texture_entry(0), sampler_entry, texture_entry(2)],
        });
        let uniform_size = std::mem::size_of::<BloomUniforms>() as wgpu::BufferAddress;
        let uniform_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Bloom uniforms"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: wgpu::BufferSize::new(uniform_size),
                },
                count: None,
            }],
        });
        let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Bloom uniforms"),
            size: uniform_size,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let uniform_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Bloom uniforms"),
            layout: &uniform_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            }],
        });

        let pipeline = |entry: &str, layout: &wgpu::BindGroupLayout, blend| {
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(entry),
                bind_group_layouts: &[Some(layout), Some(&uniform_layout)],
                immediate_size: 0,
            });
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(entry),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs_fullscreen"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some(entry),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        let additive = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Add,
        };

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Bloom"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        Self {
            settings,
            enabled: true,
            format,
            prefilter: pipeline("fs_bloom_prefilter", &source_layout, None),
            downsample: pipeline("fs_bloom_downsample", &source_layout, None),
            upsample: pipeline(
                "fs_bloom_upsample",
                &source_layout,
                Some(wgpu::BlendState {
                    color: additive,
                    alpha: additive,
                }),
            ),
            composite: pipeline("fs_bloom_composite", &composite_layout, None),
            sampler,
            source_layout,
            composite_layout,
            uniform_buffer,
            uniform_bind_group,
            uploaded: None,
            size: (0, 0, 0),
            levels: Vec::new(),
        }
    }

    pub fn settings(&self) -> &BloomSettings {
        &self.settings
    }

    pub fn set_settings(&mut self, settings: BloomSettings) {
        self.settings = settings;
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn release_textures(&mut self) {
        self.levels.clear();
        self.size = (0, 0, 0);
    }

    fn source_bind_group(
        &self,
        device: &wgpu::Device,
        view: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Bloom source"),
            layout: &self.source_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        })
    }

    fn ensure_levels(&mut self, device: &wgpu::Device, width: u32, height: u32) {
        let count = level_count(width, height, self.settings.max_levels);
        if self.size == (width, height, count) {
            return;
        }
        self.levels.clear();
        let (mut w, mut h) = (width, height);
        for _ in 0..count {
            w = (w / 2).max(1);
            h = (h / 2).max(1);
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("Bloom level"),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
            let view = texture.create_view(&Default::default());
            let source = self.source_bind_group(device, &view);
            self.levels.push(Level { view, source });
        }
        self.size = (width, height, count);
    }

    fn pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        pipeline: &wgpu::RenderPipeline,
        source: &wgpu::BindGroup,
        target: &wgpu::TextureView,
        load: wgpu::LoadOp<wgpu::Color>,
    ) {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("Bloom"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                resolve_target: None,
                ops: wgpu::Operations {
                    load,
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            depth_stencil_attachment: None,
            occlusion_query_set: None,
            timestamp_writes: None,
            multiview_mask: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, source, &[]);
        pass.set_bind_group(1, &self.uniform_bind_group, &[]);
        pass.draw(0..3, 0..1);
    }
}

fn level_count(width: u32, height: u32, max_levels: u32) -> u32 {
    let mut count = 0;
    let mut size = width.min(height);
    while count < max_levels && size / 2 >= 2 {
        size /= 2;
        count += 1;
    }
    count
}

impl PostProcessEffect for Bloom {
    fn enabled(&self) -> bool {
        self.enabled && self.settings.intensity > 0.0
    }

    fn apply(&mut self, encoder: &mut wgpu::CommandEncoder, io: &PostProcessIo) {
        self.ensure_levels(io.device, io.width, io.height);
        let clear = wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT);

        let input = self.source_bind_group(io.device, io.input);
        let Some(first) = self.levels.first() else {
            // Skip when framebuffer is too small.
            let composite = io.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("Bloom composite"),
                layout: &self.composite_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(io.input),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(io.input),
                    },
                ],
            });
            self.write_uniforms(io.queue, 0);
            self.pass(encoder, &self.composite, &composite, io.output, clear);
            return;
        };
        let first_view = first.view.clone();
        self.write_uniforms(io.queue, self.levels.len() as u32);

        self.pass(
            encoder,
            &self.prefilter,
            &input,
            &self.levels[0].view,
            clear,
        );
        for i in 1..self.levels.len() {
            self.pass(
                encoder,
                &self.downsample,
                &self.levels[i - 1].source,
                &self.levels[i].view,
                clear,
            );
        }
        for i in (1..self.levels.len()).rev() {
            self.pass(
                encoder,
                &self.upsample,
                &self.levels[i].source,
                &self.levels[i - 1].view,
                wgpu::LoadOp::Load,
            );
        }

        let composite = io.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Bloom composite"),
            layout: &self.composite_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(io.input),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&first_view),
                },
            ],
        });
        self.pass(encoder, &self.composite, &composite, io.output, clear);
    }
}

impl Bloom {
    fn write_uniforms(&mut self, queue: &wgpu::Queue, levels: u32) {
        let mut key = self.settings;
        key.max_levels = levels;
        if self.uploaded == Some(key) {
            return;
        }
        let uniforms = BloomUniforms {
            threshold: self.settings.threshold,
            knee: self.settings.knee,
            intensity: if levels == 0 {
                0.0
            } else {
                self.settings.intensity / levels as f32
            },
            _padding: 0.0,
        };
        queue.write_buffer(&self.uniform_buffer, 0, bytemuck::bytes_of(&uniforms));
        self.uploaded = Some(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uniforms_match_wgsl_layout() {
        assert_eq!(std::mem::size_of::<BloomUniforms>(), 16);
    }

    #[test]
    fn levels_stop_at_two_pixels() {
        assert_eq!(level_count(1024, 1024, 6), 6);
        assert_eq!(level_count(1024, 16, 6), 3);
        assert_eq!(level_count(3, 3, 6), 0);
        assert_eq!(level_count(4, 4, 6), 1);
    }

    #[test]
    fn shader_validates() {
        let source = format!("{COMMON_SHADER}\n{BLOOM_SHADER}");
        let module = naga::front::wgsl::parse_str(&source)
            .unwrap_or_else(|e| panic!("bloom shader parses: {}", e.emit_to_string(&source)));
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .expect("bloom shader validates");
    }
}
