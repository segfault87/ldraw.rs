use image::RgbaImage;
use ldraw::Vector2;
use ldraw_ir::geometry::BoundingBox2;
use ldraw_renderer::{
    Entity,
    pipeline::{RenderingMode, RenderingPipelineManager},
    postprocess::{
        PostProcessor, SceneTarget, SceneTargetDescriptor, select_sample_count, select_scene_format,
    },
    projection::Projection,
};

use crate::error::ContextCreationError;

pub struct Context {
    pub width: u32,
    pub height: u32,

    pub device: wgpu::Device,
    pub queue: wgpu::Queue,

    pub(super) pipelines: RenderingPipelineManager,
    pub(super) projection: Entity<Projection>,

    pub(super) scene: SceneTarget,
    // Low spec mode does not use post processing.
    pub(super) post_processing: Option<(PostProcessor, wgpu::Texture, wgpu::TextureView)>,

    output_buffer: wgpu::Buffer,
}

impl Context {
    pub async fn new(
        width: u32,
        height: u32,
        sample_count: u32,
    ) -> Result<Self, ContextCreationError> {
        Self::new_with_mode(width, height, sample_count, RenderingMode::Standard).await
    }

    pub async fn new_with_mode(
        width: u32,
        height: u32,
        sample_count: u32,
        mode: RenderingMode,
    ) -> Result<Self, ContextCreationError> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all(),
            backend_options: Default::default(),
            flags: wgpu::InstanceFlags::default(),
            memory_budget_thresholds: Default::default(),
            display: None,
        });
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptionsBase {
                power_preference: wgpu::PowerPreference::default(),
                force_fallback_adapter: false,
                compatible_surface: None,
                apply_limit_buckets: false,
            })
            .await
            .map_err(|_| ContextCreationError::NoAdapterFound)?;

        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("Device Descriptor"),
                required_features: wgpu::Features::POLYGON_MODE_LINE
                    | (adapter.features()
                        & wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES),
                required_limits: wgpu::Limits::default(),
                memory_hints: wgpu::MemoryHints::MemoryUsage,
                trace: wgpu::Trace::Off,
                experimental_features: Default::default(),
                default_queue: Default::default(),
            })
            .await?;

        let framebuffer_format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let create_framebuffer = || {
            device.create_texture(&wgpu::TextureDescriptor {
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: framebuffer_format,
                usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::RENDER_ATTACHMENT,
                label: Some("Render framebuffer"),
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
        };

        let scene_format = match mode {
            RenderingMode::Standard => select_scene_format(&adapter, sample_count),
            RenderingMode::LowSpec => framebuffer_format,
        };
        let sample_count = select_sample_count(
            &adapter,
            &device,
            &[scene_format, SceneTargetDescriptor::DEFAULT_DEPTH_FORMAT],
            sample_count,
        );
        let mut scene = SceneTarget::new(
            &device,
            &SceneTargetDescriptor {
                label: Some("Scene"),
                width,
                height,
                format: scene_format,
                sample_count,
                depth_format: Some(SceneTargetDescriptor::DEFAULT_DEPTH_FORMAT),
                external_output: false,
            },
        );
        let post_processing = if mode.needs_post_processing() {
            let framebuffer_texture = create_framebuffer();
            let framebuffer_texture_view = framebuffer_texture.create_view(&Default::default());
            Some((
                PostProcessor::new(&device, scene_format, framebuffer_format),
                framebuffer_texture,
                framebuffer_texture_view,
            ))
        } else {
            scene.set_clear_color(wgpu::Color {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: 0.0,
            });
            None
        };

        let pipelines = RenderingPipelineManager::new(&device, scene_format, sample_count, mode);
        let projection = Projection::new().into();

        let output_buffer_size = (padded_bytes_per_row(width) * height) as wgpu::BufferAddress;
        let output_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            size: output_buffer_size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            label: Some("Output buffer"),
            mapped_at_creation: false,
        });

        Ok(Self {
            width,
            height,

            device,
            queue,

            pipelines,
            projection,

            scene,
            post_processing,

            output_buffer,
        })
    }

    pub fn mode(&self) -> RenderingMode {
        self.pipelines.mode()
    }

    pub fn post_processor(&self) -> Option<&PostProcessor> {
        self.post_processing.as_ref().map(|(p, _, _)| p)
    }

    pub fn post_processor_mut(&mut self) -> Option<&mut PostProcessor> {
        self.post_processing.as_mut().map(|(p, _, _)| p)
    }

    pub async fn finish(
        &mut self,
        mut encoder: wgpu::CommandEncoder,
        bounds: Option<BoundingBox2>,
    ) -> RgbaImage {
        let output = match &mut self.post_processing {
            Some((post_processor, texture, view)) => {
                post_processor.apply(
                    &self.device,
                    &self.queue,
                    &mut encoder,
                    self.scene.view(),
                    view,
                );
                &*texture
            }
            None => self.scene.texture(),
        };

        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                aspect: wgpu::TextureAspect::All,
                texture: output,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &self.output_buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bytes_per_row(self.width)),
                    rows_per_image: Some(self.height),
                },
            },
            wgpu::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );

        self.queue.submit(Some(encoder.finish()));

        let pixels = {
            let buffer_slice = self.output_buffer.slice(..);

            let (tx, rx) = futures_intrusive::channel::shared::oneshot_channel();
            buffer_slice.map_async(wgpu::MapMode::Read, move |result| {
                tx.send(result).unwrap();
            });
            self.device
                .poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: None,
                })
                .expect("Polling from GPU failed");
            rx.receive().await.unwrap().unwrap();

            buffer_slice
                .get_mapped_range()
                .expect("Failed to map output buffer")
        };

        let bounds = bounds
            .unwrap_or_else(|| BoundingBox2::new(&Vector2::new(0.0, 0.0), &Vector2::new(1.0, 1.0)));

        let x1 = (bounds.min.x * self.width as f32) as usize;
        let y1 = (bounds.min.y * self.height as f32) as usize;
        let x2 = (bounds.max.x * self.width as f32) as usize;
        let y2 = (bounds.max.y * self.height as f32) as usize;
        let cw = x2 - x1;
        let ch = y2 - y1;

        let mut pixels_rearranged: Vec<u8> = Vec::new();
        for v in y1..y2 {
            let s = v * padded_bytes_per_row(self.width) as usize + x1 * 4;
            pixels_rearranged.extend_from_slice(&pixels[s..(s + (cw * 4))]);
        }

        drop(pixels);

        self.output_buffer.unmap();

        RgbaImage::from_raw(cw as _, ch as _, pixels_rearranged).unwrap()
    }
}

fn padded_bytes_per_row(width: u32) -> u32 {
    (std::mem::size_of::<u32>() as u32 * width).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
}

#[cfg(test)]
mod tests {
    use super::padded_bytes_per_row;

    #[test]
    fn rows_are_aligned() {
        assert_eq!(padded_bytes_per_row(1024), 4096);
        assert_eq!(padded_bytes_per_row(1200), 4864);
        assert_eq!(padded_bytes_per_row(1), 256);
    }
}
