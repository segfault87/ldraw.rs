mod error;

use std::{
    cell::RefCell,
    cmp::min,
    collections::{HashMap, HashSet},
    f32,
    rc::Rc,
    sync::{Arc, RwLock},
    vec::Vec,
};

use cgmath::{Deg, SquareMatrix};
use instant::{Duration, Instant};
use ldraw::{
    color::{Color, ColorCatalog},
    document::MultipartDocument,
    error::ResolutionError,
    library::{resolve_dependencies_multipart, LibraryLoader, PartCache},
    Matrix4, PartAlias, Point2, Point3, Vector2,
};
use ldraw_ir::{
    model::{self, GroupId, ObjectId},
    part::bake_part_from_multipart_document,
};
use ldraw_renderer::{
    display_list::{DisplayList, DisplayListOps},
    part::{Part, PartQuerier},
    pipeline::RenderingPipelineManager,
    postprocess::{
        select_sample_count, select_scene_format, Bloom, BloomSettings, DisplayRange,
        PostProcessor, SceneTarget, SceneTargetDescriptor, ToneMappingSettings,
    },
    projection::{PerspectiveCamera, Projection, ProjectionModifier, ProjectionMutator},
    util::calculate_model_bounding_box,
    Entity,
};
use uuid::Uuid;
use winit::{
    event,
    keyboard::{Key, NamedKey},
    window::Window,
};

pub struct OrbitController {
    last_pos: Option<Point2>,
    pressing: bool,

    latitude: f32,
    longitude: f32,

    pub radius: f32,

    tick: Option<f32>,
    velocity: Vector2,

    camera: PerspectiveCamera,
}

impl OrbitController {
    pub fn new() -> Self {
        let camera = PerspectiveCamera::new(
            Point3::new(0.0, 0.0, 0.0),
            Point3::new(0.0, 0.0, 0.0),
            Deg(45.0),
        );

        OrbitController {
            last_pos: None,
            pressing: false,

            latitude: 0.785,
            longitude: 0.262,

            radius: 300.0,

            velocity: Vector2::new(0.1, 0.0),
            tick: None,

            camera,
        }
    }

    pub fn on_mouse_press(&mut self, pressed: bool) {
        self.pressing = pressed;

        if !pressed {
            self.last_pos = None;
        }
    }

    pub fn on_mouse_move(&mut self, x: f32, y: f32) {
        if self.pressing {
            if let Some(last_pos) = self.last_pos {
                self.latitude -= (x - last_pos.x) * 0.01;
                self.longitude = (self.longitude + (y - last_pos.y) * 0.01).clamp(
                    -f32::consts::FRAC_PI_2 + 0.017,
                    f32::consts::FRAC_PI_2 - 0.017,
                );
            }
            self.last_pos = Some(Point2::new(x, y));
        }
    }

    pub fn zoom(&mut self, delta: f32) {
        if self.radius - delta > 0.0 {
            self.radius -= delta;
        }
    }

    pub fn update(&mut self, width: u32, height: u32, tick: Option<f32>) -> Vec<ProjectionMutator> {
        if let (Some(p), Some(n)) = (self.tick, tick) {
            let delta = n - p;

            self.latitude += self.velocity.x * delta;
            self.longitude = (self.longitude + self.velocity.y * delta).clamp(
                -f32::consts::FRAC_PI_2 + 0.017,
                f32::consts::FRAC_PI_2 - 0.017,
            );
        }
        self.tick = tick;

        self.camera.position = self.derive_coordinate();
        self.camera.update_projections((width, height).into())
    }

    fn derive_coordinate(&self) -> Point3 {
        let look_at = &self.camera.look_at;
        let x = self.latitude.sin() * self.longitude.cos() * self.radius + look_at.x;
        let y = -self.longitude.sin() * self.radius + look_at.y;
        let z = -self.latitude.cos() * self.longitude.cos() * self.radius + look_at.z;

        Point3::new(x, y, z)
    }
}

impl Default for OrbitController {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Copy, Clone, Eq, PartialEq)]
pub enum State {
    Playing,
    Step,
    Finished,
}

#[derive(Default)]
struct SimplePartsPool(pub HashMap<PartAlias, Part>);

impl PartQuerier<PartAlias> for SimplePartsPool {
    fn get(&self, alias: &PartAlias) -> Option<&Part> {
        self.0.get(alias)
    }
}

const FALL_INTERVAL: f32 = 0.2;
const FALL_INTERVAL_UPPER_BOUND: f32 = 10.0;
const FALL_DURATION: f32 = 0.5;

#[derive(Clone, Debug)]
struct RenderingItem {
    id: ObjectId,
    alias: PartAlias,
    matrix: Matrix4,
    color: Color,
}

enum RenderingStep {
    Item(RenderingItem),
    Step,
}

#[derive(Debug)]
struct AnimatingRenderingItem {
    item: RenderingItem,
    started_at: f32,
    progress: f32,
}

struct AnimatedModel {
    display_list: Entity<DisplayList<ObjectId, PartAlias>>,
    items: Vec<RenderingStep>,
    animating: RefCell<Vec<AnimatingRenderingItem>>,

    state: State,
    pointer: Option<usize>,
    fall_interval: f32,
    last_time: Option<f32>,
}

impl Default for AnimatedModel {
    fn default() -> Self {
        Self {
            display_list: DisplayList::new().into(),
            items: Vec::new(),
            animating: RefCell::new(Vec::new()),

            state: State::Finished,
            pointer: None,
            fall_interval: FALL_INTERVAL,
            last_time: None,
        }
    }
}

impl AnimatedModel {
    fn uuid_xor(a: ObjectId, b: ObjectId) -> ObjectId {
        let ba = Uuid::from(a).to_bytes_le();
        let bb = Uuid::from(b).to_bytes_le();

        let bc: Vec<_> = ba.iter().zip(bb).map(|(x, y)| x ^ y).collect();
        Uuid::from_slice(&bc).unwrap().into()
    }

    fn build_item_recursive(
        items: &mut Vec<RenderingStep>,
        model: &model::Model<PartAlias>,
        objects: &[model::Object<PartAlias>],
        parent_id: ObjectId,
        matrix: Matrix4,
    ) {
        for object in objects {
            match &object.data {
                model::ObjectInstance::Step => items.push(RenderingStep::Step),
                model::ObjectInstance::Part(p) => items.push(RenderingStep::Item(RenderingItem {
                    id: Self::uuid_xor(parent_id, object.id),
                    alias: p.part.clone(),
                    matrix: matrix * p.matrix,
                    color: p.color.get_color().cloned().unwrap_or_default(),
                })),
                model::ObjectInstance::PartGroup(pg) => {
                    if let Some(group) = model.object_groups.get(&pg.group_id) {
                        Self::build_item_recursive(
                            items,
                            model,
                            &group.objects,
                            object.id,
                            matrix * pg.matrix,
                        );
                    }
                }
                _ => {}
            }
        }
    }

    pub fn from_model(
        model: &model::Model<PartAlias>,
        group_id: Option<GroupId>,
        color_catalog: &ColorCatalog,
        animated: bool,
    ) -> Self {
        if animated {
            let objects = if let Some(group_id) = group_id {
                model
                    .object_groups
                    .get(&group_id)
                    .map(|group| &group.objects)
            } else {
                Some(&model.objects)
            };

            let mut items = Vec::new();
            if let Some(objects) = objects {
                Self::build_item_recursive(
                    &mut items,
                    model,
                    objects,
                    uuid::Uuid::nil().into(),
                    Matrix4::identity(),
                );
            }

            let items_len = items.len();

            Self {
                display_list: DisplayList::new().into(),
                items,
                animating: RefCell::new(Vec::new()),

                state: State::Playing,
                pointer: None,
                fall_interval: if items_len as f32 * FALL_INTERVAL >= FALL_INTERVAL_UPPER_BOUND {
                    FALL_INTERVAL_UPPER_BOUND / items_len as f32
                } else {
                    FALL_INTERVAL
                },
                last_time: None,
            }
        } else {
            let display_list = DisplayList::from_model(model, group_id, color_catalog);

            Self {
                display_list,
                items: Vec::new(),
                animating: RefCell::new(Vec::new()),

                state: State::Finished,
                pointer: None,
                fall_interval: 0.0,
                last_time: None,
            }
        }
    }

    pub fn advance(&mut self, time: f32) {
        if self.state == State::Step || self.pointer.is_none() {
            let start = self.pointer.unwrap_or(0);

            let mut count = 0;
            for i in start..self.items.len() {
                if let RenderingStep::Step = self.items[i] {
                    break;
                }
                count += 1;
            }

            self.fall_interval = if count as f32 * FALL_INTERVAL >= FALL_INTERVAL_UPPER_BOUND {
                FALL_INTERVAL_UPPER_BOUND / count as f32
            } else {
                FALL_INTERVAL
            };
        }

        let next = if self.pointer.is_none() && self.last_time.is_none() {
            0
        } else if time - self.last_time.unwrap() >= self.fall_interval {
            self.pointer.unwrap() + 1
        } else {
            return;
        };

        if next >= self.items.len() {
            self.state = State::Finished;
            return;
        }

        self.pointer = Some(next);
        match &self.items[next] {
            RenderingStep::Item(item) => {
                self.animating.borrow_mut().push(AnimatingRenderingItem {
                    item: item.clone(),
                    started_at: time,
                    progress: 0.0,
                });
                self.display_list.mutate(DisplayListOps::Insert {
                    group: item.alias.clone(),
                    key: item.id,
                    matrix: item.matrix,
                    color: item.color.clone(),
                    alpha: Some(0.0),
                });
                self.state = State::Playing;
                self.last_time = Some(time);
            }
            RenderingStep::Step => {
                self.state = State::Step;
            }
        }
    }

    pub fn animate(&mut self, time: f32) {
        if self.state == State::Playing {
            self.advance(time);
        }

        let mut animating = self.animating.borrow_mut();

        for item in animating.iter_mut() {
            let elapsed = (time - item.started_at).clamp(0.0, FALL_DURATION) / FALL_DURATION;

            let ease = -(f32::consts::FRAC_PI_2 + elapsed * f32::consts::FRAC_PI_2).cos();
            let alpha = ease * (item.item.color.color.alpha() as f32 / 255.0);

            let mut matrix = item.item.matrix;
            matrix[3][1] = item.item.matrix[3][1] + (-(1.0 - ease) * 300.0);

            self.display_list.mutate_all(
                vec![
                    DisplayListOps::UpdateMatrix {
                        key: item.item.id,
                        matrix,
                    },
                    DisplayListOps::UpdateAlpha {
                        key: item.item.id,
                        alpha,
                    },
                ]
                .into_iter(),
            );

            item.progress = elapsed;
        }

        animating.retain(|v| time - v.started_at < FALL_DURATION);
    }
}

pub use ldraw_renderer::pipeline::RenderingMode;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HdrSettings {
    // BT.2408 reference white: 203
    pub paper_white_nits: f32,
    pub peak_nits: f32,
}

impl Default for HdrSettings {
    fn default() -> Self {
        Self {
            paper_white_nits: 203.0,
            peak_nits: 1000.0,
        }
    }
}

impl HdrSettings {
    const SURFACE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

    fn display_range(self) -> DisplayRange {
        let reference_nits = if cfg!(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        )) {
            self.paper_white_nits
        } else {
            80.0
        };
        DisplayRange::hdr_from_nits(self.paper_white_nits, self.peak_nits, reference_nits)
    }
}

pub struct ModelLoader<L: LibraryLoader> {
    loader: Rc<L>,
    colors: Rc<ColorCatalog>,
    device: wgpu::Device,
}

pub struct LoadedDocument {
    model: model::Model<PartAlias>,
    parts: HashMap<PartAlias, Part>,
}

impl<L: LibraryLoader> ModelLoader<L> {
    pub async fn load<F: Fn(PartAlias, Result<(), ResolutionError>)>(
        &self,
        cache: Arc<RwLock<PartCache>>,
        document: &MultipartDocument,
        on_update: &F,
    ) -> Result<LoadedDocument, ResolutionError> {
        let resolution_result = resolve_dependencies_multipart(
            document,
            Arc::clone(&cache),
            &self.colors,
            &*self.loader,
            on_update,
        )
        .await;

        let model = model::Model::from_ldraw_multipart_document(
            document,
            &self.colors,
            Some((&*self.loader, cache)),
        )
        .await;

        let parts = document
            .list_dependencies()
            .into_iter()
            .filter_map(|alias| {
                resolution_result.query(&alias, true).map(|(part, local)| {
                    (
                        alias.clone(),
                        Part::new(
                            &bake_part_from_multipart_document(part, &resolution_result, local),
                            &self.device,
                            &self.colors,
                        ),
                    )
                })
            })
            .collect();

        Ok(LoadedDocument { model, parts })
    }
}

struct Rendering {
    mode: RenderingMode,
    scene: SceneTarget,
    // None in RenderingMode::LowSpec
    post_processor: Option<PostProcessor>,
    pipelines: RenderingPipelineManager,
}

impl Rendering {
    #[allow(clippy::too_many_arguments)]
    fn new(
        adapter: &wgpu::Adapter,
        device: &wgpu::Device,
        render_format: wgpu::TextureFormat,
        display_range: DisplayRange,
        size: winit::dpi::PhysicalSize<u32>,
        supports_antialiasing: bool,
        bloom_enabled: bool,
        mode: RenderingMode,
    ) -> Self {
        let low_spec = mode == RenderingMode::LowSpec;
        let preferred_samples = if supports_antialiasing {
            mode.preferred_sample_count()
        } else {
            1
        };
        let scene_format = if low_spec {
            render_format
        } else {
            select_scene_format(adapter, preferred_samples)
        };
        // Low-spec mode uses 2x MSAA. Fall back to no MSAA when 2x is not supported.
        let sample_count = select_sample_count(
            adapter,
            device,
            &[scene_format, SceneTargetDescriptor::DEFAULT_DEPTH_FORMAT],
            preferred_samples,
        );
        let mut scene = SceneTarget::new(
            device,
            &SceneTargetDescriptor {
                label: Some("Scene"),
                width: size.width,
                height: size.height,
                format: scene_format,
                sample_count,
                depth_format: Some(SceneTargetDescriptor::DEFAULT_DEPTH_FORMAT),
                external_output: low_spec,
            },
        );
        let post_processor = if low_spec {
            scene.set_clear_color(wgpu::Color::WHITE);
            None
        } else {
            let mut post_processor = PostProcessor::new(device, scene_format, render_format);
            let mut bloom = Bloom::new(device, scene_format, BloomSettings::default());
            bloom.set_enabled(bloom_enabled);
            post_processor.push_effect(Box::new(bloom));
            post_processor.set_tone_mapping(ToneMappingSettings {
                display_range,
                ..*post_processor.tone_mapping()
            });
            Some(post_processor)
        };
        let pipelines = RenderingPipelineManager::new(device, scene_format, sample_count, mode);

        Rendering {
            mode,
            scene,
            post_processor,
            pipelines,
        }
    }
}

fn surface_formats(
    sdr_surface_format: wgpu::TextureFormat,
    hdr: Option<HdrSettings>,
    mode: RenderingMode,
) -> (wgpu::TextureFormat, wgpu::TextureFormat, DisplayRange) {
    match hdr {
        Some(hdr) if mode == RenderingMode::Standard => (
            HdrSettings::SURFACE_FORMAT,
            HdrSettings::SURFACE_FORMAT,
            hdr.display_range(),
        ),
        _ => (
            sdr_surface_format,
            sdr_surface_format.add_srgb_suffix(),
            DisplayRange::Sdr,
        ),
    }
}

pub struct App<L: LibraryLoader> {
    window: Arc<Window>,

    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pub size: winit::dpi::PhysicalSize<u32>,
    pub adapter_info: wgpu::AdapterInfo,

    max_texture_size: u32,
    adapter: wgpu::Adapter,
    sdr_surface_format: wgpu::TextureFormat,
    hdr: Option<HdrSettings>,
    supports_antialiasing: bool,
    bloom_enabled: bool,
    rendering: Rendering,

    projection: Entity<Projection>,

    loader: Rc<L>,
    colors: Rc<ColorCatalog>,

    parts: Rc<RefCell<SimplePartsPool>>,
    model: Option<model::Model<PartAlias>>,
    animated_model: AnimatedModel,

    orbit_controller: RefCell<OrbitController>,
}

pub enum SurfaceError {
    Lost,
    Outdated,
    Timeout,
    Other,
}

impl<L: LibraryLoader> App<L> {
    pub async fn new(
        window: Arc<Window>,
        loader: Rc<L>,
        colors: Rc<ColorCatalog>,
        supports_antialiasing: bool,
        mode: RenderingMode,
        hdr: Option<HdrSettings>,
    ) -> Result<Self, error::AppCreationError> {
        let window_size = window.inner_size();

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all(),
            backend_options: Default::default(),
            flags: if cfg!(debug_assertions) {
                wgpu::InstanceFlags::DEBUG | wgpu::InstanceFlags::VALIDATION
            } else {
                Default::default()
            },
            memory_budget_thresholds: Default::default(),
            display: None,
        });

        let surface = instance.create_surface(Arc::clone(&window))?;

        let adapter = wgpu::util::initialize_adapter_from_env_or_default(&instance, Some(&surface))
            .await
            .map_err(|_| error::AppCreationError::NoAdapterFound)?;

        let adapter_info = adapter.get_info();

        let (device, queue, max_texture_size) =
            ldraw_renderer::util::request_device(&adapter, None).await?;

        let size = winit::dpi::PhysicalSize {
            width: min(window_size.width, max_texture_size),
            height: min(window_size.height, max_texture_size),
        };

        let surface_caps = surface.get_capabilities(&adapter);
        let sdr_surface_format = surface_caps
            .formats
            .iter()
            .copied()
            .find(|f| f.has_srgb_suffix())
            .unwrap_or(surface_caps.formats[0]);
        let hdr = hdr.filter(|_| surface_caps.formats.contains(&HdrSettings::SURFACE_FORMAT));
        let (surface_format, render_format, display_range) =
            surface_formats(sdr_surface_format, hdr, mode);

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            width: size.width,
            height: size.height,
            present_mode: surface_caps.present_modes[0],
            alpha_mode: surface_caps.alpha_modes[0],
            view_formats: vec![render_format],
            desired_maximum_frame_latency: 2,
            color_space: Default::default(),
        };
        surface.configure(&device, &config);

        let bloom_enabled = true;
        let rendering = Rendering::new(
            &adapter,
            &device,
            render_format,
            display_range,
            size,
            supports_antialiasing,
            bloom_enabled,
            mode,
        );

        let mut projection: Entity<Projection> = Projection::new().into();
        let orbit_controller = RefCell::new(OrbitController::default());

        projection.mutate_all(
            orbit_controller
                .borrow_mut()
                .update(size.width, size.height, None)
                .into_iter(),
        );

        Ok(App {
            window,
            surface,
            device,
            queue,
            config,
            size,
            adapter_info,

            max_texture_size,
            adapter,
            sdr_surface_format,
            hdr,
            supports_antialiasing,
            bloom_enabled,
            rendering,

            projection,

            loader,
            colors,

            parts: Rc::new(RefCell::new(SimplePartsPool::default())),
            model: None,
            animated_model: AnimatedModel::default(),

            orbit_controller,
        })
    }

    pub fn loaded_parts(&self) -> HashSet<PartAlias> {
        let mut result = HashSet::new();

        result.extend(self.parts.borrow().0.keys().cloned());

        result
    }

    pub async fn set_document<F: Fn(PartAlias, Result<(), ResolutionError>)>(
        &mut self,
        cache: Arc<RwLock<PartCache>>,
        document: &MultipartDocument,
        on_update: &F,
    ) -> Result<(), ResolutionError> {
        let loaded = self.model_loader().load(cache, document, on_update).await?;
        self.apply_document(loaded);
        Ok(())
    }

    pub fn model_loader(&self) -> ModelLoader<L> {
        ModelLoader {
            loader: Rc::clone(&self.loader),
            colors: Rc::clone(&self.colors),
            device: self.device.clone(),
        }
    }

    pub fn apply_document(&mut self, loaded: LoadedDocument) {
        let LoadedDocument { model, parts } = loaded;
        self.parts.borrow_mut().0.extend(parts);

        let bounding_box = calculate_model_bounding_box(&model, None, &*self.parts.borrow());
        let center = bounding_box.center();

        self.animated_model = AnimatedModel::from_model(&model, None, &self.colors, true);
        self.model = Some(model);

        let mut orbit_controller = self.orbit_controller.borrow_mut();
        orbit_controller.camera.look_at = Point3::new(center.x, center.y, center.z);
        orbit_controller.radius = (bounding_box.len_x() * bounding_box.len_x()
            + bounding_box.len_y() * bounding_box.len_y()
            + bounding_box.len_z() * bounding_box.len_z())
        .sqrt()
            * 2.0;
    }

    pub fn advance(&mut self, time: f32) {
        self.animated_model.advance(time);
    }

    pub fn animate(&mut self, time: f32) {
        self.projection.mutate_all(
            self.orbit_controller
                .borrow_mut()
                .update(self.size.width, self.size.height, Some(time))
                .into_iter(),
        );

        self.animated_model.animate(time);
    }

    pub fn resize(&mut self, new_size: winit::dpi::PhysicalSize<u32>) {
        if new_size.width > 0 && new_size.height > 0 {
            let new_size = winit::dpi::PhysicalSize {
                width: min(new_size.width, self.max_texture_size),
                height: min(new_size.height, self.max_texture_size),
            };
            self.config.width = new_size.width;
            self.config.height = new_size.height;
            self.surface.configure(&self.device, &self.config);

            self.size = new_size;

            self.projection.mutate_all(
                self.orbit_controller
                    .borrow_mut()
                    .update(self.size.width, self.size.height, None)
                    .into_iter(),
            );

            self.rendering
                .scene
                .resize(&self.device, new_size.width, new_size.height);
        }
    }

    pub fn render(&mut self) -> Result<Duration, SurfaceError> {
        let now = Instant::now();

        self.projection.update(&self.device, &self.queue);
        self.animated_model
            .display_list
            .update(&self.device, &self.queue);

        let part_querier = self.parts.borrow();

        let output = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(output) => output,
            wgpu::CurrentSurfaceTexture::Suboptimal(output) => output,
            wgpu::CurrentSurfaceTexture::Lost => return Err(SurfaceError::Lost),
            wgpu::CurrentSurfaceTexture::Outdated => return Err(SurfaceError::Outdated),
            wgpu::CurrentSurfaceTexture::Timeout => return Err(SurfaceError::Timeout),
            wgpu::CurrentSurfaceTexture::Occluded | wgpu::CurrentSurfaceTexture::Validation => {
                return Err(SurfaceError::Other)
            }
        };
        let view = output.texture.create_view(&wgpu::TextureViewDescriptor {
            format: Some(self.config.view_formats[0]),
            ..Default::default()
        });

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Command Encoder"),
            });

        {
            let rendering = &mut self.rendering;
            let mut pass = match rendering.post_processor {
                Some(_) => rendering.scene.begin_pass(&mut encoder),
                None => rendering.scene.begin_pass_into(&mut encoder, &view),
            };

            rendering.pipelines.render::<_, _>(
                &mut pass,
                self.projection.get(),
                &*part_querier,
                &self.animated_model.display_list,
            );
        }

        if let Some(post_processor) = &mut self.rendering.post_processor {
            post_processor.apply(
                &self.device,
                &self.queue,
                &mut encoder,
                self.rendering.scene.view(),
                &view,
            );
        }

        self.queue.submit(std::iter::once(encoder.finish()));
        self.queue.present(output);

        Ok(now.elapsed())
    }

    pub fn get_subparts(&self) -> Vec<(GroupId, String)> {
        if let Some(model) = &self.model {
            let mut result = model
                .object_groups
                .iter()
                .map(|(k, v)| (*k, v.name.clone()))
                .collect::<Vec<_>>();
            result.sort_by(|a, b| a.1.cmp(&b.1));
            result
        } else {
            Vec::new()
        }
    }

    pub fn set_render_target(&mut self, group_id: Option<GroupId>) {
        if let Some(model) = &mut self.model {
            self.animated_model = AnimatedModel::from_model(model, group_id, &self.colors, false);

            let bounding_box = calculate_model_bounding_box(model, group_id, &*self.parts.borrow());
            let center = bounding_box.center();

            let mut orbit_controller = self.orbit_controller.borrow_mut();
            orbit_controller.camera.look_at = Point3::new(center.x, center.y, center.z);
            orbit_controller.radius = (bounding_box.len_x() * bounding_box.len_x()
                + bounding_box.len_y() * bounding_box.len_y()
                + bounding_box.len_z() * bounding_box.len_z())
            .sqrt()
                * 2.0;
        }
    }

    pub fn state(&self) -> State {
        self.animated_model.state
    }

    pub fn toggle_bloom(&mut self) {
        self.bloom_enabled = !self.bloom_enabled;
        if let Some(bloom) = self
            .rendering
            .post_processor
            .as_mut()
            .and_then(|p| p.effect_mut::<Bloom>())
        {
            bloom.set_enabled(self.bloom_enabled);
        }
    }

    pub fn mode(&self) -> RenderingMode {
        self.rendering.mode
    }

    /// Whether the window is currently presented in HDR.
    pub fn is_hdr(&self) -> bool {
        self.hdr.is_some() && self.config.format == HdrSettings::SURFACE_FORMAT
    }

    pub fn set_mode(&mut self, mode: RenderingMode) {
        if mode == self.rendering.mode {
            return;
        }
        let (surface_format, render_format, display_range) =
            surface_formats(self.sdr_surface_format, self.hdr, mode);
        if surface_format != self.config.format {
            self.config.format = surface_format;
            self.config.view_formats = vec![render_format];
            self.surface.configure(&self.device, &self.config);
        }
        self.rendering = Rendering::new(
            &self.adapter,
            &self.device,
            render_format,
            display_range,
            winit::dpi::PhysicalSize::new(self.config.width, self.config.height),
            self.supports_antialiasing,
            self.bloom_enabled,
            mode,
        );
    }

    pub fn toggle_mode(&mut self) {
        self.set_mode(match self.mode() {
            RenderingMode::Standard => RenderingMode::LowSpec,
            RenderingMode::LowSpec => RenderingMode::Standard,
        });
    }

    pub fn handle_window_event(&mut self, event: event::WindowEvent, current_time: f32) -> bool {
        match event {
            event::WindowEvent::Resized(size) => {
                self.resize(size);
            }
            event::WindowEvent::KeyboardInput { event, .. } => {
                if event.state == event::ElementState::Pressed {
                    match event.logical_key.as_ref() {
                        Key::Named(NamedKey::Space) => self.advance(current_time),
                        Key::Character(c) if c.eq_ignore_ascii_case("b") => self.toggle_bloom(),
                        Key::Character(c) if c.eq_ignore_ascii_case("l") => self.toggle_mode(),
                        _ => {}
                    }
                }
            }
            event::WindowEvent::MouseInput { state, button, .. } => {
                if button == event::MouseButton::Left {
                    self.orbit_controller
                        .borrow_mut()
                        .on_mouse_press(state == event::ElementState::Pressed);
                }
            }
            event::WindowEvent::MouseWheel { delta, .. } => match delta {
                event::MouseScrollDelta::LineDelta(_x, y) => {
                    self.orbit_controller.borrow_mut().zoom(y);
                }
                event::MouseScrollDelta::PixelDelta(d) => {
                    self.orbit_controller.borrow_mut().zoom(d.y as f32 * 0.5);
                }
            },
            event::WindowEvent::Touch(touch) => match touch.phase {
                event::TouchPhase::Started => {
                    self.orbit_controller.borrow_mut().on_mouse_press(true)
                }
                event::TouchPhase::Ended | event::TouchPhase::Cancelled => {
                    self.orbit_controller.borrow_mut().on_mouse_press(false)
                }
                event::TouchPhase::Moved => self
                    .orbit_controller
                    .borrow_mut()
                    .on_mouse_move(touch.location.x as f32, touch.location.y as f32),
            },
            event::WindowEvent::TouchpadMagnify { delta, .. } => {
                self.orbit_controller.borrow_mut().zoom(delta as f32);
            }
            event::WindowEvent::CursorMoved { position, .. } => {
                self.orbit_controller
                    .borrow_mut()
                    .on_mouse_move(position.x as f32, position.y as f32);
            }
            _ => return false,
        }

        true
    }

    pub fn request_redraw(&self) {
        self.window.request_redraw();
    }
}
