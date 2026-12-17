use cgmath::SquareMatrix;
use image::RgbaImage;
use ldraw::{
    Matrix4, PartAlias, Point3,
    color::{Color, ColorCatalog},
};
use ldraw_ir::{
    geometry::BoundingBox2,
    model::{GroupId, Model},
};
use ldraw_renderer::{
    display_list::DisplayList,
    part::{Part, PartQuerier},
    projection::{OrthographicCamera, ProjectionModifier, ViewBounds},
    util::calculate_model_bounding_box,
};

use crate::context::Context;

pub struct Ops<'a> {
    context: &'a mut Context,
    encoder: wgpu::CommandEncoder,
}

impl<'a> Ops<'a> {
    pub fn new(context: &'a mut Context) -> Self {
        let encoder = context
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Command Encoder for Offscreen"),
            });

        Self { context, encoder }
    }

    pub async fn render_single_part(mut self, part: &Part, color: &Color) -> RgbaImage {
        let camera = OrthographicCamera::new_isometric(
            Point3::new(0.0, 0.0, 0.0),
            ViewBounds::BoundingBox3(part.bounding_box.clone()),
        );
        self.context.projection.mutate_all(
            camera
                .update_projections((self.context.width, self.context.height).into())
                .into_iter(),
        );
        self.context
            .projection
            .update(&self.context.device, &self.context.queue);

        let mut render_pass = self.context.scene.begin_pass(&mut self.encoder);

        self.context.pipelines.render_single_part(
            &self.context.device,
            &self.context.queue,
            &mut render_pass,
            &self.context.projection,
            part,
            Matrix4::identity(),
            color,
        );

        drop(render_pass);

        let bounds = camera
            .view_bounds
            .fraction(&self.context.projection.get_model_view_matrix());

        self.finish(bounds).await
    }

    pub async fn render_model(
        mut self,
        model: &Model<PartAlias>,
        group_id: Option<GroupId>,
        parts: &impl PartQuerier<PartAlias>,
        colors: &ColorCatalog,
    ) -> RgbaImage {
        let bounding_box = calculate_model_bounding_box(model, group_id, parts);
        let center = bounding_box.center();

        let camera = OrthographicCamera::new_isometric(
            Point3::new(center.x, center.y, center.z),
            ViewBounds::BoundingBox3(bounding_box),
        );

        self.context.projection.mutate_all(
            camera
                .update_projections((self.context.width, self.context.height).into())
                .into_iter(),
        );
        self.context
            .projection
            .update(&self.context.device, &self.context.queue);

        let mut display_list = DisplayList::from_model(model, group_id, colors);
        display_list.update(&self.context.device, &self.context.queue);

        let mut render_pass = self.context.scene.begin_pass(&mut self.encoder);

        self.context.pipelines.render(
            &mut render_pass,
            &self.context.projection,
            parts,
            &display_list,
        );

        drop(render_pass);

        let bounds = camera
            .view_bounds
            .fraction(&self.context.projection.get_model_view_matrix());

        self.finish(bounds).await
    }

    async fn finish(self, bounds: Option<BoundingBox2>) -> RgbaImage {
        self.context.finish(self.encoder, bounds).await
    }
}
