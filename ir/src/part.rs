use std::{
    cell::RefCell, collections::HashMap, f32, fmt::Debug, ops::Deref, rc::Rc, sync::Arc, vec::Vec,
};

use cgmath::{AbsDiffEq, InnerSpace, Rad, SquareMatrix};
use kdtree::{KdTree, distance::squared_euclidean};
use ldraw::{
    Matrix4, Vector3, Winding,
    color::{ColorCatalog, ColorReference},
    document::{Document, MultipartDocument},
    elements::{BfcStatement, Command, Meta},
    library::ResolutionResult,
};
use serde::{Deserialize, Serialize};

use crate::{MeshGroupKey, geometry::BoundingBox3};

mod format;

pub use format::{
    PART_FORMAT_VERSION, PartFormatError, read_part, read_part_async, write_part, write_part_async,
};

const NORMAL_BLEND_THRESHOLD: Rad<f32> = Rad(f32::consts::FRAC_PI_6);

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VertexBuffer(pub Vec<f32>);

impl VertexBuffer {
    pub fn check_range(&self, range: &std::ops::Range<usize>) -> bool {
        self.0.len() >= range.end
    }
}

pub struct VertexBufferBuilder {
    vertices: Vec<Vector3>,
    index_table: KdTree<f32, u32, [f32; 3]>,
    current_index: u32,
}

impl Default for VertexBufferBuilder {
    fn default() -> Self {
        Self {
            vertices: Default::default(),
            index_table: KdTree::new(3),
            current_index: 0,
        }
    }
}

impl VertexBufferBuilder {
    pub fn add(&mut self, vertex: Vector3) -> u32 {
        let vertex_ref: &[f32; 3] = vertex.as_ref();
        if let Ok(entries) = self.index_table.nearest(vertex_ref, 1, &squared_euclidean)
            && let Some((dist, index)) = entries.first()
            && dist < &f32::default_epsilon()
        {
            return **index;
        }

        let index = self.current_index;
        match self.index_table.add(*vertex_ref, index) {
            Ok(_) => {
                self.vertices.push(vertex);
                self.current_index += 1;
                index
            }
            Err(e) => {
                panic!("Error adding vertex to vertex buffer: {vertex_ref:?} {e}");
            }
        }
    }

    pub fn add_all(&mut self, vertices: impl Iterator<Item = Vector3>) -> Vec<u32> {
        let mut result = vec![];
        for vertex in vertices {
            result.push(self.add(vertex));
        }
        result
    }

    pub fn build(self) -> VertexBuffer {
        let mut result = Vec::with_capacity(self.vertices.len() * 3);
        for vertex in self.vertices.iter() {
            let vertex: &[f32; 3] = vertex.as_ref();
            result.extend(vertex);
        }
        VertexBuffer(result)
    }
}

/// Unique (position, normal) pairs shared by all mesh buffers of a part.
///
/// Both fields index into the part's `VertexBuffer`. Vertices shared between triangles
/// are stored once here, so each triangle corner needs a single index.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MeshVertexTable {
    pub position_indices: Vec<u32>,
    pub normal_indices: Vec<u32>,
}

impl MeshVertexTable {
    pub fn len(&self) -> usize {
        self.position_indices.len()
    }

    pub fn is_empty(&self) -> bool {
        self.position_indices.is_empty()
    }

    pub fn is_valid(&self) -> bool {
        self.position_indices.len() == self.normal_indices.len()
    }

    /// Returns `(position index, normal index)` of a table entry.
    pub fn get(&self, index: u32) -> Option<(u32, u32)> {
        let index = index as usize;
        Some((
            *self.position_indices.get(index)?,
            *self.normal_indices.get(index)?,
        ))
    }

    fn shrink_to_fit(&mut self) {
        self.position_indices.shrink_to_fit();
        self.normal_indices.shrink_to_fit();
    }
}

#[derive(Default)]
struct MeshVertexTableBuilder {
    table: MeshVertexTable,
    lookup: HashMap<(u32, u32), u32>,
}

impl MeshVertexTableBuilder {
    fn add(&mut self, position: u32, normal: u32) -> u32 {
        *self.lookup.entry((position, normal)).or_insert_with(|| {
            let index = self.table.position_indices.len() as u32;
            self.table.position_indices.push(position);
            self.table.normal_indices.push(normal);
            index
        })
    }

    fn build(mut self) -> MeshVertexTable {
        self.table.shrink_to_fit();
        self.table
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MeshBuffer {
    /// Indices into `PartBufferBundle::mesh_vertices`, three per triangle.
    pub indices: Vec<u32>,
}

impl MeshBuffer {
    pub fn len(&self) -> usize {
        self.indices.len()
    }

    pub fn is_empty(&self) -> bool {
        self.indices.is_empty()
    }

    pub fn add_indices(&mut self, indices: Vec<u32>) {
        self.indices.extend(indices);
    }

    fn shrink_to_fit(&mut self) {
        self.indices.shrink_to_fit();
    }
}

/// Encoding of `EdgeBuffer::colors` / `OptionalEdgeBuffer::colors`.
///
/// Unresolved color 16: use the instance's main color.
pub const EDGE_COLOR_CURRENT: u32 = 0x8000_0000;
/// Unresolved color 24: use the instance's edge color.
pub const EDGE_COLOR_COMPLEMENT: u32 = 0x4000_0000;
/// `code | EDGE_COLOR_USE_EDGE`: use the edge color of `code`.
/// A plain `code` means the main color of `code`.
pub const EDGE_COLOR_USE_EDGE: u32 = 0x2000_0000;

pub fn encode_edge_color(color: &ColorReference, top: &ColorReference) -> u32 {
    if color.is_current() {
        match top.get_color() {
            Some(c) => c.code,
            None if top.is_complement() => EDGE_COLOR_COMPLEMENT,
            None => EDGE_COLOR_CURRENT,
        }
    } else if color.is_complement() {
        match top.get_color() {
            Some(c) => c.code | EDGE_COLOR_USE_EDGE,
            None => EDGE_COLOR_COMPLEMENT,
        }
    } else {
        color.get_color().map_or(0, |c| c.code)
    }
}

/// Run-length encoded per-line colors as `(encoded color, line count)` pairs.
///
/// Lines coming from the same subfile share a color, so runs are long.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColorRuns(pub Vec<(u32, u32)>);

impl ColorRuns {
    pub fn push(&mut self, color: u32) {
        match self.0.last_mut() {
            Some((c, n)) if *c == color => *n += 1,
            _ => self.0.push((color, 1)),
        }
    }

    /// Number of lines covered by all runs.
    pub fn len(&self) -> usize {
        self.0.iter().map(|(_, n)| *n as usize).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Iterates over one color per line.
    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.0
            .iter()
            .flat_map(|&(c, n)| std::iter::repeat_n(c, n as usize))
    }

    fn shrink_to_fit(&mut self) {
        self.0.shrink_to_fit();
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EdgeBuffer {
    /// Two vertex indices per line.
    pub vertex_indices: Vec<u32>,
    /// One color per line, encoded with `encode_edge_color`.
    pub colors: ColorRuns,
}

impl EdgeBuffer {
    pub fn add(
        &mut self,
        vertex_buffer: &mut VertexBufferBuilder,
        a: Vector3,
        b: Vector3,
        color: &ColorReference,
        top: &ColorReference,
    ) {
        self.vertex_indices.push(vertex_buffer.add(a));
        self.vertex_indices.push(vertex_buffer.add(b));
        self.colors.push(encode_edge_color(color, top));
    }

    /// Number of vertices (two per line).
    pub fn len(&self) -> usize {
        self.vertex_indices.len()
    }

    pub fn is_empty(&self) -> bool {
        self.vertex_indices.is_empty()
    }

    pub fn is_valid(&self) -> bool {
        self.vertex_indices.len() == self.colors.len() * 2
    }

    /// Iterates over `([vertex index; 2], color)` per line.
    pub fn lines(&self) -> impl Iterator<Item = ([u32; 2], u32)> + '_ {
        self.vertex_indices
            .chunks_exact(2)
            .zip(self.colors.iter())
            .map(|(v, c)| ([v[0], v[1]], c))
    }

    fn shrink_to_fit(&mut self) {
        self.vertex_indices.shrink_to_fit();
        self.colors.shrink_to_fit();
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct OptionalEdgeBuffer {
    /// Two vertex indices per line.
    pub vertex_indices: Vec<u32>,
    /// One per line.
    pub control_1_indices: Vec<u32>,
    /// One per line.
    pub control_2_indices: Vec<u32>,
    /// One color per line, encoded with `encode_edge_color`.
    pub colors: ColorRuns,
}

pub struct OptionalEdgeLine {
    pub vertices: [u32; 2],
    pub control_1: u32,
    pub control_2: u32,
    pub color: u32,
}

impl OptionalEdgeBuffer {
    #[allow(clippy::too_many_arguments)]
    pub fn add(
        &mut self,
        vertex_buffer: &mut VertexBufferBuilder,
        v1: Vector3,
        v2: Vector3,
        c1: Vector3,
        c2: Vector3,
        color: &ColorReference,
        top: &ColorReference,
    ) {
        self.vertex_indices.push(vertex_buffer.add(v1));
        self.vertex_indices.push(vertex_buffer.add(v2));
        self.control_1_indices.push(vertex_buffer.add(c1));
        self.control_2_indices.push(vertex_buffer.add(c2));
        self.colors.push(encode_edge_color(color, top));
    }

    /// Number of vertices (two per line).
    pub fn len(&self) -> usize {
        self.vertex_indices.len()
    }

    pub fn is_empty(&self) -> bool {
        self.vertex_indices.is_empty()
    }

    pub fn is_valid(&self) -> bool {
        let lines = self.control_1_indices.len();
        self.vertex_indices.len() == lines * 2
            && self.control_2_indices.len() == lines
            && self.colors.len() == lines
    }

    pub fn lines(&self) -> impl Iterator<Item = OptionalEdgeLine> + '_ {
        self.vertex_indices
            .chunks_exact(2)
            .zip(self.control_1_indices.iter())
            .zip(self.control_2_indices.iter())
            .zip(self.colors.iter())
            .map(|(((v, c1), c2), color)| OptionalEdgeLine {
                vertices: [v[0], v[1]],
                control_1: *c1,
                control_2: *c2,
                color,
            })
    }

    fn shrink_to_fit(&mut self) {
        self.vertex_indices.shrink_to_fit();
        self.control_1_indices.shrink_to_fit();
        self.control_2_indices.shrink_to_fit();
        self.colors.shrink_to_fit();
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PartBufferBundle {
    pub vertex_buffer: VertexBuffer,
    pub mesh_vertices: MeshVertexTable,
    pub uncolored_mesh: MeshBuffer,
    pub uncolored_without_bfc_mesh: MeshBuffer,
    pub colored_meshes: HashMap<MeshGroupKey, MeshBuffer>,
    pub edges: EdgeBuffer,
    pub optional_edges: OptionalEdgeBuffer,
}

#[derive(Default)]
pub struct PartBufferBundleBuilder {
    pub vertex_buffer_builder: VertexBufferBuilder,
    mesh_vertices: MeshVertexTableBuilder,
    uncolored_mesh: MeshBuffer,
    uncolored_without_bfc_mesh: MeshBuffer,
    colored_meshes: HashMap<MeshGroupKey, MeshBuffer>,
    edges: EdgeBuffer,
    optional_edges: OptionalEdgeBuffer,
}

impl PartBufferBundleBuilder {
    /// Adds a mesh vertex and returns its index in the mesh vertex table.
    pub fn add_mesh_vertex(&mut self, position: Vector3, normal: Vector3) -> u32 {
        let position = self.vertex_buffer_builder.add(position);
        let normal = self.vertex_buffer_builder.add(normal);
        self.mesh_vertices.add(position, normal)
    }

    fn query_mesh<'a>(&'a mut self, group: &MeshGroupKey) -> Option<&'a mut MeshBuffer> {
        match (&group.color_ref, group.bfc) {
            (ColorReference::Current | ColorReference::Complement, true) => {
                Some(&mut self.uncolored_mesh)
            }
            (ColorReference::Current | ColorReference::Complement, false) => {
                Some(&mut self.uncolored_without_bfc_mesh)
            }
            (ColorReference::Color(_), _) => {
                Some(self.colored_meshes.entry(group.clone()).or_default())
            }
            _ => None,
        }
    }

    pub fn build(mut self) -> PartBufferBundle {
        // Drop Vec growth slack: baked parts can be long-lived (e.g. embedded parts in a model).
        self.uncolored_mesh.shrink_to_fit();
        self.uncolored_without_bfc_mesh.shrink_to_fit();
        for mesh in self.colored_meshes.values_mut() {
            mesh.shrink_to_fit();
        }
        self.colored_meshes.shrink_to_fit();
        self.edges.shrink_to_fit();
        self.optional_edges.shrink_to_fit();

        PartBufferBundle {
            vertex_buffer: self.vertex_buffer_builder.build(),
            mesh_vertices: self.mesh_vertices.build(),
            uncolored_mesh: self.uncolored_mesh,
            uncolored_without_bfc_mesh: self.uncolored_without_bfc_mesh,
            colored_meshes: self.colored_meshes,
            edges: self.edges,
            optional_edges: self.optional_edges,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PartMetadata {
    pub name: String,
    pub description: String,
    pub author: String,
    pub extras: HashMap<String, String>,
}

impl From<&Document> for PartMetadata {
    fn from(document: &Document) -> PartMetadata {
        PartMetadata {
            name: document.name.clone(),
            description: document.description.clone(),
            author: document.author.clone(),
            extras: HashMap::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Part {
    pub metadata: PartMetadata,
    pub geometry: PartBufferBundle,
    pub bounding_box: BoundingBox3,
    pub rotation_center: Vector3,
}

impl Part {
    pub fn new(
        metadata: PartMetadata,
        geometry: PartBufferBundle,
        bounding_box: BoundingBox3,
        rotation_center: Vector3,
    ) -> Self {
        Part {
            metadata,
            geometry,
            bounding_box,
            rotation_center,
        }
    }

    // FIXME: deprecate this
    pub fn resolve_colors(&mut self, colors: &ColorCatalog) {
        let colored_meshes = std::mem::take(&mut self.geometry.colored_meshes);
        self.geometry.colored_meshes = colored_meshes
            .into_iter()
            .map(|(k, v)| {
                let color_ref = match k.color_ref {
                    ColorReference::Unresolved(v) => ColorReference::resolve(v, colors),
                    ColorReference::Unknown(v) => ColorReference::resolve(v, colors),
                    _ => k.color_ref.clone(),
                };
                (
                    MeshGroupKey {
                        color_ref,
                        bfc: k.bfc,
                    },
                    v,
                )
            })
            .collect();
    }
}

#[derive(Clone, Debug, PartialEq)]
struct FaceVertex {
    position: Vector3,
    normal: Vector3,
}

#[derive(Clone, Debug, PartialEq)]
enum FaceVertices {
    Triangle([FaceVertex; 3]),
    Quad([FaceVertex; 4]),
}

impl AbsDiffEq for FaceVertices {
    type Epsilon = f32;

    fn default_epsilon() -> Self::Epsilon {
        f32::default_epsilon()
    }

    fn abs_diff_eq(&self, other: &Self, epsilon: Self::Epsilon) -> bool {
        match (self, other) {
            (FaceVertices::Triangle(lhs), FaceVertices::Triangle(rhs)) => {
                lhs[0].position.abs_diff_eq(&rhs[0].position, epsilon)
                    && lhs[1].position.abs_diff_eq(&rhs[1].position, epsilon)
                    && lhs[2].position.abs_diff_eq(&rhs[2].position, epsilon)
            }
            (FaceVertices::Quad(lhs), FaceVertices::Quad(rhs)) => {
                lhs[0].position.abs_diff_eq(&rhs[0].position, epsilon)
                    && lhs[1].position.abs_diff_eq(&rhs[1].position, epsilon)
                    && lhs[2].position.abs_diff_eq(&rhs[2].position, epsilon)
                    && lhs[3].position.abs_diff_eq(&rhs[3].position, epsilon)
            }
            (_, _) => false,
        }
    }
}

const TRIANGLE_INDEX_ORDER: &[usize] = &[0, 1, 2];
const QUAD_INDEX_ORDER: &[usize] = &[0, 1, 2, 2, 3, 0];

struct FaceIterator<'a> {
    face: &'a FaceVertices,
    iterator: Box<dyn Iterator<Item = &'static usize>>,
}

impl<'a> Iterator for FaceIterator<'a> {
    type Item = &'a FaceVertex;

    fn next(&mut self) -> Option<Self::Item> {
        match self.iterator.next() {
            Some(e) => Some(match self.face {
                FaceVertices::Triangle(v) => &v[*e],
                FaceVertices::Quad(v) => &v[*e],
            }),
            None => None,
        }
    }
}

impl FaceVertices {
    pub fn triangles(&self, reverse: bool) -> FaceIterator<'_> {
        let order = match self {
            FaceVertices::Triangle(_) => TRIANGLE_INDEX_ORDER,
            FaceVertices::Quad(_) => QUAD_INDEX_ORDER,
        };

        let iterator: Box<dyn Iterator<Item = &'static usize>> = if reverse {
            Box::new(order.iter().rev())
        } else {
            Box::new(order.iter())
        };

        FaceIterator {
            face: self,
            iterator,
        }
    }

    pub fn query(&self, index: usize) -> &FaceVertex {
        match self {
            FaceVertices::Triangle(a) => &a[TRIANGLE_INDEX_ORDER[index]],
            FaceVertices::Quad(a) => &a[QUAD_INDEX_ORDER[index]],
        }
    }

    pub fn query_mut(&mut self, index: usize) -> &mut FaceVertex {
        match self {
            FaceVertices::Triangle(a) => a.get_mut(TRIANGLE_INDEX_ORDER[index]).unwrap(),
            FaceVertices::Quad(a) => a.get_mut(QUAD_INDEX_ORDER[index]).unwrap(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Face {
    vertices: FaceVertices,
    winding: Winding,
}

#[derive(Debug)]
struct Adjacency {
    pub faces: Vec<(Rc<RefCell<Face>>, usize)>,
}

impl Adjacency {
    pub fn new() -> Adjacency {
        Adjacency { faces: Vec::new() }
    }

    pub fn add(&mut self, face: Rc<RefCell<Face>>, index: usize) {
        self.faces.push((Rc::clone(&face), index));
    }
}

fn calculate_normal(v1: &Vector3, v2: &Vector3, v3: &Vector3) -> Vector3 {
    let normal = (v2 - v3).cross(v2 - v1).normalize();
    if normal.x.is_nan() || normal.y.is_nan() || normal.z.is_nan() {
        Vector3::new(0.0, 0.0, 0.0)
    } else {
        normal
    }
}

#[derive(Debug)]
struct MeshBuilder {
    pub faces: HashMap<MeshGroupKey, Vec<Rc<RefCell<Face>>>>,
    adjacencies: Vec<Rc<RefCell<Adjacency>>>,
    point_cloud: KdTree<f32, Rc<RefCell<Adjacency>>, [f32; 3]>,
}

impl MeshBuilder {
    pub fn new() -> MeshBuilder {
        MeshBuilder {
            faces: HashMap::new(),
            adjacencies: Vec::new(),
            point_cloud: KdTree::new(3),
        }
    }

    pub fn add(&mut self, group_key: &MeshGroupKey, face: Rc<RefCell<Face>>) {
        let list = self.faces.entry(group_key.clone()).or_default();
        list.push(face.clone());

        for (index, vertex) in face.borrow().vertices.triangles(false).enumerate() {
            let r: &[f32; 3] = vertex.position.as_ref();
            let nearest = match self.point_cloud.iter_nearest_mut(r, &squared_euclidean) {
                Ok(mut v) => match v.next() {
                    Some(vv) => {
                        if vv.0 < f32::default_epsilon() {
                            Some(vv.1)
                        } else {
                            None
                        }
                    }
                    None => None,
                },
                Err(_) => None,
            };

            match nearest {
                Some(e) => {
                    e.borrow_mut().add(Rc::clone(&face), index);
                }
                None => {
                    let adjacency = Rc::new(RefCell::new(Adjacency::new()));
                    adjacency.borrow_mut().add(Rc::clone(&face), index);
                    self.adjacencies.push(Rc::clone(&adjacency));
                    self.point_cloud
                        .add(*vertex.position.as_ref(), adjacency)
                        .unwrap();
                }
            };
        }
    }

    pub fn smooth_normals(&mut self) {
        for adjacency in self.adjacencies.iter() {
            let adjacency = adjacency.borrow_mut();
            let length = adjacency.faces.len();
            let mut flags = vec![false; length];
            let mut marked = Vec::with_capacity(length);
            loop {
                let mut ops = 0;

                for i in 0..length {
                    if !flags[i] {
                        marked.clear();
                        marked.push(i);
                        flags[i] = true;
                        let (face, index) = &adjacency.faces[i];
                        let base_normal = face.borrow().vertices.query(*index).normal;
                        let mut smoothed_normal = base_normal;
                        for (j, flag) in flags.iter_mut().enumerate() {
                            if i != j {
                                let (face, index) = &adjacency.faces[j];
                                let c_normal = face.borrow().vertices.query(*index).normal;
                                let angle = base_normal.angle(c_normal);
                                if angle.0 < f32::default_epsilon() {
                                    *flag = true;
                                }
                                if angle < NORMAL_BLEND_THRESHOLD {
                                    ops += 1;
                                    *flag = true;
                                    marked.push(j);
                                    smoothed_normal += c_normal;
                                }
                            }
                        }

                        if !marked.is_empty() {
                            smoothed_normal /= marked.len() as f32;
                        }

                        for j in marked.iter() {
                            let (face, index) = &adjacency.faces[*j];
                            face.borrow_mut().vertices.query_mut(*index).normal = smoothed_normal;
                        }
                    }
                }

                if ops == 0 {
                    break;
                }
            }
        }
    }

    pub fn bake(&self, builder: &mut PartBufferBundleBuilder, bounding_box: &mut BoundingBox3) {
        let mut bounding_box_min = None;
        let mut bounding_box_max = None;

        for (group_key, faces) in self.faces.iter() {
            let mut indices = vec![];

            for face in faces.iter() {
                for vertex in face.borrow().vertices.triangles(false) {
                    match bounding_box_min {
                        None => {
                            bounding_box_min = Some(vertex.position);
                        }
                        Some(ref mut e) => {
                            if e.x > vertex.position.x {
                                e.x = vertex.position.x;
                            }
                            if e.y > vertex.position.y {
                                e.y = vertex.position.y;
                            }
                            if e.z > vertex.position.z {
                                e.z = vertex.position.z;
                            }
                        }
                    }
                    match bounding_box_max {
                        None => {
                            bounding_box_max = Some(vertex.position);
                        }
                        Some(ref mut e) => {
                            if e.x < vertex.position.x {
                                e.x = vertex.position.x;
                            }
                            if e.y < vertex.position.y {
                                e.y = vertex.position.y;
                            }
                            if e.z < vertex.position.z {
                                e.z = vertex.position.z;
                            }
                        }
                    }

                    indices.push(builder.add_mesh_vertex(vertex.position, vertex.normal));
                }
            }

            if let Some(mesh_buffer) = builder.query_mesh(group_key) {
                mesh_buffer.add_indices(indices);
            } else {
                println!("Skipping unknown color group_key {:?}", group_key);
            }
        }

        if let Some(bounding_box_min) = bounding_box_min
            && let Some(bounding_box_max) = bounding_box_max
        {
            bounding_box.update_point(&bounding_box_min);
            bounding_box.update_point(&bounding_box_max);
        }
    }
}

struct PartBaker<'a> {
    resolutions: &'a ResolutionResult,

    metadata: PartMetadata,
    builder: PartBufferBundleBuilder,
    mesh_builder: MeshBuilder,
    color_stack: Vec<ColorReference>,
}

impl<'a> PartBaker<'a> {
    pub fn traverse<M: Deref<Target = MultipartDocument>>(
        &mut self,
        document: &Document,
        parent: M,
        matrix: Matrix4,
        cull: bool,
        invert: bool,
        local: bool,
    ) {
        let mut local_cull = true;
        let mut winding = Winding::Ccw;
        let bfc_certified = document.bfc.is_certified().unwrap_or(true);
        let mut invert_next = false;

        if bfc_certified {
            winding = match document.bfc.get_winding() {
                Some(e) => e,
                None => Winding::Ccw,
            } ^ invert;
        }

        for cmd in document.commands.iter() {
            match cmd {
                Command::PartReference(cmd) => {
                    let matrix = matrix * cmd.matrix;
                    let invert_child = if cmd.matrix.determinant() < -f32::default_epsilon() {
                        invert == invert_next
                    } else {
                        invert != invert_next
                    };

                    let cull_next = if bfc_certified {
                        cull && local_cull
                    } else {
                        false
                    };

                    let color: ColorReference = match &cmd.color {
                        ColorReference::Current => self.color_stack.last().unwrap().clone(),
                        e => e.clone(),
                    };

                    if let Some(part) = parent.get_subpart(&cmd.name) {
                        self.color_stack.push(color);
                        self.traverse(part, &*parent, matrix, cull_next, invert_child, local);
                        self.color_stack.pop();
                    } else if let Some((document, local)) = self.resolutions.query(&cmd.name, local)
                    {
                        self.color_stack.push(color);
                        self.traverse(
                            &document.body,
                            Arc::clone(&document),
                            matrix,
                            cull_next,
                            invert_child,
                            local,
                        );
                        self.color_stack.pop();
                    }

                    invert_next = false;
                }
                Command::Line(cmd) => {
                    let top = self.color_stack.last().unwrap();

                    self.builder.edges.add(
                        &mut self.builder.vertex_buffer_builder,
                        (matrix * cmd.a).truncate(),
                        (matrix * cmd.b).truncate(),
                        &cmd.color,
                        top,
                    );
                }
                Command::OptionalLine(cmd) => {
                    let top = self.color_stack.last().unwrap();

                    self.builder.optional_edges.add(
                        &mut self.builder.vertex_buffer_builder,
                        (matrix * cmd.a).truncate(),
                        (matrix * cmd.b).truncate(),
                        (matrix * cmd.c).truncate(),
                        (matrix * cmd.d).truncate(),
                        &cmd.color,
                        top,
                    );
                }
                Command::Triangle(cmd) => {
                    let color = match &cmd.color {
                        ColorReference::Current => self.color_stack.last().unwrap(),
                        e => e,
                    };

                    let face = match winding {
                        Winding::Ccw => {
                            let v1 = (matrix * cmd.a).truncate();
                            let v2 = (matrix * cmd.b).truncate();
                            let v3 = (matrix * cmd.c).truncate();
                            let normal = calculate_normal(&v1, &v2, &v3);
                            Face {
                                vertices: FaceVertices::Triangle([
                                    FaceVertex {
                                        position: v1,
                                        normal,
                                    },
                                    FaceVertex {
                                        position: v2,
                                        normal,
                                    },
                                    FaceVertex {
                                        position: v3,
                                        normal,
                                    },
                                ]),
                                winding: Winding::Ccw,
                            }
                        }
                        Winding::Cw => {
                            let v1 = (matrix * cmd.c).truncate();
                            let v2 = (matrix * cmd.b).truncate();
                            let v3 = (matrix * cmd.a).truncate();
                            let normal = calculate_normal(&v1, &v2, &v3);
                            Face {
                                vertices: FaceVertices::Triangle([
                                    FaceVertex {
                                        position: v1,
                                        normal,
                                    },
                                    FaceVertex {
                                        position: v2,
                                        normal,
                                    },
                                    FaceVertex {
                                        position: v3,
                                        normal,
                                    },
                                ]),
                                winding: Winding::Cw,
                            }
                        }
                    };

                    let category = MeshGroupKey {
                        color_ref: color.clone(),
                        bfc: if bfc_certified {
                            cull && local_cull
                        } else {
                            false
                        },
                    };

                    self.mesh_builder
                        .add(&category, Rc::new(RefCell::new(face)));
                }
                Command::Quad(cmd) => {
                    let color = match &cmd.color {
                        ColorReference::Current => self.color_stack.last().unwrap(),
                        e => e,
                    };

                    let face = match winding {
                        Winding::Ccw => {
                            let v1 = (matrix * cmd.a).truncate();
                            let v2 = (matrix * cmd.b).truncate();
                            let v3 = (matrix * cmd.c).truncate();
                            let v4 = (matrix * cmd.d).truncate();
                            let normal = calculate_normal(&v1, &v2, &v3);
                            Face {
                                vertices: FaceVertices::Quad([
                                    FaceVertex {
                                        position: v1,
                                        normal,
                                    },
                                    FaceVertex {
                                        position: v2,
                                        normal,
                                    },
                                    FaceVertex {
                                        position: v3,
                                        normal,
                                    },
                                    FaceVertex {
                                        position: v4,
                                        normal,
                                    },
                                ]),
                                winding: Winding::Ccw,
                            }
                        }
                        Winding::Cw => {
                            let v1 = (matrix * cmd.d).truncate();
                            let v2 = (matrix * cmd.c).truncate();
                            let v3 = (matrix * cmd.b).truncate();
                            let v4 = (matrix * cmd.a).truncate();
                            let normal = calculate_normal(&v1, &v2, &v3);
                            Face {
                                vertices: FaceVertices::Quad([
                                    FaceVertex {
                                        position: v1,
                                        normal,
                                    },
                                    FaceVertex {
                                        position: v2,
                                        normal,
                                    },
                                    FaceVertex {
                                        position: v3,
                                        normal,
                                    },
                                    FaceVertex {
                                        position: v4,
                                        normal,
                                    },
                                ]),
                                winding: Winding::Cw,
                            }
                        }
                    };

                    let category = MeshGroupKey {
                        color_ref: color.clone(),
                        bfc: if bfc_certified {
                            cull && local_cull
                        } else {
                            false
                        },
                    };

                    self.mesh_builder
                        .add(&category, Rc::new(RefCell::new(face)));
                }
                Command::Meta(cmd) => {
                    if let Meta::Bfc(statement) = cmd {
                        match statement {
                            BfcStatement::InvertNext => {
                                invert_next = true;
                            }
                            BfcStatement::NoClip => {
                                local_cull = false;
                            }
                            BfcStatement::Clip(w) => {
                                local_cull = true;
                                if let Some(w) = w {
                                    winding = w ^ invert;
                                }
                            }
                            BfcStatement::Winding(w) => {
                                winding = w ^ invert;
                            }
                        }
                    }
                }
            };
        }
    }

    pub fn bake(mut self) -> Part {
        let mut bounding_box = BoundingBox3::nil();
        self.mesh_builder.smooth_normals();
        self.mesh_builder.bake(&mut self.builder, &mut bounding_box);

        Part::new(
            self.metadata,
            self.builder.build(),
            bounding_box,
            Vector3::new(0.0, 0.0, 0.0),
        )
    }

    pub fn new(metadata: PartMetadata, resolutions: &'a ResolutionResult) -> Self {
        let mut mb = PartBaker {
            resolutions,

            metadata,
            builder: PartBufferBundleBuilder::default(),
            mesh_builder: MeshBuilder::new(),
            color_stack: Vec::new(),
        };

        mb.color_stack.push(ColorReference::Current);

        mb
    }
}

pub fn bake_part_from_multipart_document<D: Deref<Target = MultipartDocument>>(
    document: D,
    resolutions: &ResolutionResult,
    local: bool,
) -> Part {
    let mut baker = PartBaker::new(PartMetadata::from(&document.body), resolutions);

    baker.traverse(
        &document.body,
        &*document,
        Matrix4::identity(),
        true,
        false,
        local,
    );
    baker.bake()
}

pub fn bake_part_from_document(
    document: &Document,
    resolutions: &ResolutionResult,
    local: bool,
) -> Part {
    let mut baker = PartBaker::new(document.into(), resolutions);

    baker.traverse(
        document,
        // NOTE: Workaround as it's a bit tricky to pass parent in Option<T> form
        &MultipartDocument {
            body: Default::default(),
            subparts: HashMap::new(),
        },
        Matrix4::identity(),
        true,
        false,
        local,
    );
    baker.bake()
}

pub trait PartDimensionQuerier<P> {
    fn query_part_dimension(&self, alias: &P) -> Option<BoundingBox3>;
}

#[cfg(test)]
mod tests {
    use ldraw::color::{Color, ColorReference};

    use super::*;

    fn color(code: u32) -> ColorReference {
        ColorReference::Color(Color {
            code,
            ..Default::default()
        })
    }

    #[test]
    fn edge_color_current() {
        assert_eq!(encode_edge_color(&ColorReference::Current, &color(4)), 4);
        assert_eq!(
            encode_edge_color(&ColorReference::Current, &ColorReference::Current),
            EDGE_COLOR_CURRENT
        );
        assert_eq!(
            encode_edge_color(&ColorReference::Current, &ColorReference::Complement),
            EDGE_COLOR_COMPLEMENT
        );
    }

    #[test]
    fn edge_color_complement() {
        assert_eq!(
            encode_edge_color(&ColorReference::Complement, &color(4)),
            4 | EDGE_COLOR_USE_EDGE
        );
        assert_eq!(
            encode_edge_color(&ColorReference::Complement, &ColorReference::Current),
            EDGE_COLOR_COMPLEMENT
        );
    }

    #[test]
    fn edge_color_explicit() {
        assert_eq!(encode_edge_color(&color(15), &color(4)), 15);
        assert_eq!(encode_edge_color(&color(15), &ColorReference::Current), 15);
        // Black (code 0) must not collide with any sentinel.
        assert_eq!(encode_edge_color(&color(0), &ColorReference::Current), 0);
        assert_eq!(
            encode_edge_color(&ColorReference::Complement, &color(0)),
            EDGE_COLOR_USE_EDGE
        );
        assert_ne!(EDGE_COLOR_USE_EDGE, EDGE_COLOR_CURRENT);
        assert_ne!(EDGE_COLOR_USE_EDGE, EDGE_COLOR_COMPLEMENT);
    }

    #[test]
    fn edge_color_unknown() {
        assert_eq!(
            encode_edge_color(&ColorReference::Unknown(9999), &color(4)),
            0
        );
    }

    #[test]
    fn color_runs() {
        let mut runs = ColorRuns::default();
        assert!(runs.is_empty());
        for c in [1, 1, 1, 4, 4, 1] {
            runs.push(c);
        }
        assert_eq!(runs.0, vec![(1, 3), (4, 2), (1, 1)]);
        assert_eq!(runs.len(), 6);
        assert_eq!(runs.iter().collect::<Vec<_>>(), vec![1, 1, 1, 4, 4, 1]);
    }

    fn v(x: f32) -> Vector3 {
        Vector3::new(x, 0.0, 0.0)
    }

    #[test]
    fn edge_lines() {
        let mut vb = VertexBufferBuilder::default();
        let mut edges = EdgeBuffer::default();
        edges.add(&mut vb, v(0.0), v(1.0), &color(4), &ColorReference::Current);
        edges.add(&mut vb, v(1.0), v(2.0), &color(4), &ColorReference::Current);
        edges.add(
            &mut vb,
            v(2.0),
            v(0.0),
            &ColorReference::Complement,
            &ColorReference::Current,
        );
        assert!(edges.is_valid());
        assert_eq!(edges.len(), 6);
        assert_eq!(edges.colors.0.len(), 2);
        assert_eq!(
            edges.lines().collect::<Vec<_>>(),
            vec![([0, 1], 4), ([1, 2], 4), ([2, 0], EDGE_COLOR_COMPLEMENT)]
        );
    }

    #[test]
    fn optional_edge_lines() {
        let mut vb = VertexBufferBuilder::default();
        let mut edges = OptionalEdgeBuffer::default();
        edges.add(
            &mut vb,
            v(0.0),
            v(1.0),
            v(2.0),
            v(3.0),
            &ColorReference::Current,
            &ColorReference::Current,
        );
        assert!(edges.is_valid());
        assert_eq!(edges.len(), 2);
        let lines = edges.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].vertices, [0, 1]);
        assert_eq!((lines[0].control_1, lines[0].control_2), (2, 3));
        assert_eq!(lines[0].color, EDGE_COLOR_CURRENT);
        // The direction is no longer stored in the vertex buffer.
        assert_eq!(vb.build().0.len(), 4 * 3);

        edges.control_2_indices.pop();
        assert!(!edges.is_valid());
    }

    fn sample_part() -> Part {
        let mut builder = PartBufferBundleBuilder::default();
        builder.edges.add(
            &mut builder.vertex_buffer_builder,
            v(0.0),
            v(1.0),
            &color(4),
            &ColorReference::Current,
        );
        builder.optional_edges.add(
            &mut builder.vertex_buffer_builder,
            v(0.0),
            v(1.0),
            v(2.0),
            v(3.0),
            &ColorReference::Current,
            &ColorReference::Current,
        );
        let up = Vector3::new(0.0, 1.0, 0.0);
        let indices = vec![
            builder.add_mesh_vertex(v(5.0), up),
            builder.add_mesh_vertex(v(6.0), up),
            builder.add_mesh_vertex(v(7.0), up),
        ];
        builder.uncolored_mesh.add_indices(indices);
        Part::new(
            PartMetadata {
                name: "test.dat".into(),
                description: "Test".into(),
                author: "".into(),
                extras: HashMap::new(),
            },
            builder.build(),
            BoundingBox3::nil(),
            Vector3::new(0.0, 0.0, 0.0),
        )
    }

    #[test]
    fn part_format_round_trip() {
        let part = sample_part();
        let mut bytes = vec![];
        write_part(&part, &mut bytes).unwrap();
        assert_eq!(&bytes[..4], b"LDPT");

        let read = read_part(&bytes[..]).unwrap();
        assert_eq!(read.metadata.name, "test.dat");
        assert_eq!(read.geometry.vertex_buffer.0, part.geometry.vertex_buffer.0);
        assert_eq!(read.geometry.edges.colors, part.geometry.edges.colors);
        assert_eq!(
            read.geometry.edges.vertex_indices,
            part.geometry.edges.vertex_indices
        );
        assert_eq!(
            read.geometry.optional_edges.control_2_indices,
            part.geometry.optional_edges.control_2_indices
        );
        assert_eq!(
            read.geometry.uncolored_mesh.indices,
            part.geometry.uncolored_mesh.indices
        );
        assert_eq!(
            read.geometry.mesh_vertices.normal_indices,
            part.geometry.mesh_vertices.normal_indices
        );
    }

    #[test]
    fn part_format_rejects_bad_header() {
        let mut bytes = vec![];
        write_part(&sample_part(), &mut bytes).unwrap();

        let mut bad_magic = bytes.clone();
        bad_magic[0] = b'X';
        assert!(matches!(
            read_part(&bad_magic[..]),
            Err(PartFormatError::InvalidMagic)
        ));

        let mut old_version = bytes.clone();
        old_version[4..8].copy_from_slice(&3u32.to_le_bytes());
        assert!(matches!(
            read_part(&old_version[..]),
            Err(PartFormatError::UnsupportedVersion(3))
        ));

        assert!(matches!(
            read_part(&bytes[..bytes.len() - 1]),
            Err(PartFormatError::Encoding(_))
        ));
    }

    #[test]
    fn mesh_vertex_table() {
        let mut builder = PartBufferBundleBuilder::default();
        let up = Vector3::new(0.0, 1.0, 0.0);
        let side = Vector3::new(1.0, 0.0, 0.0);
        let a = builder.add_mesh_vertex(v(0.0), up);
        let b = builder.add_mesh_vertex(v(1.0), up);
        // Same position and normal: shared entry.
        assert_eq!(builder.add_mesh_vertex(v(0.0), up), a);
        // Same position, different normal (hard edge): separate entry.
        let c = builder.add_mesh_vertex(v(0.0), side);
        assert_ne!(c, a);
        builder.uncolored_mesh.add_indices(vec![a, b, c]);

        let bundle = builder.build();
        let table = &bundle.mesh_vertices;
        assert!(table.is_valid());
        assert_eq!(table.len(), 3);
        let (pa, na) = table.get(a).unwrap();
        let (pc, nc) = table.get(c).unwrap();
        assert_eq!(pa, pc);
        assert_ne!(na, nc);
        assert_eq!(table.get(3), None);
    }
}
