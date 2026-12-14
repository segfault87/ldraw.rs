use std::{collections::HashMap, ops::Range};

use ldraw::{
    Vector4,
    color::{ColorCatalog, ColorReference},
};
use ldraw_ir::{
    geometry::BoundingBox3,
    part::{self as part_ir, EDGE_COLOR_COMPLEMENT, EDGE_COLOR_CURRENT, EDGE_COLOR_USE_EDGE},
};
use wgpu::util::DeviceExt;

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

/// Decodes an edge color encoded by `ldraw_ir::part::encode_edge_color` into vertex color
/// data. Negative values are sentinels resolved in the shader from instance colors.
fn decode_edge_color(colors: &ColorCatalog, id: u32) -> [f32; 3] {
    match id {
        EDGE_COLOR_CURRENT => [-1.0; 3],
        EDGE_COLOR_COMPLEMENT => [-2.0; 3],
        _ => match colors.get(&(id & !EDGE_COLOR_USE_EDGE)) {
            Some(color) => {
                let c = if id & EDGE_COLOR_USE_EDGE != 0 {
                    &color.edge
                } else {
                    &color.color
                };
                [
                    c.red() as f32 / 255.0,
                    c.green() as f32 / 255.0,
                    c.blue() as f32 / 255.0,
                ]
            }
            None => [0.0; 3],
        },
    }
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

#[derive(Eq, PartialEq, Hash)]
struct MeshVertexIndex {
    vertex: usize,
    normal: usize,
    color: ColorReference,
}

impl MeshBuffer {
    fn expand(
        metadata: &part_ir::PartMetadata,
        vertices: &mut Vec<f32>,
        index: &mut Vec<u32>,
        index_table: &mut HashMap<MeshVertexIndex, u32>,
        vertex_buffer: &part_ir::VertexBuffer,
        index_buffers: Vec<(ColorReference, &part_ir::MeshBuffer)>,
    ) -> Option<Range<u32>> {
        if index_buffers.is_empty() {
            return None;
        }

        let start = index.len() as u32;
        let mut end = start;

        for (color, buffer) in index_buffers {
            if !buffer.is_valid() {
                eprintln!(
                    "{}: Corrupted mesh vertex buffer. skipping...",
                    metadata.name
                );
                return None;
            }

            end += buffer.len() as u32;

            let color_array = match &color {
                ColorReference::Current => vec![-1.0; 4],
                ColorReference::Complement => vec![-2.0; 4],
                ColorReference::Color(c) => {
                    let color: Vector4 = c.color.into();
                    vec![color.x, color.y, color.z, color.w]
                }
                ColorReference::Unknown(_) | ColorReference::Unresolved(_) => {
                    vec![0.0, 0.0, 0.0, 1.0]
                }
            };

            for (vertex_idx, normal_idx) in buffer
                .vertex_indices
                .iter()
                .zip(buffer.normal_indices.iter())
            {
                let vertex_idx = *vertex_idx as usize;
                let normal_idx = *normal_idx as usize;

                let vertex_range = vertex_idx * 3..vertex_idx * 3 + 3;
                let normal_range = normal_idx * 3..normal_idx * 3 + 3;

                if !vertex_buffer.check_range(&vertex_range)
                    || !vertex_buffer.check_range(&normal_range)
                {
                    eprintln!(
                        "{}: Corrupted mesh vertex buffer. skipping...",
                        metadata.name
                    );
                    return None;
                }

                let idx_key = MeshVertexIndex {
                    vertex: vertex_idx,
                    normal: normal_idx,
                    color: color.clone(),
                };

                if let Some(idx) = index_table.get(&idx_key) {
                    index.push(*idx);
                } else {
                    let idx_val = index_table.len() as u32;
                    index_table.insert(idx_key, idx_val);
                    vertices.extend(&vertex_buffer.0[vertex_range]);
                    vertices.extend(&vertex_buffer.0[normal_range]);
                    vertices.extend(&color_array);
                    index.push(idx_val);
                }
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
            vec![(ColorReference::Current, &part.geometry.uncolored_mesh)],
        );
        let uncolored_without_bfc_range = Self::expand(
            &part.metadata,
            &mut data,
            &mut index,
            &mut index_lut,
            &part.geometry.vertex_buffer,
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
            data.len() / 10,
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
            array_stride: std::mem::size_of::<[f32; 10]>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &[
                wgpu::VertexAttribute {
                    offset: 0,
                    shader_location: 0,
                    format: wgpu::VertexFormat::Float32x3,
                },
                wgpu::VertexAttribute {
                    offset: std::mem::size_of::<[f32; 3]>() as wgpu::BufferAddress,
                    shader_location: 1,
                    format: wgpu::VertexFormat::Float32x3,
                },
                wgpu::VertexAttribute {
                    offset: std::mem::size_of::<[f32; 6]>() as wgpu::BufferAddress,
                    shader_location: 2,
                    format: wgpu::VertexFormat::Float32x4,
                },
            ],
        }
    }
}

#[derive(Eq, PartialEq, Hash)]
struct EdgeVertexIndex {
    vertex: usize,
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
        vertices: &mut Vec<f32>,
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

            for (vertex_idx, color_id) in index_buffer
                .vertex_indices
                .iter()
                .zip(index_buffer.colors.iter())
            {
                let vertex_idx = *vertex_idx as usize;
                let vertex_range = vertex_idx * 3..vertex_idx * 3 + 3;
                if !vertex_buffer.check_range(&vertex_range) {
                    eprintln!("{}: Corrupted edge buffer. skipping...", metadata.name);
                    return None;
                }

                let idx_key = EdgeVertexIndex {
                    vertex: vertex_idx,
                    color: *color_id,
                };

                if let Some(idx) = index_table.get(&idx_key) {
                    index.push(*idx);
                } else {
                    let color = decode_edge_color(colors, *color_id);

                    let idx_val = index_table.len() as u32;
                    index_table.insert(idx_key, idx_val);
                    vertices.extend(&vertex_buffer.0[vertex_range]);
                    vertices.extend(&color);
                    index.push(idx_val);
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
                data.len() / 6,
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
            array_stride: std::mem::size_of::<[f32; 6]>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &[
                wgpu::VertexAttribute {
                    offset: 0,
                    shader_location: 0,
                    format: wgpu::VertexFormat::Float32x3,
                },
                wgpu::VertexAttribute {
                    offset: std::mem::size_of::<[f32; 3]>() as wgpu::BufferAddress,
                    shader_location: 1,
                    format: wgpu::VertexFormat::Float32x3,
                },
            ],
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
        vertices: &mut Vec<f32>,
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
            let start = vertices.len() as u32 / 3;
            let end = start + index_buffer.len() as u32;

            for i in 0..index_buffer.vertex_indices.len() {
                let vertex_idx = index_buffer.vertex_indices[i] as usize;
                let control_1_idx = index_buffer.control_1_indices[i] as usize;
                let control_2_idx = index_buffer.control_2_indices[i] as usize;
                let direction_idx = index_buffer.direction_indices[i] as usize;
                let color_id = index_buffer.colors[i];

                let vertex_range = vertex_idx * 3..vertex_idx * 3 + 3;
                let control_1_range = control_1_idx * 3..control_1_idx * 3 + 3;
                let control_2_range = control_2_idx * 3..control_2_idx * 3 + 3;
                let direction_range = direction_idx * 3..direction_idx * 3 + 3;

                if !vertex_buffer.check_range(&vertex_range)
                    || !vertex_buffer.check_range(&control_1_range)
                    || !vertex_buffer.check_range(&control_2_range)
                    || !vertex_buffer.check_range(&direction_range)
                {
                    eprintln!(
                        "{}: Corrupted optional edge buffer. skipping...",
                        metadata.name
                    );
                    return None;
                }

                let color = decode_edge_color(colors, color_id);

                vertices.extend(&vertex_buffer.0[vertex_range]);
                vertices.extend(&vertex_buffer.0[control_1_range]);
                vertices.extend(&vertex_buffer.0[control_2_range]);
                vertices.extend(&vertex_buffer.0[direction_range]);
                vertices.extend(&color);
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
            array_stride: std::mem::size_of::<[f32; 15]>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &[
                wgpu::VertexAttribute {
                    offset: 0,
                    shader_location: 0,
                    format: wgpu::VertexFormat::Float32x3,
                },
                wgpu::VertexAttribute {
                    offset: std::mem::size_of::<[f32; 3]>() as wgpu::BufferAddress,
                    shader_location: 1,
                    format: wgpu::VertexFormat::Float32x3,
                },
                wgpu::VertexAttribute {
                    offset: std::mem::size_of::<[f32; 6]>() as wgpu::BufferAddress,
                    shader_location: 2,
                    format: wgpu::VertexFormat::Float32x3,
                },
                wgpu::VertexAttribute {
                    offset: std::mem::size_of::<[f32; 9]>() as wgpu::BufferAddress,
                    shader_location: 3,
                    format: wgpu::VertexFormat::Float32x3,
                },
                wgpu::VertexAttribute {
                    offset: std::mem::size_of::<[f32; 12]>() as wgpu::BufferAddress,
                    shader_location: 4,
                    format: wgpu::VertexFormat::Float32x3,
                },
            ],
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
        assert_eq!(decode(&cur, &cur), [-1.0; 3]);
        assert_eq!(decode(&comp, &cur), [-2.0; 3]);
        assert_eq!(decode(&cur, &comp), [-2.0; 3]);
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
        assert_eq!(decode(&ColorReference::Current, &red), [1.0, 0.0, 0.0]);
        // 24 under red -> red edge color
        assert_eq!(decode(&ColorReference::Complement, &red), [0.0, 0.0, 1.0]);
        // explicit black -> black main color, not a sentinel
        assert_eq!(decode(&black, &red), [0.0, 0.0, 0.0]);
        // 24 under black -> black edge color
        assert_eq!(decode(&ColorReference::Complement, &black), [1.0, 1.0, 1.0]);
    }

    #[test]
    fn decode_legacy_codes() {
        // Files baked before the fix never set EDGE_COLOR_USE_EDGE; plain codes stay main color.
        let colors = catalog();
        assert_eq!(decode_edge_color(&colors, 4), [1.0, 0.0, 0.0]);
        assert_eq!(decode_edge_color(&colors, 0x8000_0000), [-1.0; 3]);
        assert_eq!(decode_edge_color(&colors, 0x4000_0000), [-2.0; 3]);
    }
}
