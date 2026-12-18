use std::{collections::HashSet, fmt::Display, hash::Hash, ops::Range};

use cgmath::SquareMatrix;
use ldraw::{Matrix4, Vector3, Vector4, color::Color};
use wgpu::{TextureViewDescriptor, util::DeviceExt};

use crate::{
    display_list::InstanceOps,
    material::{ShaderPath, ShadingMaterial},
};

use super::{
    Entity, ObjectSelection,
    display_list::{DisplayList, Instances, SelectionDisplayList, SelectionInstances},
    error,
    part::{EdgeBuffer, MeshBuffer, OptionalEdgeBuffer, Part, PartQuerier},
    projection::Projection,
};

const DEFAULT_OBJECT_SELECTION_FRAMEBUFFER_SIZE: u32 = 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RenderingMode {
    /// PBR rendering path (with HDR support)
    #[default]
    Standard,
    /// Blinn-Phong rendering path for lower end hardware
    LowSpec,
}

impl RenderingMode {
    pub fn needs_post_processing(self) -> bool {
        self == Self::Standard
    }

    pub fn preferred_sample_count(self) -> u32 {
        match self {
            Self::Standard => 4,
            Self::LowSpec => 2,
        }
    }

    pub(crate) fn output_wgsl(self, format: wgpu::TextureFormat) -> String {
        match self {
            Self::Standard => include_str!("../shaders/scene_color.wgsl").to_owned(),
            Self::LowSpec => format!(
                "const DIRECT_OUTPUT_ENCODE_SRGB: bool = {};\n{}",
                crate::postprocess::needs_srgb_encoding(format),
                include_str!("../shaders/scene_color_direct.wgsl")
            ),
        }
    }
}

pub struct MaterialUniformData {
    diffuse: Vector3,
    emissive: Vector3,
    roughness: f32,
    metalness: f32,
    // Relative radiance when luminance is maximum (255)
    pub luminance_scale: f32,
}

impl Default for MaterialUniformData {
    fn default() -> Self {
        Self {
            diffuse: Vector3::new(1.0, 1.0, 1.0),
            emissive: Vector3::new(0.0, 0.0, 0.0),
            roughness: 0.3,
            metalness: 0.0,
            luminance_scale: 24.0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct RawMaterialUniformData {
    diffuse: [f32; 3],
    _padding0: [u8; 4],
    emissive: [f32; 3],
    roughness: f32,
    metalness: f32,
    luminance_scale: f32,
    _padding1: [u8; 8],
}

impl From<&MaterialUniformData> for RawMaterialUniformData {
    fn from(v: &MaterialUniformData) -> Self {
        Self {
            diffuse: [v.diffuse.x, v.diffuse.y, v.diffuse.z],
            _padding0: [0; 4],
            emissive: [v.emissive.x, v.emissive.y, v.emissive.z],
            roughness: v.roughness,
            metalness: v.metalness,
            luminance_scale: v.luminance_scale,
            _padding1: [0; 8],
        }
    }
}

impl RawMaterialUniformData {
    fn update(&mut self, data: &MaterialUniformData) {
        self.diffuse = data.diffuse.into();
        self.emissive = data.emissive.into();
        self.roughness = data.roughness;
        self.metalness = data.metalness;
        self.luminance_scale = data.luminance_scale;
    }
}

pub struct ShadingUniforms {
    pub bind_group: wgpu::BindGroup,

    pub material_data: MaterialUniformData,
    material_buffer: wgpu::Buffer,
    material_raw: RawMaterialUniformData,
}

impl ShadingUniforms {
    pub fn new(device: &wgpu::Device) -> Self {
        let material_data = MaterialUniformData::default();
        let material_raw = RawMaterialUniformData::from(&material_data);
        let material_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Uniform buffer for materials"),
            contents: bytemuck::cast_slice(&[material_raw]),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Bind group for shading"),
            layout: &device.create_bind_group_layout(&Self::desc()),
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: material_buffer.as_entire_binding(),
            }],
        });

        Self {
            bind_group,

            material_data,
            material_buffer,
            material_raw,
        }
    }

    pub fn update_materials(&mut self, queue: &wgpu::Queue) {
        self.material_raw.update(&self.material_data);

        queue.write_buffer(
            &self.material_buffer,
            0 as wgpu::BufferAddress,
            bytemuck::cast_slice(&[self.material_raw]),
        );
    }

    pub fn desc() -> wgpu::BindGroupLayoutDescriptor<'static> {
        wgpu::BindGroupLayoutDescriptor {
            label: Some("Bind group descriptor for shading"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        }
    }
}

pub struct DefaultMeshRenderingPipeline {
    pipeline: wgpu::RenderPipeline,
    pub shading_uniforms: ShadingUniforms,
}

impl DefaultMeshRenderingPipeline {
    fn new(
        device: &wgpu::Device,
        texture_format: wgpu::TextureFormat,
        sample_count: u32,
        mode: RenderingMode,
    ) -> Self {
        let output = mode.output_wgsl(texture_format);
        match mode {
            RenderingMode::Standard => Self::with_shaders(
                device,
                texture_format,
                sample_count,
                "default mesh",
                "vs",
                format!(
                    "{output}\n{}",
                    include_str!("../shaders/model_fragment_pbr.wgsl")
                ),
                "fs",
            ),
            RenderingMode::LowSpec => Self::with_shaders(
                device,
                texture_format,
                sample_count,
                "low-spec mesh",
                "vs_lowspec",
                format!(
                    "{output}\n{}",
                    include_str!("../shaders/model_fragment_lowspec.wgsl")
                ),
                "fs_lowspec",
            ),
        }
    }

    fn new_particles(
        device: &wgpu::Device,
        texture_format: wgpu::TextureFormat,
        sample_count: u32,
    ) -> Self {
        Self::with_shaders(
            device,
            texture_format,
            sample_count,
            "particle mesh",
            "vs",
            concat!(
                include_str!("../shaders/scene_color.wgsl"),
                include_str!("../shaders/model_fragment_pbr.wgsl"),
                "\n",
                include_str!("../shaders/model_fragment_particles.wgsl")
            )
            .to_owned(),
            "fs_particles",
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_shaders(
        device: &wgpu::Device,
        texture_format: wgpu::TextureFormat,
        sample_count: u32,
        name: &str,
        vertex_entry_point: &str,
        fragment_source: String,
        fragment_entry_point: &str,
    ) -> Self {
        let vertex_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Vertex shader for default mesh"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/model_vertex.wgsl").into()),
        });
        let fragment_label = format!("Fragment shader for {name}");
        let fragment_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(&fragment_label),
            source: wgpu::ShaderSource::Wgsl(fragment_source.into()),
        });

        let projection_bind_group_layout = device.create_bind_group_layout(&Projection::desc());

        let shading_uniforms = ShadingUniforms::new(device);
        let shading_bind_group_layout = device.create_bind_group_layout(&ShadingUniforms::desc());

        let render_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("Render pipeline layout for default mesh"),
                bind_group_layouts: &[
                    Some(&projection_bind_group_layout),
                    Some(&shading_bind_group_layout),
                ],
                immediate_size: 0,
            });

        let render_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(&format!("Render pipeline for {name}")),
            layout: Some(&render_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &vertex_shader,
                entry_point: Some(vertex_entry_point),
                buffers: &[
                    Some(MeshBuffer::desc()),
                    Some(Instances::<i32, i32>::desc()),
                ],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &fragment_shader,
                entry_point: Some(fragment_entry_point),
                targets: &[Some(wgpu::ColorTargetState {
                    format: texture_format,
                    blend: Some(wgpu::BlendState {
                        color: wgpu::BlendComponent::OVER,
                        alpha: wgpu::BlendComponent::OVER,
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: Some(wgpu::Face::Back),
                polygon_mode: wgpu::PolygonMode::Fill,
                unclipped_depth: false,
                conservative: false,
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::LessEqual),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState {
                count: sample_count,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            multiview_mask: None,
            cache: None,
        });

        Self {
            pipeline: render_pipeline,
            shading_uniforms,
        }
    }

    fn render<K, G>(
        &self,
        pass: &mut wgpu::RenderPass<'static>,
        projection: &Projection,
        part: &Part,
        instances: &Instances<K, G>,
        range: Range<u32>,
    ) {
        let Some(buffer) = &instances.instance_buffer else {
            return;
        };
        let Some(projection) = &projection.bind_group else {
            return;
        };

        pass.set_vertex_buffer(0, part.mesh.vertices.slice(..));
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, projection, &[]);
        pass.set_bind_group(1, &self.shading_uniforms.bind_group, &[]);
        pass.set_vertex_buffer(1, buffer.slice(..));
        pass.set_index_buffer(part.mesh.indices.slice(..), part.mesh.index_format);
        pass.draw_indexed(range, 0, instances.range());
    }
}

pub struct NoShadingMeshRenderingPipeline {
    pipeline: wgpu::RenderPipeline,
}

impl NoShadingMeshRenderingPipeline {
    pub fn new(
        device: &wgpu::Device,
        texture_format: wgpu::TextureFormat,
        sample_count: u32,
        mode: RenderingMode,
    ) -> Self {
        let vertex_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Vertex shader for default mesh without shading"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/model_vertex.wgsl").into()),
        });
        let fragment_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Fragment shader for default mesh"),
            source: wgpu::ShaderSource::Wgsl(
                format!(
                    "{}\n{}",
                    mode.output_wgsl(texture_format),
                    include_str!("../shaders/model_fragment_no_shading.wgsl")
                )
                .into(),
            ),
        });

        let projection_bind_group_layout = device.create_bind_group_layout(&Projection::desc());

        let render_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("Render pipeline layout for default mesh without shading"),
                bind_group_layouts: &[Some(&projection_bind_group_layout)],
                immediate_size: 0,
            });

        let render_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Render pipeline for default mesh without shading"),
            layout: Some(&render_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &vertex_shader,
                entry_point: Some("vs"),
                buffers: &[
                    Some(MeshBuffer::desc()),
                    Some(Instances::<i32, i32>::desc()),
                ],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &fragment_shader,
                entry_point: Some("fs"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: texture_format,
                    blend: Some(wgpu::BlendState {
                        color: wgpu::BlendComponent::OVER,
                        alpha: wgpu::BlendComponent::OVER,
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                polygon_mode: wgpu::PolygonMode::Fill,
                unclipped_depth: false,
                conservative: false,
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::LessEqual),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState {
                count: sample_count,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            multiview_mask: None,
            cache: None,
        });

        Self {
            pipeline: render_pipeline,
        }
    }

    fn render<K, G>(
        &self,
        pass: &mut wgpu::RenderPass<'static>,
        projection: &Projection,
        part: &Part,
        instances: &Instances<K, G>,
        range: Range<u32>,
    ) {
        let Some(buffer) = &instances.instance_buffer else {
            return;
        };
        let Some(projection) = &projection.bind_group else {
            return;
        };

        pass.set_vertex_buffer(0, part.mesh.vertices.slice(..));
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, projection, &[]);
        pass.set_vertex_buffer(1, buffer.slice(..));
        pass.set_index_buffer(part.mesh.indices.slice(..), part.mesh.index_format);
        pass.draw_indexed(range, 0, instances.range());
    }
}

pub struct EdgeRenderingPipeline {
    pipeline: wgpu::RenderPipeline,
}

impl EdgeRenderingPipeline {
    pub fn new(
        device: &wgpu::Device,
        texture_format: wgpu::TextureFormat,
        sample_count: u32,
        mode: RenderingMode,
    ) -> Self {
        let vertex_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Vertex shader for edges"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/edge_vertex.wgsl").into()),
        });
        let fragment_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Fragment shader for edges"),
            source: wgpu::ShaderSource::Wgsl(
                format!(
                    "{}\n{}",
                    mode.output_wgsl(texture_format),
                    include_str!("../shaders/edge_fragment.wgsl")
                )
                .into(),
            ),
        });

        let projection_bind_group_layout = device.create_bind_group_layout(&Projection::desc());

        let render_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("Render pipeline layout for edges"),
                bind_group_layouts: &[Some(&projection_bind_group_layout)],
                immediate_size: 0,
            });

        let render_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Render pipeline for edges"),
            layout: Some(&render_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &vertex_shader,
                entry_point: Some("vs"),
                buffers: &[
                    Some(EdgeBuffer::desc()),
                    Some(Instances::<i32, i32>::desc()),
                ],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &fragment_shader,
                entry_point: Some("fs"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: texture_format,
                    blend: Some(wgpu::BlendState {
                        color: wgpu::BlendComponent::REPLACE,
                        alpha: wgpu::BlendComponent::REPLACE,
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::LineList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                polygon_mode: wgpu::PolygonMode::Fill,
                unclipped_depth: false,
                conservative: false,
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::LessEqual),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState {
                count: sample_count,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            multiview_mask: None,
            cache: None,
        });

        Self {
            pipeline: render_pipeline,
        }
    }

    fn render<K, G>(
        &self,
        pass: &mut wgpu::RenderPass<'static>,
        projection: &Projection,
        part: &Part,
        instances: &Instances<K, G>,
    ) -> bool {
        let Some(projection) = &projection.bind_group else {
            return false;
        };

        let Some(instance_buffer) = &instances.instance_buffer else {
            return false;
        };

        let Some(edges) = &part.edges else {
            return false;
        };

        pass.set_vertex_buffer(0, edges.vertices.slice(..));
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, projection, &[]);
        pass.set_vertex_buffer(1, instance_buffer.slice(..));
        pass.set_index_buffer(edges.indices.slice(..), edges.index_format);
        pass.draw_indexed(edges.range.clone(), 0, instances.range());
        true
    }
}

pub struct OptionalEdgeRenderingPipeline {
    pipeline: wgpu::RenderPipeline,
}

impl OptionalEdgeRenderingPipeline {
    pub fn new(
        device: &wgpu::Device,
        texture_format: wgpu::TextureFormat,
        sample_count: u32,
        mode: RenderingMode,
    ) -> Self {
        let vertex_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Vertex shader for optional edges"),
            source: wgpu::ShaderSource::Wgsl(
                include_str!("../shaders/optional_edge_vertex.wgsl").into(),
            ),
        });
        let fragment_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Fragment shader for optional edges"),
            source: wgpu::ShaderSource::Wgsl(
                format!(
                    "{}\n{}",
                    mode.output_wgsl(texture_format),
                    include_str!("../shaders/optional_edge_fragment.wgsl")
                )
                .into(),
            ),
        });

        let projection_bind_group_layout = device.create_bind_group_layout(&Projection::desc());

        let render_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("Render pipeline layout for optional edges"),
                bind_group_layouts: &[Some(&projection_bind_group_layout)],
                immediate_size: 0,
            });

        let render_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Render pipeline for optional edges"),
            layout: Some(&render_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &vertex_shader,
                entry_point: Some("vs"),
                buffers: &[
                    Some(OptionalEdgeBuffer::desc()),
                    Some(Instances::<i32, i32>::desc()),
                ],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &fragment_shader,
                entry_point: Some("fs"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: texture_format,
                    blend: Some(wgpu::BlendState {
                        color: wgpu::BlendComponent::REPLACE,
                        alpha: wgpu::BlendComponent::REPLACE,
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::LineList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                polygon_mode: wgpu::PolygonMode::Fill,
                unclipped_depth: false,
                conservative: false,
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::LessEqual),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState {
                count: sample_count,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            multiview_mask: None,
            cache: None,
        });

        Self {
            pipeline: render_pipeline,
        }
    }

    fn render<K, G>(
        &self,
        pass: &mut wgpu::RenderPass<'static>,
        projection: &Projection,
        part: &Part,
        instances: &Instances<K, G>,
    ) -> bool {
        let Some(projection) = &projection.bind_group else {
            return false;
        };

        let Some(optional_edges) = &part.optional_edges else {
            return false;
        };

        let Some(instance_buffer) = &instances.instance_buffer else {
            return false;
        };

        pass.set_vertex_buffer(0, optional_edges.vertices.slice(..));
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, projection, &[]);
        pass.set_vertex_buffer(1, instance_buffer.slice(..));
        pass.draw(optional_edges.range.clone(), instances.range());
        true
    }
}

pub struct ObjectSelectionRenderingPipeline {
    pipeline: wgpu::RenderPipeline,

    framebuffer_size: u32,

    framebuffer_texture: wgpu::Texture,
    framebuffer_texture_view: wgpu::TextureView,

    _depth_texture: wgpu::Texture,
    depth_texture_view: wgpu::TextureView,

    output_buffer: wgpu::Buffer,
}

impl ObjectSelectionRenderingPipeline {
    pub fn new(device: &wgpu::Device, framebuffer_size: u32) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Vertex shader for object selection"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/selection.wgsl").into()),
        });

        let projection_bind_group_layout = device.create_bind_group_layout(&Projection::desc());

        let render_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("Render pipeline layout for object selection"),
                bind_group_layouts: &[Some(&projection_bind_group_layout)],
                immediate_size: 0,
            });

        let render_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Render pipeline for object selection"),
            layout: Some(&render_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                buffers: &[Some(MeshBuffer::desc()), Some(SelectionInstances::desc())],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::R32Uint,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                polygon_mode: wgpu::PolygonMode::Fill,
                unclipped_depth: false,
                conservative: false,
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::LessEqual),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState {
                count: 1,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            multiview_mask: None,
            cache: None,
        });

        let framebuffer_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Framebuffer texture for object selection"),
            format: wgpu::TextureFormat::R32Uint,
            dimension: wgpu::TextureDimension::D2,
            size: wgpu::Extent3d {
                width: framebuffer_size,
                height: framebuffer_size,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });

        let framebuffer_texture_view =
            framebuffer_texture.create_view(&TextureViewDescriptor::default());

        let depth_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Depth texture for object selection"),
            format: wgpu::TextureFormat::Depth32Float,
            dimension: wgpu::TextureDimension::D2,
            size: wgpu::Extent3d {
                width: framebuffer_size,
                height: framebuffer_size,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });

        let depth_texture_view = depth_texture.create_view(&TextureViewDescriptor::default());

        let output_buffer_size = (std::mem::size_of::<u32>() as u32
            * framebuffer_size
            * framebuffer_size) as wgpu::BufferAddress;
        let output_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Object selection buffer"),
            size: output_buffer_size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        Self {
            pipeline: render_pipeline,

            framebuffer_size,

            framebuffer_texture,
            framebuffer_texture_view,
            _depth_texture: depth_texture,
            depth_texture_view,

            output_buffer,
        }
    }

    pub fn render_part(
        &self,
        pass: &mut wgpu::RenderPass<'static>,
        projection: &Projection,
        part: &Part,
        instances: &SelectionInstances,
        range: Range<u32>,
    ) {
        if instances.range().is_empty() {
            return;
        }
        let Some(projection) = &projection.bind_group else {
            return;
        };

        pass.set_vertex_buffer(0, part.mesh.vertices.slice(..));
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, projection, &[]);
        pass.set_vertex_buffer(1, instances.instance_buffer.slice(..));
        pass.set_index_buffer(part.mesh.indices.slice(..), part.mesh.index_format);
        pass.draw_indexed(range, 0, instances.range());
    }

    pub fn render_display_list<G, K: Clone>(
        &self,
        pass: &mut wgpu::RenderPass<'static>,
        projection: &Projection,
        part_querier: &dyn PartQuerier<G>,
        display_list: &SelectionDisplayList<G, K>,
    ) -> u32 {
        let mut draws = 0;

        for (group, instances) in display_list.iter() {
            if let Some(part) = part_querier.get(group) {
                self.render_part(pass, projection, part, instances, 0..part.mesh.index_length);
                draws += 1;
            }
        }

        draws
    }
}

pub trait ObjectSelectionRenderingOp {
    fn render(&self, projection: &Projection, pass: &mut wgpu::RenderPass<'static>);
}

pub trait ObjectSelectionTestOp {
    type Result;

    fn test(&self, ids: impl Iterator<Item = u32> + 'static) -> Option<Self::Result>;
}

pub trait ObjectSelectionOp: ObjectSelectionRenderingOp + ObjectSelectionTestOp {}
impl<T> ObjectSelectionOp for T where T: ObjectSelectionRenderingOp + ObjectSelectionTestOp {}

pub struct DisplayListObjectSelectionOp<'ctx, G, K> {
    pipeline: &'ctx ObjectSelectionRenderingPipeline,
    part_querier: &'ctx dyn PartQuerier<G>,
    display_list: SelectionDisplayList<G, K>,
}

impl<'ctx, G, K> DisplayListObjectSelectionOp<'ctx, G, K> {
    pub fn new(
        pipeline_manager: &'ctx RenderingPipelineManager,
        part_querier: &'ctx impl PartQuerier<G>,
        display_list: SelectionDisplayList<G, K>,
    ) -> Self {
        Self {
            pipeline: &pipeline_manager.object_selection,
            part_querier,
            display_list,
        }
    }
}

impl<'ctx, G, K: Clone + Eq + PartialEq + Hash> ObjectSelectionRenderingOp
    for DisplayListObjectSelectionOp<'ctx, G, K>
{
    fn render(&self, projection: &Projection, pass: &mut wgpu::RenderPass<'static>) {
        self.pipeline
            .render_display_list(pass, projection, self.part_querier, &self.display_list);
    }
}

impl<'ctx, G, K: Clone + Eq + PartialEq + Hash> ObjectSelectionTestOp
    for DisplayListObjectSelectionOp<'ctx, G, K>
{
    type Result = HashSet<K>;

    fn test(&self, ids: impl Iterator<Item = u32> + 'static) -> Option<Self::Result> {
        let result: HashSet<K> = self.display_list.get_matches(ids).collect();

        Some(result)
    }
}

pub struct RenderingPipelineManager {
    mode: RenderingMode,
    mesh_default: DefaultMeshRenderingPipeline,
    mesh_particles: Option<DefaultMeshRenderingPipeline>,
    mesh_no_shading: NoShadingMeshRenderingPipeline,
    edge: EdgeRenderingPipeline,
    optional_edge: OptionalEdgeRenderingPipeline,
    object_selection: ObjectSelectionRenderingPipeline,

    single_part_instance_buffer: Entity<Instances<i32, i32>>,
}

impl RenderingPipelineManager {
    pub fn new(
        device: &wgpu::Device,
        render_texture_format: wgpu::TextureFormat,
        sample_count: u32,
        mode: RenderingMode,
    ) -> Self {
        let mut single_part_instance_buffer = Entity::new(Instances::new(0));
        single_part_instance_buffer.mutate(InstanceOps::Insert {
            key: 0,
            matrix: Matrix4::identity(),
            color: Vector4::new(0.0, 0.0, 0.0, 0.0),
            edge_color: Vector4::new(0.0, 0.0, 0.0, 0.0),
            material: ShadingMaterial::default(),
        });

        Self {
            mode,
            mesh_default: DefaultMeshRenderingPipeline::new(
                device,
                render_texture_format,
                sample_count,
                mode,
            ),
            mesh_particles: (mode == RenderingMode::Standard).then(|| {
                DefaultMeshRenderingPipeline::new_particles(
                    device,
                    render_texture_format,
                    sample_count,
                )
            }),
            mesh_no_shading: NoShadingMeshRenderingPipeline::new(
                device,
                render_texture_format,
                sample_count,
                mode,
            ),
            edge: EdgeRenderingPipeline::new(device, render_texture_format, sample_count, mode),
            optional_edge: OptionalEdgeRenderingPipeline::new(
                device,
                render_texture_format,
                sample_count,
                mode,
            ),
            object_selection: ObjectSelectionRenderingPipeline::new(
                device,
                DEFAULT_OBJECT_SELECTION_FRAMEBUFFER_SIZE,
            ),
            single_part_instance_buffer,
        }
    }

    pub fn mode(&self) -> RenderingMode {
        self.mode
    }

    fn mesh_for(&self, path: ShaderPath) -> &DefaultMeshRenderingPipeline {
        match path {
            ShaderPath::Particles => self.mesh_particles.as_ref().unwrap_or(&self.mesh_default),
            ShaderPath::Standard => &self.mesh_default,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_single_part(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pass: &mut wgpu::RenderPass<'static>,
        projection: &Projection,
        part: &Part,
        matrix: Matrix4,
        color: &Color,
    ) {
        self.single_part_instance_buffer
            .mutate(InstanceOps::Update {
                key: 0,
                matrix,
                color: color.color.into(),
                edge_color: color.edge.into(),
                material: ShadingMaterial::of(color),
            });
        self.single_part_instance_buffer.update(device, queue);
        let path = ShadingMaterial::of(color).shader_path();

        if !color.is_translucent() {
            if let Some(range) = &part.mesh.uncolored_range {
                self.mesh_for(path).render(
                    pass,
                    projection,
                    part,
                    &*self.single_part_instance_buffer,
                    range.clone(),
                );
            }
            if let Some(range) = &part.mesh.uncolored_without_bfc_range {
                self.mesh_no_shading.render(
                    pass,
                    projection,
                    part,
                    &*self.single_part_instance_buffer,
                    range.clone(),
                );
            }
        }

        if let Some(range) = &part.mesh.colored_opaque_range {
            self.mesh_default.render(
                pass,
                projection,
                part,
                &*self.single_part_instance_buffer,
                range.clone(),
            );
        }
        if let Some(range) = &part.mesh.colored_opaque_without_bfc_range {
            self.mesh_no_shading.render(
                pass,
                projection,
                part,
                &*self.single_part_instance_buffer,
                range.clone(),
            );
        }

        if color.is_translucent() {
            if let Some(range) = &part.mesh.uncolored_range {
                self.mesh_for(path).render(
                    pass,
                    projection,
                    part,
                    &*self.single_part_instance_buffer,
                    range.clone(),
                );
            }
            if let Some(range) = &part.mesh.uncolored_without_bfc_range {
                self.mesh_no_shading.render(
                    pass,
                    projection,
                    part,
                    &*self.single_part_instance_buffer,
                    range.clone(),
                );
            }
        }

        self.edge
            .render(pass, projection, part, &*self.single_part_instance_buffer);
        self.optional_edge
            .render(pass, projection, part, &*self.single_part_instance_buffer);
    }

    pub fn render<K: Clone + Eq + PartialEq + Hash, G: Display>(
        &self,
        pass: &mut wgpu::RenderPass<'static>,
        projection: &Projection,
        part_querier: &impl PartQuerier<G>,
        display_list: &DisplayList<K, G>,
    ) -> u32 {
        let mut draws = 0;

        // Render opaque items first
        for (group, is_translucent, path, instances) in display_list.iter_with_shader_path() {
            if instances.is_empty() {
                continue;
            }

            if let Some(part) = part_querier.get(group) {
                if let Some(range) = &part.mesh.colored_opaque_range {
                    self.mesh_default
                        .render(pass, projection, part, instances, range.clone());
                    draws += 1;
                }
                if let Some(range) = &part.mesh.colored_opaque_without_bfc_range {
                    self.mesh_no_shading
                        .render(pass, projection, part, instances, range.clone());
                    draws += 1;
                }
                if !is_translucent {
                    if let Some(range) = &part.mesh.uncolored_range {
                        self.mesh_for(path).render(
                            pass,
                            projection,
                            part,
                            instances,
                            range.clone(),
                        );
                        draws += 1;
                    }
                    if let Some(range) = &part.mesh.uncolored_without_bfc_range {
                        self.mesh_no_shading.render(
                            pass,
                            projection,
                            part,
                            instances,
                            range.clone(),
                        );
                        draws += 1;
                    }
                    if self.edge.render(pass, projection, part, instances) {
                        draws += 1;
                    }

                    if self.optional_edge.render(pass, projection, part, instances) {
                        draws += 1;
                    }
                }
            }
        }
        // Then translucent items
        for (group, is_translucent, path, instances) in display_list.iter_with_shader_path() {
            if instances.is_empty() {
                continue;
            }

            if let Some(part) = part_querier.get(group) {
                if let Some(range) = &part.mesh.colored_translucent_range {
                    self.mesh_default
                        .render(pass, projection, part, instances, range.clone());
                    draws += 1;
                }
                if let Some(range) = &part.mesh.colored_translucent_without_bfc_range {
                    self.mesh_no_shading
                        .render(pass, projection, part, instances, range.clone());
                    draws += 1;
                }
                if is_translucent {
                    if let Some(range) = &part.mesh.uncolored_range {
                        self.mesh_for(path).render(
                            pass,
                            projection,
                            part,
                            instances,
                            range.clone(),
                        );
                        draws += 1;
                    }
                    if let Some(range) = &part.mesh.uncolored_without_bfc_range {
                        self.mesh_no_shading.render(
                            pass,
                            projection,
                            part,
                            instances,
                            range.clone(),
                        );
                        draws += 1;
                    }
                    if self.edge.render(pass, projection, part, instances) {
                        draws += 1;
                    }
                    if self.optional_edge.render(pass, projection, part, instances) {
                        draws += 1;
                    }
                }
            }
        }

        draws
    }

    pub async fn select_objects_multiple_ops<'ctx>(
        &'ctx self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        projection: &'ctx Projection,
        selection: ObjectSelection,
        ops: impl Iterator<Item = Box<&dyn ObjectSelectionRenderingOp>>,
    ) -> Result<HashSet<u32>, error::ObjectSelectionError> {
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("Command encoder for object selection pass"),
        });

        let mut render_pass = encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Render pass for object selection"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.object_selection.framebuffer_texture_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 1.0,
                            g: 1.0,
                            b: 1.0,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &self.object_selection.depth_texture_view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                occlusion_query_set: None,
                timestamp_writes: None,
                multiview_mask: None,
            })
            .forget_lifetime();

        for op in ops {
            op.render(projection, &mut render_pass);
        }
        drop(render_pass);

        let framebuffer_size = self.object_selection.framebuffer_size;
        let bytes_per_row = std::mem::size_of::<u32>() as u32 * framebuffer_size;

        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                aspect: wgpu::TextureAspect::All,
                texture: &self.object_selection.framebuffer_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &self.object_selection.output_buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(
                        std::mem::size_of::<u32>() as u32 * self.object_selection.framebuffer_size,
                    ),
                    rows_per_image: Some(self.object_selection.framebuffer_size),
                },
            },
            wgpu::Extent3d {
                width: self.object_selection.framebuffer_size,
                height: self.object_selection.framebuffer_size,
                depth_or_array_layers: 1,
            },
        );

        queue.submit(std::iter::once(encoder.finish()));

        let matches = {
            let buffer_slice = self.object_selection.output_buffer.slice(..);

            let (tx, rx) = futures_intrusive::channel::shared::oneshot_channel();
            buffer_slice.map_async(wgpu::MapMode::Read, move |result| {
                tx.send(result).unwrap();
            });
            device
                .poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: None,
                })
                .expect("Polling from GPU failed");
            rx.receive().await.unwrap()?;

            let (x, y, mut w, mut h) = match selection {
                ObjectSelection::Point(point) => (
                    (point.x * framebuffer_size as f32) as usize,
                    (point.y * framebuffer_size as f32) as usize,
                    1,
                    1,
                ),
                ObjectSelection::Range(bbox) => (
                    (bbox.min.x * framebuffer_size as f32) as usize,
                    (bbox.min.y * framebuffer_size as f32) as usize,
                    (bbox.len_x() * framebuffer_size as f32) as usize,
                    (bbox.len_y() * framebuffer_size as f32) as usize,
                ),
            };

            if w == 0 {
                w = 1;
            }
            if h == 0 {
                h = 1;
            }

            let slice = buffer_slice.get_mapped_range()?;
            let chunks = slice.chunks(bytes_per_row as usize);

            let mut matches = HashSet::new();

            for (i, row) in chunks.enumerate() {
                if i >= y && i < y + h {
                    for (j, chunk) in row.chunks(4).enumerate() {
                        if j >= x && j < x + w && chunk != [0, 0, 0, 0] {
                            let instance_id: u32 = (chunk[0] as u32)
                                | ((chunk[1] as u32) << 8)
                                | ((chunk[2] as u32) << 16)
                                | ((chunk[3] as u32) << 24);
                            matches.insert(instance_id);
                        }
                    }
                }
            }

            drop(slice);
            self.object_selection.output_buffer.unmap();

            matches
        };

        Ok(matches)
    }

    pub async fn select_objects_single_op<'ctx, K, OP>(
        &'ctx self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        projection: &'ctx Projection,
        selection: ObjectSelection,
        op: &OP,
    ) -> Result<Option<K>, error::ObjectSelectionError>
    where
        OP: ObjectSelectionOp<Result = K>,
    {
        let casted = op as &dyn ObjectSelectionRenderingOp;

        let matches = self
            .select_objects_multiple_ops(
                device,
                queue,
                projection,
                selection,
                std::iter::once(Box::new(casted)),
            )
            .await?;

        Ok(op.test(matches.into_iter()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn validate(name: &str, source: &str) {
        let module = naga::front::wgsl::parse_str(source)
            .unwrap_or_else(|e| panic!("{name} parses: {}", e.emit_to_string(source)));
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .unwrap_or_else(|e| panic!("{name} validates: {e:?}"));
    }

    #[test]
    fn scene_shaders_validate_in_every_mode() {
        for mode in [RenderingMode::Standard, RenderingMode::LowSpec] {
            for format in [
                wgpu::TextureFormat::Rgba8UnormSrgb,
                wgpu::TextureFormat::Bgra8Unorm,
                wgpu::TextureFormat::Rgba16Float,
            ] {
                let output = mode.output_wgsl(format);
                let mesh = match mode {
                    RenderingMode::Standard => include_str!("../shaders/model_fragment_pbr.wgsl"),
                    RenderingMode::LowSpec => {
                        include_str!("../shaders/model_fragment_lowspec.wgsl")
                    }
                };
                for (name, fragment) in [
                    ("mesh", mesh),
                    (
                        "no shading",
                        include_str!("../shaders/model_fragment_no_shading.wgsl"),
                    ),
                    ("edge", include_str!("../shaders/edge_fragment.wgsl")),
                    (
                        "optional edge",
                        include_str!("../shaders/optional_edge_fragment.wgsl"),
                    ),
                ] {
                    validate(
                        &format!("{mode:?} {format:?} {name}"),
                        &format!("{output}\n{fragment}"),
                    );
                }
            }
        }
    }

    #[test]
    fn low_spec_encodes_srgb_only_for_unorm_targets() {
        let srgb = RenderingMode::LowSpec.output_wgsl(wgpu::TextureFormat::Bgra8UnormSrgb);
        assert!(srgb.contains("DIRECT_OUTPUT_ENCODE_SRGB: bool = false"));
        let unorm = RenderingMode::LowSpec.output_wgsl(wgpu::TextureFormat::Bgra8Unorm);
        assert!(unorm.contains("DIRECT_OUTPUT_ENCODE_SRGB: bool = true"));
        assert!(RenderingMode::Standard.needs_post_processing());
        assert!(!RenderingMode::LowSpec.needs_post_processing());
    }
}
