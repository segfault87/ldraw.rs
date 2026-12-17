use std::{collections::HashMap, ops::Range};

use ldraw::color::{ColorCatalog, ColorReference, Rgba};
use ldraw_ir::{
    geometry::BoundingBox3,
    part::{self as part_ir, EDGE_COLOR_COMPLEMENT, EDGE_COLOR_CURRENT, EDGE_COLOR_USE_EDGE},
};
use wgpu::util::DeviceExt;

use crate::material::ShadingMaterial;

fn create_index_buffer(
    device: &wgpu::Device,
    label: &str,
    index: &[u32],
    vertex_count: usize,
) -> (wgpu::Buffer, wgpu::IndexFormat) {
    if vertex_count <= u16::MAX as usize + 1 {
        let shrunk: Vec<u16> = index.iter().map(|&i| i as u16).collect();
        (
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some(label),
                contents: bytemuck::cast_slice(&shrunk),
                usage: wgpu::BufferUsages::INDEX,
            }),
            wgpu::IndexFormat::Uint16,
        )
    } else {
        (
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some(label),
                contents: bytemuck::cast_slice(index),
                usage: wgpu::BufferUsages::INDEX,
            }),
            wgpu::IndexFormat::Uint32,
        )
    }
}

/// Vertex color attribute (`Unorm8x4`) shared by mesh and edge vertices.
///
/// Alpha 0 marks a placeholder resolved in the vertex shader: red 0 means the instance's
/// main color, red 255 means the instance's edge color. Real colors always have alpha > 0.
const VERTEX_COLOR_CURRENT: [u8; 4] = [0, 0, 0, 0];
const VERTEX_COLOR_COMPLEMENT: [u8; 4] = [255, 0, 0, 0];

fn vertex_color(rgba: &Rgba) -> [u8; 4] {
    [rgba.red(), rgba.green(), rgba.blue(), rgba.alpha().max(1)]
}

fn mesh_vertex_color(color: &ColorReference) -> [u8; 4] {
    match color {
        ColorReference::Current => VERTEX_COLOR_CURRENT,
        ColorReference::Complement => VERTEX_COLOR_COMPLEMENT,
        ColorReference::Color(c) => vertex_color(&c.color),
        ColorReference::Unknown(_) | ColorReference::Unresolved(_) => [0, 0, 0, 255],
    }
}

fn decode_edge_color(colors: &ColorCatalog, id: u32) -> [u8; 4] {
    match id {
        EDGE_COLOR_CURRENT => VERTEX_COLOR_CURRENT,
        EDGE_COLOR_COMPLEMENT => VERTEX_COLOR_COMPLEMENT,
        _ => match colors.get(&(id & !EDGE_COLOR_USE_EDGE)) {
            Some(color) => {
                let c = if id & EDGE_COLOR_USE_EDGE != 0 {
                    &color.edge
                } else {
                    &color.color
                };
                // Edges are always drawn opaque.
                [c.red(), c.green(), c.blue(), 255]
            }
            None => [0, 0, 0, 255],
        },
    }
}

// Carries material information to the fourth component
fn pack_normal(n: &[f32], material: ShadingMaterial) -> [i16; 4] {
    let q = |v: f32| (v.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
    let w = (material.finish.id() & 0x7) | (material.luminance as u32) << 3;
    [q(n[0]), q(n[1]), q(n[2]), w as i16]
}

fn vec3(buffer: &part_ir::VertexBuffer, index: usize) -> [f32; 3] {
    [
        buffer.0[index * 3],
        buffer.0[index * 3 + 1],
        buffer.0[index * 3 + 2],
    ]
}

#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
struct MeshVertex {
    position: [f32; 3],
    normal: [i16; 4],
    color: [u8; 4],
}

impl MeshVertex {
    const ATTRIBUTES: [wgpu::VertexAttribute; 3] = wgpu::vertex_attr_array![
        0 => Float32x3,
        1 => Snorm16x4,
        2 => Unorm8x4,
    ];
}

#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
struct EdgeVertex {
    position: [f32; 3],
    color: [u8; 4],
}

impl EdgeVertex {
    const ATTRIBUTES: [wgpu::VertexAttribute; 2] = wgpu::vertex_attr_array![
        0 => Float32x3,
        1 => Unorm8x4,
    ];
}

#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
struct OptionalEdgeVertex {
    position: [f32; 3],
    control_1: [f32; 3],
    control_2: [f32; 3],
    direction: [f32; 3],
    color: [u8; 4],
}

impl OptionalEdgeVertex {
    const ATTRIBUTES: [wgpu::VertexAttribute; 5] = wgpu::vertex_attr_array![
        0 => Float32x3,
        1 => Float32x3,
        2 => Float32x3,
        3 => Float32x3,
        4 => Unorm8x4,
    ];
}

pub struct MeshBuffer {
    pub vertices: wgpu::Buffer,
    pub indices: wgpu::Buffer,
    pub index_format: wgpu::IndexFormat,

    pub uncolored_range: Option<Range<u32>>,
    pub uncolored_without_bfc_range: Option<Range<u32>>,
    pub colored_opaque_range: Option<Range<u32>>,
    pub colored_opaque_without_bfc_range: Option<Range<u32>>,
    pub colored_translucent_range: Option<Range<u32>>,
    pub colored_translucent_without_bfc_range: Option<Range<u32>>,
    pub index_length: u32,
}

// mesh vertex table index, color code
type MeshVertexKey = (u32, u32);

impl MeshBuffer {
    #[allow(clippy::too_many_arguments)]
    fn expand(
        metadata: &part_ir::PartMetadata,
        vertices: &mut Vec<MeshVertex>,
        index: &mut Vec<u32>,
        index_table: &mut HashMap<MeshVertexKey, u32>,
        vertex_buffer: &part_ir::VertexBuffer,
        mesh_vertices: &part_ir::MeshVertexTable,
        index_buffers: Vec<(ColorReference, &part_ir::MeshBuffer)>,
    ) -> Option<Range<u32>> {
        if index_buffers.is_empty() {
            return None;
        }

        let start = index.len() as u32;
        let mut end = start;

        for (color, buffer) in index_buffers {
            end += buffer.len() as u32;

            let vertex_color = mesh_vertex_color(&color);
            let material = ShadingMaterial::of_reference(&color);
            let color_code = color.code();

            for &table_idx in buffer.indices.iter() {
                let key = (table_idx, color_code);
                if let Some(idx) = index_table.get(&key) {
                    index.push(*idx);
                    continue;
                }

                let Some((vertex_idx, normal_idx)) = mesh_vertices.get(table_idx) else {
                    eprintln!(
                        "{}: Corrupted mesh vertex table. skipping...",
                        metadata.name
                    );
                    return None;
                };
                let vertex_idx = vertex_idx as usize;
                let normal_idx = normal_idx as usize;
                let normal_range = normal_idx * 3..normal_idx * 3 + 3;

                if !vertex_buffer.check_range(&(vertex_idx * 3..vertex_idx * 3 + 3))
                    || !vertex_buffer.check_range(&normal_range)
                {
                    eprintln!(
                        "{}: Corrupted mesh vertex buffer. skipping...",
                        metadata.name
                    );
                    return None;
                }

                let idx_val = index_table.len() as u32;
                index_table.insert(key, idx_val);
                vertices.push(MeshVertex {
                    position: vec3(vertex_buffer, vertex_idx),
                    normal: pack_normal(&vertex_buffer.0[normal_range], material),
                    color: vertex_color,
                });
                index.push(idx_val);
            }
        }

        if start == end { None } else { Some(start..end) }
    }

    pub fn new(device: &wgpu::Device, part: &part_ir::Part) -> Self {
        let mut data = Vec::new();
        let mut index = Vec::new();
        let mut index_lut = HashMap::new();

        let uncolored_range = Self::expand(
            &part.metadata,
            &mut data,
            &mut index,
            &mut index_lut,
            &part.geometry.vertex_buffer,
            &part.geometry.mesh_vertices,
            vec![(ColorReference::Current, &part.geometry.uncolored_mesh)],
        );
        let uncolored_without_bfc_range = Self::expand(
            &part.metadata,
            &mut data,
            &mut index,
            &mut index_lut,
            &part.geometry.vertex_buffer,
            &part.geometry.mesh_vertices,
            vec![(
                ColorReference::Current,
                &part.geometry.uncolored_without_bfc_mesh,
            )],
        );
        let colored_opaque_range = Self::expand(
            &part.metadata,
            &mut data,
            &mut index,
            &mut index_lut,
            &part.geometry.vertex_buffer,
            &part.geometry.mesh_vertices,
            part.geometry
                .colored_meshes
                .iter()
                .filter_map(|(k, v)| {
                    if let ColorReference::Color(c) = &k.color_ref {
                        if !c.is_translucent() && k.bfc {
                            Some((k.color_ref.clone(), v))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                })
                .collect(),
        );
        let colored_opaque_without_bfc_range = Self::expand(
            &part.metadata,
            &mut data,
            &mut index,
            &mut index_lut,
            &part.geometry.vertex_buffer,
            &part.geometry.mesh_vertices,
            part.geometry
                .colored_meshes
                .iter()
                .filter_map(|(k, v)| {
                    if let ColorReference::Color(c) = &k.color_ref {
                        if !c.is_translucent() && !k.bfc {
                            Some((k.color_ref.clone(), v))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                })
                .collect(),
        );
        let colored_translucent_range = Self::expand(
            &part.metadata,
            &mut data,
            &mut index,
            &mut index_lut,
            &part.geometry.vertex_buffer,
            &part.geometry.mesh_vertices,
            part.geometry
                .colored_meshes
                .iter()
                .filter_map(|(k, v)| {
                    if let ColorReference::Color(c) = &k.color_ref {
                        if c.is_translucent() && k.bfc {
                            Some((k.color_ref.clone(), v))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                })
                .collect(),
        );
        let colored_translucent_without_bfc_range = Self::expand(
            &part.metadata,
            &mut data,
            &mut index,
            &mut index_lut,
            &part.geometry.vertex_buffer,
            &part.geometry.mesh_vertices,
            part.geometry
                .colored_meshes
                .iter()
                .filter_map(|(k, v)| {
                    if let ColorReference::Color(c) = &k.color_ref {
                        if c.is_translucent() && !k.bfc {
                            Some((k.color_ref.clone(), v))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                })
                .collect(),
        );

        let vertices = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some(&format!(
                "Vertex buffer for mesh data at {}",
                part.metadata.name
            )),
            contents: bytemuck::cast_slice(&data),
            usage: wgpu::BufferUsages::VERTEX,
        });

        let index_length = index.len() as u32;

        let (indices, index_format) = create_index_buffer(
            device,
            &format!("Index buffer for mesh data at {}", part.metadata.name),
            &index,
            data.len(),
        );

        MeshBuffer {
            vertices,
            indices,
            uncolored_range,
            uncolored_without_bfc_range,
            colored_opaque_range,
            colored_opaque_without_bfc_range,
            colored_translucent_range,
            colored_translucent_without_bfc_range,
            index_format,
            index_length,
        }
    }

    pub fn desc() -> wgpu::VertexBufferLayout<'static> {
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<MeshVertex>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &MeshVertex::ATTRIBUTES,
        }
    }
}

#[derive(Eq, PartialEq, Hash)]
struct EdgeVertexIndex {
    vertex: u32,
    color: u32,
}

pub struct EdgeBuffer {
    pub vertices: wgpu::Buffer,
    pub indices: wgpu::Buffer,

    pub range: Range<u32>,
    pub index_format: wgpu::IndexFormat,
}

impl EdgeBuffer {
    fn expand(
        metadata: &part_ir::PartMetadata,
        vertices: &mut Vec<EdgeVertex>,
        index: &mut Vec<u32>,
        index_table: &mut HashMap<EdgeVertexIndex, u32>,
        colors: &ColorCatalog,
        vertex_buffer: &part_ir::VertexBuffer,
        index_buffer: &part_ir::EdgeBuffer,
    ) -> Option<Range<u32>> {
        if index_buffer.is_empty() {
            None
        } else if !index_buffer.is_valid() {
            eprintln!("{}: Corrupted edge buffer. skipping...", metadata.name);
            None
        } else {
            let start = index.len() as u32;
            let end = start + index_buffer.len() as u32;

            for (line, color_id) in index_buffer.lines() {
                if !line
                    .iter()
                    .all(|v| vertex_buffer.check_range(&(*v as usize * 3..*v as usize * 3 + 3)))
                {
                    eprintln!("{}: Corrupted edge buffer. skipping...", metadata.name);
                    return None;
                }

                for vertex_idx in line {
                    let idx_key = EdgeVertexIndex {
                        vertex: vertex_idx,
                        color: color_id,
                    };

                    if let Some(idx) = index_table.get(&idx_key) {
                        index.push(*idx);
                    } else {
                        let idx_val = index_table.len() as u32;
                        index_table.insert(idx_key, idx_val);
                        vertices.push(EdgeVertex {
                            position: vec3(vertex_buffer, vertex_idx as usize),
                            color: decode_edge_color(colors, color_id),
                        });
                        index.push(idx_val);
                    }
                }
            }

            if start == end { None } else { Some(start..end) }
        }
    }

    pub fn new(device: &wgpu::Device, colors: &ColorCatalog, part: &part_ir::Part) -> Option<Self> {
        let mut data = Vec::new();
        let mut index = Vec::new();
        let mut index_lut = HashMap::new();

        if let Some(range) = Self::expand(
            &part.metadata,
            &mut data,
            &mut index,
            &mut index_lut,
            colors,
            &part.geometry.vertex_buffer,
            &part.geometry.edges,
        ) {
            let vertices = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some(&format!(
                    "Vertex buffer for edge data at {}",
                    part.metadata.name
                )),
                contents: bytemuck::cast_slice(&data),
                usage: wgpu::BufferUsages::VERTEX,
            });

            let (indices, index_format) = create_index_buffer(
                device,
                &format!("Index buffer for edge data at {}", part.metadata.name),
                &index,
                data.len(),
            );

            Some(Self {
                vertices,
                indices,
                range,
                index_format,
            })
        } else {
            None
        }
    }

    pub fn desc() -> wgpu::VertexBufferLayout<'static> {
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<EdgeVertex>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &EdgeVertex::ATTRIBUTES,
        }
    }
}

pub struct OptionalEdgeBuffer {
    pub vertices: wgpu::Buffer,
    pub range: Range<u32>,
}

impl OptionalEdgeBuffer {
    fn expand(
        metadata: &part_ir::PartMetadata,
        vertices: &mut Vec<OptionalEdgeVertex>,
        colors: &ColorCatalog,
        vertex_buffer: &part_ir::VertexBuffer,
        index_buffer: &part_ir::OptionalEdgeBuffer,
    ) -> Option<Range<u32>> {
        if index_buffer.is_empty() {
            None
        } else if !index_buffer.is_valid() {
            eprintln!(
                "{}: Corrupted optional edge buffer. skipping...",
                metadata.name
            );
            None
        } else {
            let start = vertices.len() as u32;
            let end = start + index_buffer.len() as u32;

            for line in index_buffer.lines() {
                let [v1, v2] = line.vertices;
                if ![v1, v2, line.control_1, line.control_2]
                    .iter()
                    .all(|v| vertex_buffer.check_range(&(*v as usize * 3..*v as usize * 3 + 3)))
                {
                    eprintln!(
                        "{}: Corrupted optional edge buffer. skipping...",
                        metadata.name
                    );
                    return None;
                }

                let p1 = vec3(vertex_buffer, v1 as usize);
                let p2 = vec3(vertex_buffer, v2 as usize);
                let control_1 = vec3(vertex_buffer, line.control_1 as usize);
                let control_2 = vec3(vertex_buffer, line.control_2 as usize);
                // Both vertices carry the same line direction; the shader uses it to
                // project the line into screen space.
                let direction = [p2[0] - p1[0], p2[1] - p1[1], p2[2] - p1[2]];
                let color = decode_edge_color(colors, line.color);

                for position in [p1, p2] {
                    vertices.push(OptionalEdgeVertex {
                        position,
                        control_1,
                        control_2,
                        direction,
                        color,
                    });
                }
            }

            if start == end { None } else { Some(start..end) }
        }
    }

    pub fn new(device: &wgpu::Device, colors: &ColorCatalog, part: &part_ir::Part) -> Option<Self> {
        let mut data = Vec::new();

        if let Some(range) = Self::expand(
            &part.metadata,
            &mut data,
            colors,
            &part.geometry.vertex_buffer,
            &part.geometry.optional_edges,
        ) {
            let vertices = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some(&format!(
                    "Vertex buffer for optional edge data at {}",
                    part.metadata.name
                )),
                contents: bytemuck::cast_slice(&data),
                usage: wgpu::BufferUsages::VERTEX,
            });

            Some(Self { vertices, range })
        } else {
            None
        }
    }

    pub fn desc() -> wgpu::VertexBufferLayout<'static> {
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<OptionalEdgeVertex>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &OptionalEdgeVertex::ATTRIBUTES,
        }
    }
}

pub struct Part {
    pub metadata: part_ir::PartMetadata,
    pub mesh: MeshBuffer,
    pub edges: Option<EdgeBuffer>,
    pub optional_edges: Option<OptionalEdgeBuffer>,
    pub bounding_box: BoundingBox3,
}

impl Part {
    pub fn new(part: &part_ir::Part, device: &wgpu::Device, colors: &ColorCatalog) -> Self {
        Self {
            metadata: part.metadata.clone(),
            mesh: MeshBuffer::new(device, part),
            edges: EdgeBuffer::new(device, colors, part),
            optional_edges: OptionalEdgeBuffer::new(device, colors, part),
            bounding_box: part.bounding_box.clone(),
        }
    }
}

pub trait PartQuerier<K> {
    fn get(&self, key: &K) -> Option<&Part>;
}

#[cfg(test)]
mod tests {
    use ldraw::color::{Color, ColorReference, Rgba};
    use ldraw_ir::part::encode_edge_color;

    use super::*;

    fn catalog() -> ColorCatalog {
        let mut colors = ColorCatalog::new();
        colors.insert(
            0,
            Color {
                code: 0,
                color: Rgba::new(0, 0, 0, 255),
                edge: Rgba::new(255, 255, 255, 255),
                ..Default::default()
            },
        );
        colors.insert(
            4,
            Color {
                code: 4,
                color: Rgba::new(255, 0, 0, 255),
                edge: Rgba::new(0, 0, 255, 255),
                ..Default::default()
            },
        );
        colors
    }

    fn color_ref(colors: &ColorCatalog, code: u32) -> ColorReference {
        ColorReference::Color(colors[&code].clone())
    }

    #[test]
    fn decode_sentinels() {
        let colors = catalog();
        let decode = |c: &ColorReference, top: &ColorReference| {
            decode_edge_color(&colors, encode_edge_color(c, top))
        };
        let cur = ColorReference::Current;
        let comp = ColorReference::Complement;
        assert_eq!(decode(&cur, &cur), VERTEX_COLOR_CURRENT);
        assert_eq!(decode(&comp, &cur), VERTEX_COLOR_COMPLEMENT);
        assert_eq!(decode(&cur, &comp), VERTEX_COLOR_COMPLEMENT);
    }

    #[test]
    fn decode_resolved_colors() {
        let colors = catalog();
        let decode = |c: &ColorReference, top: &ColorReference| {
            decode_edge_color(&colors, encode_edge_color(c, top))
        };
        let red = color_ref(&colors, 4);
        let black = color_ref(&colors, 0);
        // 16 under red -> red main color
        assert_eq!(decode(&ColorReference::Current, &red), [255, 0, 0, 255]);
        // 24 under red -> red edge color
        assert_eq!(decode(&ColorReference::Complement, &red), [0, 0, 255, 255]);
        // explicit black -> black main color, not a sentinel
        assert_eq!(decode(&black, &red), [0, 0, 0, 255]);
        // 24 under black -> black edge color
        assert_eq!(
            decode(&ColorReference::Complement, &black),
            [255, 255, 255, 255]
        );
    }

    #[test]
    fn decode_legacy_codes() {
        // Files baked before the fix never set EDGE_COLOR_USE_EDGE; plain codes stay main color.
        let colors = catalog();
        assert_eq!(decode_edge_color(&colors, 4), [255, 0, 0, 255]);
        assert_eq!(
            decode_edge_color(&colors, 0x8000_0000),
            VERTEX_COLOR_CURRENT
        );
        assert_eq!(
            decode_edge_color(&colors, 0x4000_0000),
            VERTEX_COLOR_COMPLEMENT
        );
    }

    #[test]
    fn vertex_sizes() {
        assert_eq!(std::mem::size_of::<MeshVertex>(), 24);
        assert_eq!(std::mem::size_of::<EdgeVertex>(), 16);
        assert_eq!(std::mem::size_of::<OptionalEdgeVertex>(), 52);
    }

    #[test]
    fn mesh_colors() {
        let colors = catalog();
        assert_eq!(
            mesh_vertex_color(&ColorReference::Current),
            VERTEX_COLOR_CURRENT
        );
        assert_eq!(
            mesh_vertex_color(&ColorReference::Complement),
            VERTEX_COLOR_COMPLEMENT
        );
        assert_eq!(mesh_vertex_color(&color_ref(&colors, 4)), [255, 0, 0, 255]);
        // A real color never decodes as a placeholder, even with alpha 0.
        let clear = ColorReference::Color(Color {
            color: Rgba::new(0, 0, 0, 0),
            ..Default::default()
        });
        assert_ne!(mesh_vertex_color(&clear)[3], 0);
    }

    #[test]
    fn normals() {
        use crate::material::Finish;

        assert_eq!(
            pack_normal(&[1.0, -1.0, 0.0], ShadingMaterial::default()),
            [32767, -32767, 0, 0]
        );
        assert_eq!(
            pack_normal(&[2.0, 0.0, 0.0], ShadingMaterial::default())[0],
            32767
        );
        // w carries the material; the shader decodes round(w / 32767 * 32767).
        assert_eq!(pack_normal(&[0.0, 0.0, 1.0], Finish::Metal.into())[3], 5);
        let glow = ShadingMaterial {
            finish: Finish::Metal,
            luminance: 255,
        };
        assert_eq!(pack_normal(&[0.0, 0.0, 1.0], glow)[3], 5 | 255 << 3);
        let n = [0.267_261_24_f32, 0.534_522_5, 0.801_783_7];
        let p = pack_normal(&n, ShadingMaterial::default());
        for i in 0..3 {
            assert!((p[i] as f32 / 32767.0 - n[i]).abs() < 1.0 / 32767.0);
        }
    }
}
