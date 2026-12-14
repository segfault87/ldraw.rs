//! On-disk format of baked parts.
//!
//! A file is an 8-byte header (magic + little-endian format version) followed by an
//! rkyv archive of [`PartRecord`]. The record is a plain mirror of [`Part`] using only
//! rkyv-native types, so the in-memory IR (cgmath vectors, `ColorReference` keys, hash
//! maps) stays independent from the file layout.

use std::{
    collections::HashMap,
    io::{Read, Write},
};

use ldraw::{Vector3, color::ColorReference};
use rkyv::{Archive, Deserialize, Serialize, rancor, util::AlignedVec};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::{
    ColorRuns, EdgeBuffer, MeshBuffer, MeshVertexTable, OptionalEdgeBuffer, Part, PartBufferBundle,
    PartMetadata, VertexBuffer,
};
use crate::{MeshGroupKey, geometry::BoundingBox3};

const PART_FORMAT_MAGIC: [u8; 4] = *b"LDPT";

/// Version history:
/// - 2: per-line edge colors (run-length encoded), per-line optional edge control
///   points without stored direction.
/// - 3: mesh buffers index a shared (position, normal) table.
/// - 4: rkyv encoding (replaces bincode).
pub const PART_FORMAT_VERSION: u32 = 4;

#[derive(Debug)]
pub enum PartFormatError {
    Io(std::io::Error),
    InvalidMagic,
    UnsupportedVersion(u32),
    Encoding(rancor::Error),
}

impl std::fmt::Display for PartFormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::InvalidMagic => write!(f, "not a baked part file"),
            Self::UnsupportedVersion(v) => write!(
                f,
                "unsupported part format version {v} (expected {PART_FORMAT_VERSION})"
            ),
            Self::Encoding(e) => write!(f, "encoding error: {e}"),
        }
    }
}

impl std::error::Error for PartFormatError {}

impl From<std::io::Error> for PartFormatError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<rancor::Error> for PartFormatError {
    fn from(e: rancor::Error) -> Self {
        Self::Encoding(e)
    }
}

#[derive(Archive, Serialize, Deserialize, Debug, PartialEq)]
struct ColoredMeshRecord {
    color: u32,
    bfc: bool,
    indices: Vec<u32>,
}

#[derive(Archive, Serialize, Deserialize, Debug, PartialEq)]
struct PartRecord {
    name: String,
    description: String,
    author: String,
    extras: Vec<(String, String)>,

    vertex_buffer: Vec<f32>,
    mesh_position_indices: Vec<u32>,
    mesh_normal_indices: Vec<u32>,
    uncolored_mesh: Vec<u32>,
    uncolored_without_bfc_mesh: Vec<u32>,
    colored_meshes: Vec<ColoredMeshRecord>,
    edge_vertex_indices: Vec<u32>,
    edge_colors: Vec<(u32, u32)>,
    optional_edge_vertex_indices: Vec<u32>,
    optional_edge_control_1_indices: Vec<u32>,
    optional_edge_control_2_indices: Vec<u32>,
    optional_edge_colors: Vec<(u32, u32)>,

    /// `None` for an empty (null) bounding box.
    bounding_box: Option<([f32; 3], [f32; 3])>,
    rotation_center: [f32; 3],
}

fn to_array(v: &Vector3) -> [f32; 3] {
    [v.x, v.y, v.z]
}

fn to_vector(v: [f32; 3]) -> Vector3 {
    Vector3::new(v[0], v[1], v[2])
}

impl From<&Part> for PartRecord {
    fn from(part: &Part) -> Self {
        let g = &part.geometry;

        // Sort map-derived entries so the same part always produces the same bytes.
        let mut extras: Vec<_> = part
            .metadata
            .extras
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        extras.sort();
        let mut colored_meshes: Vec<_> = g
            .colored_meshes
            .iter()
            .map(|(key, mesh)| ColoredMeshRecord {
                color: key.color_ref.code(),
                bfc: key.bfc,
                indices: mesh.indices.clone(),
            })
            .collect();
        colored_meshes.sort_by_key(|m| (m.color, m.bfc));

        PartRecord {
            name: part.metadata.name.clone(),
            description: part.metadata.description.clone(),
            author: part.metadata.author.clone(),
            extras,
            vertex_buffer: g.vertex_buffer.0.clone(),
            mesh_position_indices: g.mesh_vertices.position_indices.clone(),
            mesh_normal_indices: g.mesh_vertices.normal_indices.clone(),
            uncolored_mesh: g.uncolored_mesh.indices.clone(),
            uncolored_without_bfc_mesh: g.uncolored_without_bfc_mesh.indices.clone(),
            colored_meshes,
            edge_vertex_indices: g.edges.vertex_indices.clone(),
            edge_colors: g.edges.colors.0.clone(),
            optional_edge_vertex_indices: g.optional_edges.vertex_indices.clone(),
            optional_edge_control_1_indices: g.optional_edges.control_1_indices.clone(),
            optional_edge_control_2_indices: g.optional_edges.control_2_indices.clone(),
            optional_edge_colors: g.optional_edges.colors.0.clone(),
            bounding_box: (!part.bounding_box.is_null()).then(|| {
                (
                    to_array(&part.bounding_box.min),
                    to_array(&part.bounding_box.max),
                )
            }),
            rotation_center: to_array(&part.rotation_center),
        }
    }
}

impl From<PartRecord> for Part {
    fn from(r: PartRecord) -> Self {
        let colored_meshes: HashMap<_, _> = r
            .colored_meshes
            .into_iter()
            .map(|m| {
                (
                    // Resolved against a color catalog later, like the serde form.
                    MeshGroupKey {
                        color_ref: ColorReference::Unknown(m.color),
                        bfc: m.bfc,
                    },
                    MeshBuffer { indices: m.indices },
                )
            })
            .collect();

        Part {
            metadata: PartMetadata {
                name: r.name,
                description: r.description,
                author: r.author,
                extras: r.extras.into_iter().collect(),
            },
            geometry: PartBufferBundle {
                vertex_buffer: VertexBuffer(r.vertex_buffer),
                mesh_vertices: MeshVertexTable {
                    position_indices: r.mesh_position_indices,
                    normal_indices: r.mesh_normal_indices,
                },
                uncolored_mesh: MeshBuffer {
                    indices: r.uncolored_mesh,
                },
                uncolored_without_bfc_mesh: MeshBuffer {
                    indices: r.uncolored_without_bfc_mesh,
                },
                colored_meshes,
                edges: EdgeBuffer {
                    vertex_indices: r.edge_vertex_indices,
                    colors: ColorRuns(r.edge_colors),
                },
                optional_edges: OptionalEdgeBuffer {
                    vertex_indices: r.optional_edge_vertex_indices,
                    control_1_indices: r.optional_edge_control_1_indices,
                    control_2_indices: r.optional_edge_control_2_indices,
                    colors: ColorRuns(r.optional_edge_colors),
                },
            },
            bounding_box: match r.bounding_box {
                Some((min, max)) => BoundingBox3::new(&to_vector(min), &to_vector(max)),
                None => BoundingBox3::nil(),
            },
            rotation_center: to_vector(r.rotation_center),
        }
    }
}

const HEADER_LEN: usize = 8;

fn header() -> [u8; HEADER_LEN] {
    let mut header = [0u8; HEADER_LEN];
    header[..4].copy_from_slice(&PART_FORMAT_MAGIC);
    header[4..].copy_from_slice(&PART_FORMAT_VERSION.to_le_bytes());
    header
}

fn check_header(header: &[u8; HEADER_LEN]) -> Result<(), PartFormatError> {
    if header[..4] != PART_FORMAT_MAGIC {
        return Err(PartFormatError::InvalidMagic);
    }
    let version = u32::from_le_bytes(header[4..].try_into().unwrap());
    if version != PART_FORMAT_VERSION {
        return Err(PartFormatError::UnsupportedVersion(version));
    }
    Ok(())
}

fn encode(part: &Part) -> Result<AlignedVec, PartFormatError> {
    Ok(rkyv::to_bytes::<rancor::Error>(&PartRecord::from(part))?)
}

/// Validates and decodes an archive. rkyv requires the archive to be aligned, which is
/// why the header is read separately and the archive gets its own aligned buffer.
fn decode(archive: &AlignedVec) -> Result<Part, PartFormatError> {
    Ok(rkyv::from_bytes::<PartRecord, rancor::Error>(archive)?.into())
}

/// Writes `part` in the versioned baked part format, then flushes `writer`.
pub fn write_part<W: Write>(part: &Part, mut writer: W) -> Result<(), PartFormatError> {
    let archive = encode(part)?;
    writer.write_all(&header())?;
    writer.write_all(&archive)?;
    writer.flush()?;
    Ok(())
}

/// Reads a part written by [`write_part`] or [`write_part_async`]. The archive is
/// validated before use, so corrupted or truncated input yields an error rather than
/// undefined behavior.
pub fn read_part<R: Read>(mut reader: R) -> Result<Part, PartFormatError> {
    let mut header = [0u8; HEADER_LEN];
    reader.read_exact(&mut header)?;
    check_header(&header)?;

    let mut archive = AlignedVec::<16>::new();
    archive.extend_from_reader(&mut reader)?;
    decode(&archive)
}

/// Async counterpart of [`write_part`]. Flushes `writer` when done, which matters for
/// `tokio::io::BufWriter` since it does not flush on drop.
///
/// Encoding runs on the calling task; it is CPU-bound but proportional to the part size.
pub async fn write_part_async<W: AsyncWrite + Unpin>(
    part: &Part,
    mut writer: W,
) -> Result<(), PartFormatError> {
    let archive = encode(part)?;
    writer.write_all(&header()).await?;
    writer.write_all(&archive).await?;
    writer.flush().await?;
    Ok(())
}

/// Async counterpart of [`read_part`].
pub async fn read_part_async<R: AsyncRead + Unpin>(mut reader: R) -> Result<Part, PartFormatError> {
    let mut header = [0u8; HEADER_LEN];
    reader.read_exact(&mut header).await?;
    check_header(&header)?;

    let mut archive = AlignedVec::<16>::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        archive.extend_from_slice(&chunk[..n]);
    }
    decode(&archive)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(bounding_box: BoundingBox3) -> Part {
        let mut colored_meshes = HashMap::new();
        for (color, bfc, indices) in [
            (4, true, vec![0, 1, 2]),
            (4, false, vec![2, 1, 0]),
            (15, true, vec![1, 1, 1]),
        ] {
            colored_meshes.insert(
                MeshGroupKey {
                    color_ref: ColorReference::Unknown(color),
                    bfc,
                },
                MeshBuffer { indices },
            );
        }
        let mut extras = HashMap::new();
        extras.insert("b".to_string(), "2".to_string());
        extras.insert("a".to_string(), "1".to_string());

        Part {
            metadata: PartMetadata {
                name: "3001.dat".into(),
                description: "Brick  2 x  4".into(),
                author: "James Jessiman".into(),
                extras,
            },
            geometry: PartBufferBundle {
                vertex_buffer: VertexBuffer(vec![0.0, 1.0, 2.0, 3.0, 4.0, 5.0, -1.5, 0.25, 8.0]),
                mesh_vertices: MeshVertexTable {
                    position_indices: vec![0, 1, 0],
                    normal_indices: vec![2, 2, 1],
                },
                uncolored_mesh: MeshBuffer {
                    indices: vec![0, 1, 2],
                },
                uncolored_without_bfc_mesh: MeshBuffer::default(),
                colored_meshes,
                edges: EdgeBuffer {
                    vertex_indices: vec![0, 1, 1, 2],
                    colors: ColorRuns(vec![(super::super::EDGE_COLOR_COMPLEMENT, 2)]),
                },
                optional_edges: OptionalEdgeBuffer {
                    vertex_indices: vec![0, 1],
                    control_1_indices: vec![2],
                    control_2_indices: vec![0],
                    colors: ColorRuns(vec![(4, 1)]),
                },
            },
            bounding_box,
            rotation_center: Vector3::new(1.0, 2.0, 3.0),
        }
    }

    fn round_trip(part: &Part) -> Part {
        let mut bytes = vec![];
        write_part(part, &mut bytes).unwrap();
        read_part(&bytes[..]).unwrap()
    }

    #[test]
    fn round_trip_preserves_everything() {
        let bb = BoundingBox3::new(
            &Vector3::new(-1.0, -2.0, -3.0),
            &Vector3::new(4.0, 5.0, 6.0),
        );
        let original = part(bb);
        let read = round_trip(&original);
        // Compare through the record, which covers every field.
        assert_eq!(PartRecord::from(&read), PartRecord::from(&original));
        assert!(!read.bounding_box.is_null());
        assert_eq!(read.bounding_box.min, Vector3::new(-1.0, -2.0, -3.0));
        assert_eq!(read.metadata.extras.get("a").map(String::as_str), Some("1"));
        let key = MeshGroupKey {
            color_ref: ColorReference::Unknown(4),
            bfc: false,
        };
        assert_eq!(read.geometry.colored_meshes[&key].indices, vec![2, 1, 0]);
    }

    #[test]
    fn round_trip_null_bounding_box() {
        let read = round_trip(&part(BoundingBox3::nil()));
        assert!(read.bounding_box.is_null());
    }

    #[test]
    fn output_is_deterministic() {
        let a = part(BoundingBox3::nil());
        let mut first = vec![];
        write_part(&a, &mut first).unwrap();
        // HashMap iteration order differs between instances; the bytes must not.
        for _ in 0..8 {
            let mut again = vec![];
            write_part(&part(BoundingBox3::nil()), &mut again).unwrap();
            assert_eq!(first, again);
        }
    }

    #[test]
    fn truncated_archive_is_rejected() {
        let mut bytes = vec![];
        write_part(&part(BoundingBox3::nil()), &mut bytes).unwrap();
        for len in [bytes.len() - 1, bytes.len() - 16, 12] {
            assert!(matches!(
                read_part(&bytes[..len]),
                Err(PartFormatError::Encoding(_))
            ));
        }
        assert!(matches!(
            read_part(&bytes[..4]),
            Err(PartFormatError::Io(_))
        ));
    }

    #[test]
    fn corrupted_archive_never_panics() {
        let mut bytes = vec![];
        write_part(&part(BoundingBox3::nil()), &mut bytes).unwrap();
        let mut rejected = 0;
        // Every single-byte corruption must either decode or be rejected by validation.
        for i in 8..bytes.len() {
            for value in [0x00, 0x7f, 0xff] {
                let mut corrupted = bytes.clone();
                if corrupted[i] == value {
                    continue;
                }
                corrupted[i] = value;
                if read_part(&corrupted[..]).is_err() {
                    rejected += 1;
                }
            }
        }
        assert!(rejected > 0);
    }

    #[tokio::test]
    async fn async_round_trip_matches_sync() {
        let original = part(BoundingBox3::nil());

        let mut sync_bytes = vec![];
        write_part(&original, &mut sync_bytes).unwrap();
        let mut async_bytes = vec![];
        write_part_async(&original, &mut async_bytes).await.unwrap();
        assert_eq!(sync_bytes, async_bytes);

        let read = read_part_async(&async_bytes[..]).await.unwrap();
        assert_eq!(PartRecord::from(&read), PartRecord::from(&original));
    }

    #[tokio::test]
    async fn async_reads_in_small_chunks() {
        // A reader that returns a few bytes at a time exercises the chunked read loop
        // and partial header reads.
        let original = part(BoundingBox3::nil());
        let mut bytes = vec![];
        write_part(&original, &mut bytes).unwrap();
        let reader = tokio_test_reader(&bytes, 3);
        let read = read_part_async(reader).await.unwrap();
        assert_eq!(PartRecord::from(&read), PartRecord::from(&original));
    }

    #[tokio::test]
    async fn async_buffered_file_round_trip() {
        let path = std::env::temp_dir().join(format!("ldraw-ir-test-{}.part", std::process::id()));
        let original = part(BoundingBox3::nil());
        {
            let file = tokio::fs::File::create(&path).await.unwrap();
            // BufWriter does not flush on drop; write_part_async must flush it.
            write_part_async(&original, tokio::io::BufWriter::new(file))
                .await
                .unwrap();
        }
        let file = tokio::fs::File::open(&path).await.unwrap();
        let read = read_part_async(tokio::io::BufReader::new(file)).await;
        tokio::fs::remove_file(&path).await.unwrap();
        assert_eq!(
            PartRecord::from(&read.unwrap()),
            PartRecord::from(&original)
        );
    }

    #[tokio::test]
    async fn async_errors() {
        let mut bytes = vec![];
        write_part(&part(BoundingBox3::nil()), &mut bytes).unwrap();

        let mut bad_magic = bytes.clone();
        bad_magic[0] = b'X';
        assert!(matches!(
            read_part_async(&bad_magic[..]).await,
            Err(PartFormatError::InvalidMagic)
        ));
        assert!(matches!(
            read_part_async(&bytes[..bytes.len() - 1]).await,
            Err(PartFormatError::Encoding(_))
        ));
        assert!(matches!(
            read_part_async(&bytes[..4]).await,
            Err(PartFormatError::Io(_))
        ));
    }

    /// Async reader yielding at most `step` bytes per read.
    fn tokio_test_reader(bytes: &[u8], step: usize) -> impl AsyncRead + Unpin + '_ {
        struct Chunked<'a> {
            bytes: &'a [u8],
            step: usize,
        }
        impl AsyncRead for Chunked<'_> {
            fn poll_read(
                mut self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                let n = self.step.min(self.bytes.len()).min(buf.remaining());
                buf.put_slice(&self.bytes[..n]);
                self.bytes = &self.bytes[n..];
                std::task::Poll::Ready(Ok(()))
            }
        }
        Chunked { bytes, step }
    }
}
