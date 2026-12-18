//! Scene render targets and the post-processing chain.
//!
//! The scene pipelines in [`crate::pipeline`] output *linear, un-tone-mapped* color. The
//! intended frame layout is:
//!
//! 1. Render the scene into a [`SceneTarget`] (an HDR color target with optional MSAA and a
//!    depth buffer), cleared with [`SceneTarget::CLEAR_COLOR`]. Fragment shaders write
//!    premultiplied linear color through `encodeSceneColor()` ([`SCENE_COLOR_WGSL`]), a
//!    reversible tone map that keeps MSAA resolve and blending well-behaved.
//! 2. Call [`PostProcessor::apply`] with the resolved scene view and the application's output
//!    view (a swapchain image, an offscreen texture, ...).
//!
//! The post processor runs a chain of [`PostProcessEffect`]s in the scene's color space, then
//! a final [`ToneMapper`] stage that applies exposure, tone mapping and the background and
//! writes to the output format. Applications own the encoder, the targets and the order of
//! passes; they can add their own effects, either by implementing [`PostProcessEffect`] or by
//! supplying a WGSL fragment shader to [`FullscreenEffect`]. Built-in effects: [`Bloom`].

mod bloom;

use std::{any::Any, borrow::Cow};

use bytemuck::{Pod, Zeroable};

pub use bloom::{Bloom, BloomSettings};

const COMMON_SHADER: &str = include_str!("../shaders/postprocess_common.wgsl");
const TONE_MAPPING_SHADER: &str = include_str!("../shaders/tone_mapping.wgsl");

/// WGSL defining `encodeSceneColor(vec4<f32>) -> vec4<f32>`. Custom pipelines drawing into a
/// [`SceneTarget`] must pass their premultiplied linear output through it.
pub const SCENE_COLOR_WGSL: &str = include_str!("../shaders/scene_color.wgsl");

/// Preferred scene color format: linear half float, so lighting above 1.0 survives until
/// tone mapping.
pub const HDR_SCENE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

/// Fallback scene format for adapters that cannot render to [`HDR_SCENE_FORMAT`] (e.g. WebGL2
/// without `EXT_color_buffer_float`). Values are clamped to [0, 1] but sRGB storage keeps
/// enough precision in dark tones.
pub const LDR_SCENE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

/// Picks the best scene color format the adapter can render, blend, multisample with
/// `sample_count` and sample from.
pub fn select_scene_format(adapter: &wgpu::Adapter, sample_count: u32) -> wgpu::TextureFormat {
    if is_scene_format_supported(adapter, HDR_SCENE_FORMAT, sample_count) {
        HDR_SCENE_FORMAT
    } else {
        LDR_SCENE_FORMAT
    }
}

/// Returns whether `format` can be used as a [`SceneTarget`] format on `adapter`.
pub fn is_scene_format_supported(
    adapter: &wgpu::Adapter,
    format: wgpu::TextureFormat,
    sample_count: u32,
) -> bool {
    use wgpu::TextureFormatFeatureFlags as F;

    let features = adapter.get_texture_format_features(format);
    let usages = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
    if !features.allowed_usages.contains(usages)
        || !features.flags.contains(F::BLENDABLE | F::FILTERABLE)
    {
        return false;
    }
    sample_count <= 1
        || (features.flags.sample_count_supported(sample_count)
            && features.flags.contains(F::MULTISAMPLE_RESOLVE))
}

/// Returns the sample count to use for a [`SceneTarget`] with the given color and depth
/// formats: `preferred` if every format supports it on `device`, otherwise 1 (no MSAA).
///
/// Counts other than 1 and 4 are adapter-specific; they are only usable when the device was
/// created with [`wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES`] (see
/// [`crate::util::request_device`]) or on downlevel backends, which report actual support.
pub fn select_sample_count(
    adapter: &wgpu::Adapter,
    device: &wgpu::Device,
    formats: &[wgpu::TextureFormat],
    preferred: u32,
) -> u32 {
    let adapter_specific = device
        .features()
        .contains(wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES)
        || !adapter
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::WEBGPU_TEXTURE_FORMAT_SUPPORT);
    let supports = |count: u32| {
        formats.iter().all(|format| {
            let flags = if adapter_specific {
                adapter.get_texture_format_features(*format).flags
            } else {
                format.guaranteed_format_features(device.features()).flags
            };
            flags.sample_count_supported(count)
        })
    };
    if preferred > 1 && supports(preferred) {
        preferred
    } else {
        1
    }
}

/// Parameters of a [`SceneTarget`].
#[derive(Clone, Copy, Debug)]
pub struct SceneTargetDescriptor<'a> {
    pub label: Option<&'a str>,
    pub width: u32,
    pub height: u32,
    pub format: wgpu::TextureFormat,
    pub sample_count: u32,
    /// `None` to manage depth yourself.
    pub depth_format: Option<wgpu::TextureFormat>,
    /// Don't allocate the resolved color texture: the target only provides MSAA color and
    /// depth, and passes are begun with [`SceneTarget::begin_pass_into`] on a view owned by
    /// the application (typically the swapchain image in
    /// [`RenderingMode::LowSpec`](crate::pipeline::RenderingMode::LowSpec)).
    pub external_output: bool,
}

impl SceneTargetDescriptor<'_> {
    pub const DEFAULT_DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;
}

/// Color (+ optional MSAA and depth) target the scene pipelines render into.
///
/// The resolved color texture is created with `TEXTURE_BINDING | RENDER_ATTACHMENT |
/// COPY_SRC`, so it can feed a [`PostProcessor`], other passes, or be read back.
pub struct SceneTarget {
    label: Option<String>,
    format: wgpu::TextureFormat,
    sample_count: u32,
    depth_format: Option<wgpu::TextureFormat>,
    clear_color: wgpu::Color,
    size: (u32, u32),

    // None with `external_output`.
    color: Option<(wgpu::Texture, wgpu::TextureView)>,
    multisampled: Option<(wgpu::Texture, wgpu::TextureView)>,
    depth: Option<(wgpu::Texture, wgpu::TextureView)>,
}

impl SceneTarget {
    /// Default clear color for scene passes. The tone mapping stage expects coverage in alpha
    /// and composites the background itself.
    pub const CLEAR_COLOR: wgpu::Color = wgpu::Color::TRANSPARENT;

    pub fn new(device: &wgpu::Device, desc: &SceneTargetDescriptor) -> Self {
        let (color, multisampled, depth) = Self::create_textures(device, desc);
        Self {
            label: desc.label.map(str::to_owned),
            format: desc.format,
            sample_count: desc.sample_count,
            depth_format: desc.depth_format,
            clear_color: Self::CLEAR_COLOR,
            size: (desc.width.max(1), desc.height.max(1)),
            color,
            multisampled,
            depth,
        }
    }

    /// Color the passes begun by this target clear to. Keep the default
    /// ([`Self::CLEAR_COLOR`]) when a [`PostProcessor`] follows; set the background color
    /// (premultiplied, linear for sRGB formats) when the scene is the final image
    /// ([`RenderingMode::LowSpec`](crate::pipeline::RenderingMode::LowSpec)).
    pub fn set_clear_color(&mut self, color: wgpu::Color) {
        self.clear_color = color;
    }

    pub fn clear_color(&self) -> wgpu::Color {
        self.clear_color
    }

    #[allow(clippy::type_complexity)]
    fn create_textures(
        device: &wgpu::Device,
        desc: &SceneTargetDescriptor,
    ) -> (
        Option<(wgpu::Texture, wgpu::TextureView)>,
        Option<(wgpu::Texture, wgpu::TextureView)>,
        Option<(wgpu::Texture, wgpu::TextureView)>,
    ) {
        let size = wgpu::Extent3d {
            width: desc.width.max(1),
            height: desc.height.max(1),
            depth_or_array_layers: 1,
        };
        let create = |sample_count, format, usage| {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: desc.label,
                size,
                mip_level_count: 1,
                sample_count,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
            let view = texture.create_view(&Default::default());
            (texture, view)
        };

        let color = (!desc.external_output).then(|| {
            create(
                1,
                desc.format,
                wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
            )
        });
        let multisampled = (desc.sample_count > 1).then(|| {
            create(
                desc.sample_count,
                desc.format,
                wgpu::TextureUsages::RENDER_ATTACHMENT,
            )
        });
        let depth = desc.depth_format.map(|format| {
            create(
                desc.sample_count,
                format,
                wgpu::TextureUsages::RENDER_ATTACHMENT,
            )
        });
        (color, multisampled, depth)
    }

    /// Recreates the textures if the size changed.
    pub fn resize(&mut self, device: &wgpu::Device, width: u32, height: u32) {
        if self.width() == width.max(1) && self.height() == height.max(1) {
            return;
        }
        let (color, multisampled, depth) = Self::create_textures(
            device,
            &SceneTargetDescriptor {
                label: self.label.as_deref(),
                width,
                height,
                format: self.format,
                sample_count: self.sample_count,
                depth_format: self.depth_format,
                external_output: self.color.is_none(),
            },
        );
        self.size = (width.max(1), height.max(1));
        self.color = color;
        self.multisampled = multisampled;
        self.depth = depth;
    }

    pub fn format(&self) -> wgpu::TextureFormat {
        self.format
    }

    pub fn sample_count(&self) -> u32 {
        self.sample_count
    }

    pub fn depth_format(&self) -> Option<wgpu::TextureFormat> {
        self.depth_format
    }

    pub fn width(&self) -> u32 {
        self.size.0
    }

    pub fn height(&self) -> u32 {
        self.size.1
    }

    /// Single-sampled (resolved) scene color; the input for post-processing.
    ///
    /// # Panics
    ///
    /// If the target was created with `external_output`.
    pub fn texture(&self) -> &wgpu::Texture {
        &self.owned_color().0
    }

    /// View of [`Self::texture`].
    ///
    /// # Panics
    ///
    /// If the target was created with `external_output`.
    pub fn view(&self) -> &wgpu::TextureView {
        &self.owned_color().1
    }

    fn owned_color(&self) -> &(wgpu::Texture, wgpu::TextureView) {
        self.color
            .as_ref()
            .expect("scene target was created with `external_output`; it has no color texture")
    }

    pub fn depth_view(&self) -> Option<&wgpu::TextureView> {
        self.depth.as_ref().map(|(_, view)| view)
    }

    /// Color attachment that renders into the scene (through MSAA if enabled).
    ///
    /// # Panics
    ///
    /// If the target was created with `external_output`; use
    /// [`Self::color_attachment_into`].
    pub fn color_attachment(
        &self,
        load: wgpu::LoadOp<wgpu::Color>,
    ) -> wgpu::RenderPassColorAttachment<'_> {
        self.color_attachment_into(&self.owned_color().1, load)
    }

    /// Color attachment that renders into `output` (resolving MSAA into it if enabled).
    /// `output` must have this target's size and format.
    pub fn color_attachment_into<'a>(
        &'a self,
        output: &'a wgpu::TextureView,
        load: wgpu::LoadOp<wgpu::Color>,
    ) -> wgpu::RenderPassColorAttachment<'a> {
        let (view, resolve_target) = match &self.multisampled {
            Some((_, msaa_view)) => (msaa_view, Some(output)),
            None => (output, None),
        };
        wgpu::RenderPassColorAttachment {
            view,
            resolve_target,
            ops: wgpu::Operations {
                load,
                store: wgpu::StoreOp::Store,
            },
            depth_slice: None,
        }
    }

    /// Depth attachment, if the target owns a depth buffer.
    pub fn depth_attachment(
        &self,
        load: wgpu::LoadOp<f32>,
    ) -> Option<wgpu::RenderPassDepthStencilAttachment<'_>> {
        self.depth_view()
            .map(|view| wgpu::RenderPassDepthStencilAttachment {
                view,
                depth_ops: Some(wgpu::Operations {
                    load,
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            })
    }

    /// Begins a scene pass that clears color to [`Self::clear_color`] and depth to 1.0.
    ///
    /// # Panics
    ///
    /// If the target was created with `external_output`; use [`Self::begin_pass_into`].
    pub fn begin_pass(&self, encoder: &mut wgpu::CommandEncoder) -> wgpu::RenderPass<'static> {
        self.begin_pass_into(encoder, &self.owned_color().1)
    }

    /// Like [`Self::begin_pass`], but the color ends up in `output` (e.g. the swapchain
    /// image), which must have this target's size and format.
    pub fn begin_pass_into(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        output: &wgpu::TextureView,
    ) -> wgpu::RenderPass<'static> {
        encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Scene pass"),
                color_attachments: &[Some(
                    self.color_attachment_into(output, wgpu::LoadOp::Clear(self.clear_color)),
                )],
                depth_stencil_attachment: self.depth_attachment(wgpu::LoadOp::Clear(1.0)),
                occlusion_query_set: None,
                timestamp_writes: None,
                multiview_mask: None,
            })
            .forget_lifetime()
    }
}

pub struct PostProcessIo<'a> {
    pub device: &'a wgpu::Device,
    pub queue: &'a wgpu::Queue,
    pub input: &'a wgpu::TextureView,
    pub output: &'a wgpu::TextureView,
    pub width: u32,
    pub height: u32,
}

pub trait PostProcessEffect: Any {
    fn enabled(&self) -> bool {
        true
    }

    fn apply(&mut self, encoder: &mut wgpu::CommandEncoder, io: &PostProcessIo);
}

pub struct FullscreenEffectDescriptor<'a> {
    pub label: Option<&'a str>,
    pub fragment_source: &'a str,
    pub fragment_entry_point: &'a str,
    pub target_format: wgpu::TextureFormat,
    pub uniform_size: Option<wgpu::BufferAddress>,
    pub blend: Option<wgpu::BlendState>,
}

pub struct FullscreenEffect {
    label: Option<String>,
    pipeline: wgpu::RenderPipeline,
    input_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    uniform: Option<(wgpu::Buffer, wgpu::BindGroup)>,
    enabled: bool,
    input_bind_group: Option<(wgpu::TextureView, wgpu::BindGroup)>,
}

impl FullscreenEffect {
    pub fn new(device: &wgpu::Device, desc: &FullscreenEffectDescriptor) -> Self {
        let source = format!("{COMMON_SHADER}\n{}", desc.fragment_source);
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: desc.label,
            source: wgpu::ShaderSource::Wgsl(Cow::Owned(source)),
        });

        let input_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: desc.label,
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let uniform = desc.uniform_size.map(|size| {
            let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: desc.label,
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(size),
                    },
                    count: None,
                }],
            });
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: desc.label,
                size,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: desc.label,
                layout: &layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buffer.as_entire_binding(),
                }],
            });
            (layout, buffer, bind_group)
        });

        let mut bind_group_layouts = vec![Some(&input_layout)];
        if let Some((layout, _, _)) = &uniform {
            bind_group_layouts.push(Some(layout));
        }
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: desc.label,
            bind_group_layouts: &bind_group_layouts,
            immediate_size: 0,
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: desc.label,
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_fullscreen"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some(desc.fragment_entry_point),
                targets: &[Some(wgpu::ColorTargetState {
                    format: desc.target_format,
                    blend: desc.blend,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: desc.label,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        Self {
            label: desc.label.map(str::to_owned),
            pipeline,
            input_layout,
            sampler,
            uniform: uniform.map(|(_, buffer, bind_group)| (buffer, bind_group)),
            enabled: true,
            input_bind_group: None,
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Uploads the uniform buffer declared with `uniform_size`.
    pub fn write_uniform(&self, queue: &wgpu::Queue, data: &[u8]) {
        if let Some((buffer, _)) = &self.uniform {
            queue.write_buffer(buffer, 0, data);
        }
    }

    pub fn draw(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        input: &wgpu::TextureView,
        output: &wgpu::TextureView,
        load: wgpu::LoadOp<wgpu::Color>,
    ) {
        if self
            .input_bind_group
            .as_ref()
            .is_none_or(|(view, _)| view != input)
        {
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: self.label.as_deref(),
                layout: &self.input_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(input),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                ],
            });
            self.input_bind_group = Some((input.clone(), bind_group));
        }
        let (_, input_bind_group) = self.input_bind_group.as_ref().unwrap();

        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: self.label.as_deref(),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: output,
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
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, input_bind_group, &[]);
        if let Some((_, bind_group)) = &self.uniform {
            pass.set_bind_group(1, bind_group, &[]);
        }
        pass.draw(0..3, 0..1);
    }
}

impl PostProcessEffect for FullscreenEffect {
    fn enabled(&self) -> bool {
        self.enabled
    }

    fn apply(&mut self, encoder: &mut wgpu::CommandEncoder, io: &PostProcessIo) {
        self.draw(
            io.device,
            encoder,
            io.input,
            io.output,
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        );
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToneMappingOperator {
    // Clamp exceeding value by 1.0
    None,
    Reinhard,
    AcesFilmic,
    #[default]
    PbrNeutral,
}

impl ToneMappingOperator {
    fn id(self) -> u32 {
        match self {
            Self::None => 0,
            Self::Reinhard => 1,
            Self::AcesFilmic => 2,
            Self::PbrNeutral => 3,
        }
    }
}

/// Brightness range of the tone mapper's output.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum DisplayRange {
    /// Standard dynamic range: output is limited to [0, 1], where 1 is the display's white.
    #[default]
    Sdr,
    /// High dynamic range, for linear extended-range outputs: an
    /// [`Rgba16Float`](wgpu::TextureFormat::Rgba16Float) swapchain, which wgpu presents as
    /// scRGB (Windows: DXGI / `VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT`), Metal EDR (macOS,
    /// iOS) or extended sRGB (Android). Both values are in the output's units, which depend
    /// on the platform: scRGB has 1.0 = 80 nits, while EDR and Android use 1.0 = SDR white.
    Hdr {
        /// Output value for diffuse white (scene value 1.0 after exposure). Everything below
        /// the highlights is scaled by this, so SDR content keeps its look at this brightness.
        paper_white: f32,
        /// Brightest output value. Highlights roll off towards it instead of towards
        /// `paper_white`. Clamped to at least `paper_white`.
        peak: f32,
    },
}

impl DisplayRange {
    /// HDR range from brightness in nits, for outputs where 1.0 means `reference_nits`
    /// (80 for scRGB; the SDR white level for EDR / Android).
    pub fn hdr_from_nits(paper_white_nits: f32, peak_nits: f32, reference_nits: f32) -> Self {
        Self::Hdr {
            paper_white: paper_white_nits / reference_nits,
            peak: peak_nits / reference_nits,
        }
    }

    /// (output scale for diffuse white, headroom above it).
    fn scale_and_headroom(self) -> (f32, f32) {
        match self {
            Self::Sdr => (1.0, 1.0),
            Self::Hdr { paper_white, peak } => {
                let paper_white = paper_white.max(f32::MIN_POSITIVE);
                (paper_white, (peak / paper_white).max(1.0))
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ToneMappingSettings {
    pub operator: ToneMappingOperator,
    pub exposure: f32,
    // encoded in sRGB.
    pub background: [f32; 4],
    /// SDR or HDR output. HDR only makes sense with a float output format; unorm outputs are
    /// always clamped to [0, 1].
    pub display_range: DisplayRange,
}

impl Default for ToneMappingSettings {
    fn default() -> Self {
        Self {
            operator: ToneMappingOperator::PbrNeutral,
            exposure: 1.0,
            background: [1.0, 1.0, 1.0, 0.0],
            display_range: DisplayRange::Sdr,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct ToneMappingUniforms {
    background: [f32; 4],
    exposure: f32,
    operator: u32,
    encode_srgb: u32,
    decode_input: u32,
    paper_white: f32,
    headroom: f32,
    _padding: [f32; 2],
}

pub struct ToneMapper {
    effect: FullscreenEffect,
    output_format: wgpu::TextureFormat,
    settings: ToneMappingSettings,
    // What the uniform buffer was last written with: (settings, decode_input).
    uploaded: Option<(ToneMappingSettings, bool)>,
}

impl ToneMapper {
    pub fn new(
        device: &wgpu::Device,
        output_format: wgpu::TextureFormat,
        settings: ToneMappingSettings,
    ) -> Self {
        let effect = FullscreenEffect::new(
            device,
            &FullscreenEffectDescriptor {
                label: Some("Tone mapping"),
                fragment_source: TONE_MAPPING_SHADER,
                fragment_entry_point: "fs_tone_mapping",
                target_format: output_format,
                uniform_size: Some(std::mem::size_of::<ToneMappingUniforms>() as _),
                blend: None,
            },
        );
        Self {
            effect,
            output_format,
            settings,
            uploaded: None,
        }
    }

    pub fn output_format(&self) -> wgpu::TextureFormat {
        self.output_format
    }

    pub fn settings(&self) -> &ToneMappingSettings {
        &self.settings
    }

    pub fn set_settings(&mut self, settings: ToneMappingSettings) {
        self.settings = settings;
    }

    pub fn draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        input: &wgpu::TextureView,
        input_is_scene: bool,
        output: &wgpu::TextureView,
    ) {
        if self.uploaded != Some((self.settings, input_is_scene)) {
            let encode_srgb = needs_srgb_encoding(self.output_format);
            // Unorm outputs can't hold anything above 1.0.
            let (paper_white, headroom) = if encode_srgb || !is_float(self.output_format) {
                (1.0, 1.0)
            } else {
                self.settings.display_range.scale_and_headroom()
            };
            let uniforms = ToneMappingUniforms {
                background: self.settings.background,
                exposure: self.settings.exposure,
                operator: self.settings.operator.id(),
                encode_srgb: u32::from(encode_srgb),
                decode_input: u32::from(input_is_scene),
                paper_white,
                headroom,
                _padding: [0.0; 2],
            };
            self.effect
                .write_uniform(queue, bytemuck::bytes_of(&uniforms));
            self.uploaded = Some((self.settings, input_is_scene));
        }
        self.effect.draw(
            device,
            encoder,
            input,
            output,
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        );
    }
}

fn is_float(format: wgpu::TextureFormat) -> bool {
    matches!(
        format,
        wgpu::TextureFormat::Rgba16Float
            | wgpu::TextureFormat::Rgba32Float
            | wgpu::TextureFormat::Rg11b10Ufloat
    )
}

pub(crate) fn needs_srgb_encoding(format: wgpu::TextureFormat) -> bool {
    matches!(
        format,
        wgpu::TextureFormat::Rgba8Unorm
            | wgpu::TextureFormat::Bgra8Unorm
            | wgpu::TextureFormat::Rgb10a2Unorm
            | wgpu::TextureFormat::Rgba16Unorm
    )
}

pub struct PostProcessor {
    intermediate_format: wgpu::TextureFormat,
    decode: FullscreenEffect,
    effects: Vec<Box<dyn PostProcessEffect>>,
    tone_mapper: ToneMapper,
    intermediates: Vec<(wgpu::Texture, wgpu::TextureView)>,
}

impl PostProcessor {
    pub fn new(
        device: &wgpu::Device,
        intermediate_format: wgpu::TextureFormat,
        output_format: wgpu::TextureFormat,
    ) -> Self {
        let decode = FullscreenEffect::new(
            device,
            &FullscreenEffectDescriptor {
                label: Some("Scene color decode"),
                fragment_source: "",
                fragment_entry_point: "fs_decode_scene",
                target_format: intermediate_format,
                uniform_size: None,
                blend: None,
            },
        );
        Self {
            intermediate_format,
            decode,
            effects: Vec::new(),
            tone_mapper: ToneMapper::new(device, output_format, Default::default()),
            intermediates: Vec::new(),
        }
    }

    pub fn intermediate_format(&self) -> wgpu::TextureFormat {
        self.intermediate_format
    }

    pub fn output_format(&self) -> wgpu::TextureFormat {
        self.tone_mapper.output_format()
    }

    pub fn push_effect(&mut self, effect: Box<dyn PostProcessEffect>) {
        self.effects.push(effect);
    }

    pub fn effect<T: PostProcessEffect>(&self) -> Option<&T> {
        self.effects
            .iter()
            .find_map(|e| (e.as_ref() as &dyn Any).downcast_ref())
    }

    pub fn effect_mut<T: PostProcessEffect>(&mut self) -> Option<&mut T> {
        self.effects
            .iter_mut()
            .find_map(|e| (e.as_mut() as &mut dyn Any).downcast_mut())
    }

    pub fn effects_mut(&mut self) -> &mut Vec<Box<dyn PostProcessEffect>> {
        &mut self.effects
    }

    pub fn tone_mapper(&self) -> &ToneMapper {
        &self.tone_mapper
    }

    pub fn tone_mapper_mut(&mut self) -> &mut ToneMapper {
        &mut self.tone_mapper
    }

    pub fn tone_mapping(&self) -> &ToneMappingSettings {
        self.tone_mapper.settings()
    }

    pub fn set_tone_mapping(&mut self, settings: ToneMappingSettings) {
        self.tone_mapper.set_settings(settings);
    }

    pub fn release_intermediates(&mut self) {
        self.intermediates.clear();
    }

    fn ensure_intermediates(
        &mut self,
        device: &wgpu::Device,
        width: u32,
        height: u32,
        count: usize,
    ) {
        let mismatched = self
            .intermediates
            .first()
            .is_some_and(|(t, _)| t.width() != width || t.height() != height);
        if mismatched {
            self.intermediates.clear();
        }
        while self.intermediates.len() < count {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("Post-processing intermediate"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.intermediate_format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
            let view = texture.create_view(&Default::default());
            self.intermediates.push((texture, view));
        }
    }

    pub fn apply(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        input: &wgpu::TextureView,
        output: &wgpu::TextureView,
    ) {
        let width = input.texture().width();
        let height = input.texture().height();

        if !self.effects.iter().any(|e| e.enabled()) {
            self.tone_mapper
                .draw(device, queue, encoder, input, true, output);
            return;
        }

        // Decode into one buffer, then ping-pong between two.
        self.ensure_intermediates(device, width, height, 2);
        let mut current = self.intermediates[0].1.clone();
        self.decode.draw(
            device,
            encoder,
            input,
            &current,
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        );

        let mut next = 1;
        for effect in self.effects.iter_mut().filter(|e| e.enabled()) {
            let target = self.intermediates[next].1.clone();
            effect.apply(
                encoder,
                &PostProcessIo {
                    device,
                    queue,
                    input: &current,
                    output: &target,
                    width,
                    height,
                },
            );
            current = target;
            next = (next + 1) % self.intermediates.len();
        }

        self.tone_mapper
            .draw(device, queue, encoder, &current, false, output);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tone_mapping_uniforms_match_wgsl_layout() {
        // vec4<f32> + f32 + 3 * u32, 16-byte aligned.
        assert_eq!(std::mem::size_of::<ToneMappingUniforms>(), 48);
    }

    #[test]
    fn shaders_parse() {
        // naga is pulled in by wgpu; validate the concatenated sources the same way
        // `FullscreenEffect::new` builds them.
        let source = format!("{COMMON_SHADER}\n{TONE_MAPPING_SHADER}");
        let module = naga::front::wgsl::parse_str(&source).expect("tone mapping shader parses");
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .expect("tone mapping shader validates");

        for (name, source) in [
            ("decode", COMMON_SHADER.to_owned()),
            (
                "edge fragment",
                format!(
                    "{SCENE_COLOR_WGSL}\n{}",
                    include_str!("../shaders/edge_fragment.wgsl")
                ),
            ),
        ] {
            let module = naga::front::wgsl::parse_str(&source)
                .unwrap_or_else(|e| panic!("{name} shader parses: {e}"));
            naga::valid::Validator::new(
                naga::valid::ValidationFlags::all(),
                naga::valid::Capabilities::empty(),
            )
            .validate(&module)
            .unwrap_or_else(|e| panic!("{name} shader validates: {e:?}"));
        }
    }

    #[test]
    fn mesh_shaders_validate() {
        for (name, source) in [
            (
                "model vertex",
                include_str!("../shaders/model_vertex.wgsl").to_owned(),
            ),
            (
                "model fragment",
                format!(
                    "{SCENE_COLOR_WGSL}\n{}",
                    include_str!("../shaders/model_fragment_pbr.wgsl")
                ),
            ),
            (
                "particle fragment",
                format!(
                    "{SCENE_COLOR_WGSL}\n{}\n{}",
                    include_str!("../shaders/model_fragment_pbr.wgsl"),
                    include_str!("../shaders/model_fragment_particles.wgsl")
                ),
            ),
        ] {
            let module = naga::front::wgsl::parse_str(&source)
                .unwrap_or_else(|e| panic!("{name} shader parses: {}", e.emit_to_string(&source)));
            naga::valid::Validator::new(
                naga::valid::ValidationFlags::all(),
                naga::valid::Capabilities::empty(),
            )
            .validate(&module)
            .unwrap_or_else(|e| panic!("{name} shader validates: {e:?}"));
        }
    }

    // CPU mirrors of encodeSceneColor() / decodeSceneColor().
    fn encode(c: [f32; 3]) -> [f32; 3] {
        let peak = c[0].max(c[1]).max(c[2]);
        c.map(|v| v / (1.0 + peak))
    }

    fn decode(c: [f32; 3]) -> [f32; 3] {
        let peak = c[0].max(c[1]).max(c[2]);
        c.map(|v| v / (1.0 - peak).max(1.0 / 64.0))
    }

    #[test]
    fn scene_color_encoding_round_trips() {
        for c in [
            [0.0, 0.0, 0.0],
            [0.02, 0.05, 0.1],
            [1.0, 0.5, 0.25],
            [12.0, 3.0, 0.5],
        ] {
            let encoded = encode(c);
            assert!(encoded.iter().all(|v| (0.0..1.0).contains(v)));
            for (a, b) in decode(encoded).iter().zip(c) {
                assert!((a - b).abs() <= 1e-4 * b.max(1.0), "{c:?}");
            }
        }
    }

    #[test]
    fn srgb_encoding_only_for_non_srgb_unorm_targets() {
        assert!(needs_srgb_encoding(wgpu::TextureFormat::Bgra8Unorm));
        assert!(!needs_srgb_encoding(wgpu::TextureFormat::Bgra8UnormSrgb));
        assert!(!needs_srgb_encoding(wgpu::TextureFormat::Rgba16Float));
    }
}
