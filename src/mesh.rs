use anyhow::{Result, bail};
use clap::ValueEnum;
use half::f16;
use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;
use serde_json::json;
use std::fmt::Write as FmtWrite;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MeshOutputFormat {
    Obj,
    Glb,
    Both,
}

#[derive(Debug, Clone, Copy)]
pub struct BoundingBox {
    pub min: [f32; 3],
    pub max: [f32; 3],
}

#[derive(Debug, Clone)]
pub struct MeshShape {
    pub name: String,
    pub index_offset: usize,
    pub index_count: usize,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ParsedMesh {
    pub source_format: String,
    pub bbox: BoundingBox,
    pub positions: Vec<[f32; 3]>,
    pub uvs: Vec<[f32; 2]>,
    pub indices: Vec<u32>,
    pub shapes: Vec<MeshShape>,
}

/// Parse a PoE1/PoE2 `.smd` (v1, v2, v3/DOLm) or `.fmt` (v4–v8, v9/DOLm) binary mesh
/// and mathematically validate all indices and vertex positions against its header bounding box.
pub fn parse_poe_mesh(path: &Path, bytes: &[u8]) -> Result<Option<ParsedMesh>> {
    if bytes.len() < 40 {
        return Ok(None);
    }
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    match ext.as_str() {
        "smd" => parse_smd(bytes),
        "fmt" => parse_fmt(bytes),
        other => bail!("Unsupported mesh extension: .{other}"),
    }
}

fn parse_smd(bytes: &[u8]) -> Result<Option<ParsedMesh>> {
    let ver = bytes[0];
    match ver {
        1 => parse_legacy_smd(bytes, 1),
        2 => parse_legacy_smd(bytes, 2),
        3 => {
            if bytes.len() < 36 || &bytes[32..36] != b"DOLm" {
                bail!("SMD v3 missing DOLm magic at offset 32");
            }
            let bbox = read_bbox(bytes, 8)?;
            parse_dolm(bytes, 32, bbox, "SMD v3 (DOLm)")
        }
        other => bail!("Unsupported SMD version {other}"),
    }
}

fn parse_fmt(bytes: &[u8]) -> Result<Option<ParsedMesh>> {
    let ver = bytes[0];
    match ver {
        4..=8 => parse_legacy_fmt(bytes, ver),
        9 => {
            if bytes.len() < 35 || &bytes[31..35] != b"DOLm" {
                bail!("FMT v9 missing DOLm magic at offset 31");
            }
            let bbox = read_bbox(bytes, 7)?;
            parse_dolm(bytes, 31, bbox, "FMT v9 (DOLm)")
        }
        other => bail!("Unsupported FMT version {other}"),
    }
}

fn parse_legacy_smd(bytes: &[u8], ver: u8) -> Result<Option<ParsedMesh>> {
    let tri_count = read_u32(bytes, 1)? as usize;
    let vert_count = read_u32(bytes, 5)? as usize;
    if tri_count == 0 || vert_count == 0 {
        return Ok(None);
    }
    let shape_count = read_u16(bytes, 10)? as usize;
    let name_buf_len = read_u32(bytes, 12)? as usize;
    let bbox = read_bbox(bytes, 16)?;

    // SMD v1 has shape table at offset 40; SMD v2 adds a 4-byte u32 before shape table (offset 44).
    let shape_table_off = if ver == 1 { 40usize } else { 44usize };
    let name_buf_off = shape_table_off + shape_count * 8;
    let idx_start = name_buf_off + name_buf_len;

    if idx_start > bytes.len() {
        bail!("SMD v{ver} header exceeds file length");
    }

    // Parse shape names and triangle offsets
    let mut raw_shapes = Vec::with_capacity(shape_count);
    let mut name_cursor = name_buf_off;
    for i in 0..shape_count {
        let off = shape_table_off + i * 8;
        let name_len = read_u32(bytes, off)? as usize;
        let tri_off = read_u32(bytes, off + 4)? as usize;
        let name = if name_cursor + name_len <= idx_start {
            let s = decode_utf16le_lossy(&bytes[name_cursor..name_cursor + name_len]);
            name_cursor += name_len;
            if s.is_empty() {
                format!("shape_{i}")
            } else {
                s
            }
        } else {
            format!("shape_{i}")
        };
        raw_shapes.push((name, tri_off));
    }

    let idx_width = if vert_count > 65535 { 4 } else { 2 };
    let index_count = tri_count * 3;
    let idx_bytes = index_count * idx_width;
    let v_start = idx_start + idx_bytes;

    // SMD v1/v2 vertex layout: 32 bytes (pos f32[3], tangent 4B, normal 4B, uv0 f16[2], bone_idx 4B, bone_wt 4B)
    let stride = 32usize;
    let v_end = v_start + vert_count * stride;
    if v_end > bytes.len() {
        bail!(
            "SMD v{ver} vertex buffer out of bounds (need {v_end}, have {})",
            bytes.len()
        );
    }

    let indices = read_indices(&bytes[idx_start..v_start], index_count, idx_width, vert_count)?;
    let (positions, uvs) = read_vertices(&bytes[v_start..v_end], vert_count, stride, Some(20), bbox)?;

    let shapes = build_shapes_from_tri_offsets(&raw_shapes, tri_count);

    Ok(Some(ParsedMesh {
        source_format: format!("SMD v{ver}"),
        bbox,
        positions,
        uvs,
        indices,
        shapes,
    }))
}

fn parse_legacy_fmt(bytes: &[u8], ver: u8) -> Result<Option<ParsedMesh>> {
    let tri_count = read_u32(bytes, 1)? as usize;
    let vert_count = read_u32(bytes, 5)? as usize;
    if tri_count == 0 || vert_count == 0 {
        return Ok(None);
    }
    let shape_count = read_u16(bytes, 9)? as usize;
    let bbox = read_bbox(bytes, 15)?;

    let idx_width = if vert_count > 65535 { 4 } else { 2 };
    let index_count = tri_count * 3;
    let idx_bytes = index_count * idx_width;

    // Candidate header layouts for legacy FMT v4..v8:
    // - v4..v7: shapes at offset 39, 12 bytes/shape (or 16 bytes/shape)
    // - v8: extra 4-byte u32 at offset 39 + 12 bytes/shape, or 16 bytes/shape
    // Candidate vertex strides: 24B (pos+nt+uv0), 28B (+extra/uv1), 32B (+extra)
    let shape_offsets: Vec<usize> = if ver == 8 {
        vec![39 + 4 + shape_count * 12, 39 + shape_count * 16, 39 + shape_count * 12]
    } else {
        vec![39 + shape_count * 12, 39 + shape_count * 16, 39 + 4 + shape_count * 12]
    };

    for &idx_start in &shape_offsets {
        let v_start = idx_start + idx_bytes;
        if v_start >= bytes.len() {
            continue;
        }
        let Ok(indices) = read_indices(&bytes[idx_start..v_start], index_count, idx_width, vert_count) else {
            continue;
        };
        for &stride in &[24usize, 28, 32] {
            let v_end = v_start + vert_count * stride;
            if v_end > bytes.len() {
                continue;
            }
            if let Ok((positions, uvs)) =
                read_vertices(&bytes[v_start..v_end], vert_count, stride, Some(20), bbox)
            {
                let shapes = vec![MeshShape {
                    name: "mesh_0".to_owned(),
                    index_offset: 0,
                    index_count,
                }];
                return Ok(Some(ParsedMesh {
                    source_format: format!("FMT v{ver} (stride {stride})"),
                    bbox,
                    positions,
                    uvs,
                    indices,
                    shapes,
                }));
            }
        }
    }

    bail!("FMT v{ver}: could not match valid index/vertex layout against header bounding box")
}

/// Parse GGG's shared `DOLm` (Mesh LOD) block used by both `.smd` v3 and `.fmt` v9.
/// Extracts LOD 0 (highest detail).
fn parse_dolm(
    bytes: &[u8],
    dolm_off: usize,
    bbox: BoundingBox,
    container_label: &str,
) -> Result<Option<ParsedMesh>> {
    if dolm_off + 21 > bytes.len() {
        bail!("DOLm header truncated");
    }
    let dolm_ver = read_u16(bytes, dolm_off + 4)?;
    let lod_count = (bytes[dolm_off + 6] as usize).max(1);
    let shape_count = read_u16(bytes, dolm_off + 7)? as usize;
    let fmt_flags = read_u32(bytes, dolm_off + 9)?;
    // Each LOD has an 8-byte header [u32 tri_count, u32 vert_count] starting at dolm_off + 13.
    // LOD 0 (highest detail) is always the first entry at dolm_off + 13.
    let lod_table_end = dolm_off + 13 + lod_count * 8;
    if lod_table_end > bytes.len() {
        bail!("DOLm LOD table truncated");
    }
    let tri_count = read_u32(bytes, dolm_off + 13)? as usize;
    let vert_count = read_u32(bytes, dolm_off + 17)? as usize;

    if tri_count == 0 || vert_count == 0 || (fmt_flags & 0x0008) == 0 {
        return Ok(None);
    }

    let stride = dolm_vertex_stride(fmt_flags);
    if stride < 12 {
        bail!("DOLm format 0x{fmt_flags:04X} produced invalid vertex stride {stride}");
    }

    // Shape entries for LOD 0 sit immediately after the LOD count table: [u32 index_offset, u32 index_count]
    let shape_table_off = lod_table_end;
    let idx_start = shape_table_off + shape_count * 8;
    if idx_start > bytes.len() {
        bail!("DOLm shape table exceeds file bounds");
    }

    let mut shapes = Vec::with_capacity(shape_count);
    for i in 0..shape_count {
        let off = shape_table_off + i * 8;
        let idx_off = read_u32(bytes, off)? as usize;
        let idx_cnt = read_u32(bytes, off + 4)? as usize;
        shapes.push(MeshShape {
            name: format!("shape_{i}"),
            index_offset: idx_off,
            index_count: idx_cnt,
        });
    }

    let index_count = tri_count * 3;
    // Try u16 indices first when vert_count <= 65535; fall back to u32 if flagged or needed.
    let idx_widths: &[usize] = if vert_count > 65535 { &[4] } else { &[2, 4] };

    let uv0_offset = dolm_uv0_offset(fmt_flags);

    for &idx_width in idx_widths {
        let v_start = idx_start + index_count * idx_width;
        let v_end = v_start + vert_count * stride;
        if v_end > bytes.len() {
            continue;
        }
        let Ok(indices) = read_indices(&bytes[idx_start..v_start], index_count, idx_width, vert_count) else {
            continue;
        };
        if let Ok((positions, uvs)) =
            read_vertices(&bytes[v_start..v_end], vert_count, stride, uv0_offset, bbox)
        {
            // Sanity-check shape ranges; fall back to single shape if anything looks odd.
            let shapes_valid = !shapes.is_empty()
                && shapes
                    .iter()
                    .all(|s| s.index_offset + s.index_count <= indices.len());
            let final_shapes = if shapes_valid {
                shapes
            } else {
                vec![MeshShape {
                    name: "mesh_0".to_owned(),
                    index_offset: 0,
                    index_count: indices.len(),
                }]
            };

            return Ok(Some(ParsedMesh {
                source_format: format!("{container_label} v{dolm_ver} fmt=0x{fmt_flags:04X}"),
                bbox,
                positions,
                uvs,
                indices,
                shapes: final_shapes,
            }));
        }
    }

    bail!(
        "DOLm v{dolm_ver} fmt=0x{fmt_flags:04X} (tris={tri_count}, verts={vert_count}, stride={stride}): failed bounding-box validation"
    )
}

fn dolm_vertex_stride(fmt: u32) -> usize {
    let mut stride = 0usize;
    if fmt & 0x0008 != 0 {
        stride += 12; // Position f32[3]
    }
    if fmt & 0x0010 != 0 {
        stride += 8; // Tangent + Normal (packed u8[4] + u8[4])
    }
    if fmt & 0x0020 != 0 {
        stride += 4; // UV0 f16[2]
    }
    if fmt & 0x0001 != 0 {
        stride += 4; // Extra 4-byte attribute
    }
    if fmt & 0x0002 != 0 {
        stride += 4; // Vertex color / extra 4-byte attribute
    }
    if fmt & 0x0004 != 0 {
        stride += 8; // Skinning bone indices u8[4] + weights u8[4]
    }
    if fmt & 0x0040 != 0 {
        stride += 4; // UV1 / extra 4-byte attribute
    }
    if fmt & 0x0080 != 0 {
        stride += 4; // Extra 4-byte attribute
    }
    stride
}

fn dolm_uv0_offset(fmt: u32) -> Option<usize> {
    if fmt & 0x0020 == 0 {
        return None;
    }
    let mut off = 0usize;
    if fmt & 0x0008 != 0 {
        off += 12;
    }
    if fmt & 0x0010 != 0 {
        off += 8;
    }
    Some(off)
}

fn read_bbox(bytes: &[u8], off: usize) -> Result<BoundingBox> {
    if off + 24 > bytes.len() {
        bail!("Bounding box truncated at offset {off}");
    }
    // PoE stores bbox as [min_x, max_x, min_y, max_y, min_z, max_z]
    let min_x = read_f32(bytes, off);
    let max_x = read_f32(bytes, off + 4);
    let min_y = read_f32(bytes, off + 8);
    let max_y = read_f32(bytes, off + 12);
    let min_z = read_f32(bytes, off + 16);
    let max_z = read_f32(bytes, off + 20);
    Ok(BoundingBox {
        min: [min_x.min(max_x), min_y.min(max_y), min_z.min(max_z)],
        max: [min_x.max(max_x), min_y.max(max_y), min_z.max(max_z)],
    })
}

fn read_indices(
    slice: &[u8],
    count: usize,
    width: usize,
    vert_count: usize,
) -> Result<Vec<u32>> {
    let mut out = Vec::with_capacity(count);
    if width == 2 {
        for i in 0..count {
            let idx = u16::from_le_bytes([slice[i * 2], slice[i * 2 + 1]]) as u32;
            if idx as usize >= vert_count {
                bail!("Index {idx} out of vertex bounds ({vert_count})");
            }
            out.push(idx);
        }
    } else {
        for i in 0..count {
            let idx = u32::from_le_bytes(slice[i * 4..i * 4 + 4].try_into().unwrap());
            if idx as usize >= vert_count {
                bail!("Index {idx} out of vertex bounds ({vert_count})");
            }
            out.push(idx);
        }
    }
    Ok(out)
}

fn read_vertices(
    slice: &[u8],
    vert_count: usize,
    stride: usize,
    uv0_off: Option<usize>,
    bbox: BoundingBox,
) -> Result<(Vec<[f32; 3]>, Vec<[f32; 2]>)> {
    let mut positions = Vec::with_capacity(vert_count);
    let mut uvs = Vec::with_capacity(if uv0_off.is_some() { vert_count } else { 0 });

    // Generous tolerance to account for float precision / skinned rest-pose offsets while rejecting garbage strides
    let extent = [
        (bbox.max[0] - bbox.min[0]).abs(),
        (bbox.max[1] - bbox.min[1]).abs(),
        (bbox.max[2] - bbox.min[2]).abs(),
    ];
    let diag = (extent[0] * extent[0] + extent[1] * extent[1] + extent[2] * extent[2]).sqrt();
    let tol = (diag * 0.25).max(5.0);

    let mut out_of_box = 0usize;

    for v in 0..vert_count {
        let base = v * stride;
        let x = read_f32(slice, base);
        let y = read_f32(slice, base + 4);
        let z = read_f32(slice, base + 8);
        if !x.is_finite() || !y.is_finite() || !z.is_finite() {
            bail!("Non-finite vertex position at vertex {v}");
        }
        if x < bbox.min[0] - tol
            || x > bbox.max[0] + tol
            || y < bbox.min[1] - tol
            || y > bbox.max[1] + tol
            || z < bbox.min[2] - tol
            || z > bbox.max[2] + tol
        {
            out_of_box += 1;
        }
        positions.push([x, y, z]);

        if let Some(uoff) = uv0_off {
            if uoff + 4 <= stride {
                let u = f16::from_le_bytes([slice[base + uoff], slice[base + uoff + 1]]).to_f32();
                let v_coord =
                    f16::from_le_bytes([slice[base + uoff + 2], slice[base + uoff + 3]]).to_f32();
                let u = if u.is_finite() { u } else { 0.0 };
                let v_coord = if v_coord.is_finite() { v_coord } else { 0.0 };
                uvs.push([u, v_coord]);
            }
        }
    }

    // Reject if more than 5% of vertices fall outside the padded header bounding box
    if out_of_box * 20 > vert_count.max(1) {
        bail!(
            "Vertex positions failed bounding-box validation ({out_of_box}/{vert_count} outside bbox)"
        );
    }

    Ok((positions, uvs))
}

fn build_shapes_from_tri_offsets(raw_shapes: &[(String, usize)], tri_count: usize) -> Vec<MeshShape> {
    if raw_shapes.is_empty() {
        return vec![MeshShape {
            name: "mesh_0".to_owned(),
            index_offset: 0,
            index_count: tri_count * 3,
        }];
    }
    let mut out = Vec::with_capacity(raw_shapes.len());
    for i in 0..raw_shapes.len() {
        let start_tri = raw_shapes[i].1;
        let end_tri = if i + 1 < raw_shapes.len() {
            raw_shapes[i + 1].1
        } else {
            tri_count
        };
        if end_tri >= start_tri && end_tri <= tri_count {
            out.push(MeshShape {
                name: raw_shapes[i].0.clone(),
                index_offset: start_tri * 3,
                index_count: (end_tri - start_tri) * 3,
            });
        }
    }
    if out.is_empty() {
        out.push(MeshShape {
            name: "mesh_0".to_owned(),
            index_offset: 0,
            index_count: tri_count * 3,
        });
    }
    out
}

/// Export `ParsedMesh` to Wavefront `.obj` text format.
pub fn export_obj(mesh: &ParsedMesh) -> String {
    let mut out = String::with_capacity(mesh.positions.len() * 32 + mesh.indices.len() * 12);
    let _ = writeln!(
        out,
        "# Exported by poe2-unpack ({}, {} verts, {} tris)",
        mesh.source_format,
        mesh.positions.len(),
        mesh.indices.len() / 3
    );

    for p in &mesh.positions {
        let _ = writeln!(out, "v {:.6} {:.6} {:.6}", p[0], p[1], p[2]);
    }
    let has_uv = mesh.uvs.len() == mesh.positions.len();
    if has_uv {
        for uv in &mesh.uvs {
            // Flip V for standard OBJ convention (1.0 - v)
            let _ = writeln!(out, "vt {:.6} {:.6}", uv[0], 1.0 - uv[1]);
        }
    }

    for shape in &mesh.shapes {
        let _ = writeln!(out, "g {}", shape.name.replace([' ', '\r', '\n'], "_"));
        let start = shape.index_offset;
        let end = (start + shape.index_count).min(mesh.indices.len());
        let mut i = start;
        while i + 2 < end {
            let a = mesh.indices[i] + 1;
            let b = mesh.indices[i + 1] + 1;
            let c = mesh.indices[i + 2] + 1;
            if has_uv {
                let _ = writeln!(out, "f {a}/{a} {b}/{b} {c}/{c}");
            } else {
                let _ = writeln!(out, "f {a} {b} {c}");
            }
            i += 3;
        }
    }

    out
}

/// Export `ParsedMesh` to a self-contained binary glTF 2.0 (`.glb`) file.
/// Opens directly in Blender, Windows 3D Viewer, Godot, Unreal, Unity, and Three.js.
pub fn export_glb(mesh: &ParsedMesh) -> Result<Vec<u8>> {
    let mut bin = Vec::new();
    let mut buffer_views = Vec::new();
    let mut accessors = Vec::new();

    // Compute exact min/max for POSITION accessor (required by glTF 2.0 spec)
    let mut min_p = [f32::INFINITY; 3];
    let mut max_p = [f32::NEG_INFINITY; 3];
    for p in &mesh.positions {
        for k in 0..3 {
            min_p[k] = min_p[k].min(p[k]);
            max_p[k] = max_p[k].max(p[k]);
        }
    }

    // 1. POSITION buffer view (target 34962 = ARRAY_BUFFER)
    let pos_off = bin.len();
    for p in &mesh.positions {
        bin.extend_from_slice(&p[0].to_le_bytes());
        bin.extend_from_slice(&p[1].to_le_bytes());
        bin.extend_from_slice(&p[2].to_le_bytes());
    }
    let pos_len = bin.len() - pos_off;
    let pos_bv = buffer_views.len();
    buffer_views.push(json!({
        "buffer": 0,
        "byteOffset": pos_off,
        "byteLength": pos_len,
        "target": 34962
    }));
    let pos_acc = accessors.len();
    accessors.push(json!({
        "bufferView": pos_bv,
        "componentType": 5126, // FLOAT
        "count": mesh.positions.len(),
        "type": "VEC3",
        "min": [min_p[0], min_p[1], min_p[2]],
        "max": [max_p[0], max_p[1], max_p[2]]
    }));

    // 2. Optional TEXCOORD_0 buffer view
    let uv_acc = if mesh.uvs.len() == mesh.positions.len() {
        let uv_off = bin.len();
        for uv in &mesh.uvs {
            bin.extend_from_slice(&uv[0].to_le_bytes());
            bin.extend_from_slice(&uv[1].to_le_bytes());
        }
        let uv_len = bin.len() - uv_off;
        let uv_bv = buffer_views.len();
        buffer_views.push(json!({
            "buffer": 0,
            "byteOffset": uv_off,
            "byteLength": uv_len,
            "target": 34962
        }));
        let acc = accessors.len();
        accessors.push(json!({
            "bufferView": uv_bv,
            "componentType": 5126, // FLOAT
            "count": mesh.uvs.len(),
            "type": "VEC2"
        }));
        Some(acc)
    } else {
        None
    };

    // 3. Index buffer view(s) + primitives per shape
    let mut primitives = Vec::new();
    for shape in &mesh.shapes {
        let start = shape.index_offset;
        let end = (start + shape.index_count).min(mesh.indices.len());
        let count = end.saturating_sub(start);
        if count < 3 {
            continue;
        }
        // Align to 4 bytes
        while bin.len() % 4 != 0 {
            bin.push(0);
        }
        let idx_off = bin.len();
        for &idx in &mesh.indices[start..end] {
            bin.extend_from_slice(&idx.to_le_bytes());
        }
        let idx_len = bin.len() - idx_off;
        let idx_bv = buffer_views.len();
        buffer_views.push(json!({
            "buffer": 0,
            "byteOffset": idx_off,
            "byteLength": idx_len,
            "target": 34963 // ELEMENT_ARRAY_BUFFER
        }));
        let idx_acc = accessors.len();
        accessors.push(json!({
            "bufferView": idx_bv,
            "componentType": 5125, // UNSIGNED_INT
            "count": count,
            "type": "SCALAR"
        }));

        let mut attrs = serde_json::Map::new();
        attrs.insert("POSITION".to_owned(), json!(pos_acc));
        if let Some(ua) = uv_acc {
            attrs.insert("TEXCOORD_0".to_owned(), json!(ua));
        }
        primitives.push(json!({
            "attributes": attrs,
            "indices": idx_acc,
            "mode": 4 // TRIANGLES
        }));
    }

    // Pad BIN buffer to 4-byte boundary
    while bin.len() % 4 != 0 {
        bin.push(0);
    }

    let gltf_json = json!({
        "asset": {
            "version": "2.0",
            "generator": format!("poe2-unpack ({})", mesh.source_format)
        },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "mesh": 0 }],
        "meshes": [{ "primitives": primitives }],
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": buffer_views,
        "accessors": accessors
    });

    let mut json_bytes = serde_json::to_vec(&gltf_json)?;
    // Pad JSON chunk with ASCII spaces (0x20) to 4-byte boundary per glTF 2.0 spec
    while json_bytes.len() % 4 != 0 {
        json_bytes.push(0x20);
    }

    let total_len = 12 + 8 + json_bytes.len() + 8 + bin.len();
    let mut glb = Vec::with_capacity(total_len);
    // GLB header: magic "glTF", version 2, total_len
    glb.extend_from_slice(b"glTF");
    glb.extend_from_slice(&2u32.to_le_bytes());
    glb.extend_from_slice(&(total_len as u32).to_le_bytes());
    // Chunk 0: JSON
    glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x4E4F_534Au32.to_le_bytes()); // "JSON"
    glb.extend_from_slice(&json_bytes);
    // Chunk 1: BIN
    glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x004E_4942u32.to_le_bytes()); // "BIN\0"
    glb.extend_from_slice(&bin);

    Ok(glb)
}

#[derive(Debug, Default)]
pub struct MeshConvertSummary {
    pub total_files: usize,
    pub converted: usize,
    pub empty_meshes: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
}

/// Convert a single `.smd`/`.fmt` file or recursively convert all `.smd`/`.fmt` files under `input`.
pub fn convert_mesh_path(
    input: &Path,
    output_root: Option<&Path>,
    format: MeshOutputFormat,
    skip_existing: bool,
) -> Result<MeshConvertSummary> {
    let mut mesh_files = Vec::new();
    if input.is_file() {
        mesh_files.push(input.to_path_buf());
    } else if input.is_dir() {
        collect_mesh_files_recursive(input, &mut mesh_files)?;
    } else {
        bail!("Input path does not exist: {}", input.display());
    }

    let total_files = mesh_files.len();
    if total_files == 0 {
        return Ok(MeshConvertSummary::default());
    }

    let pb = ProgressBar::new(total_files as u64);
    pb.set_style(
        ProgressStyle::with_template(
            "{spinner:.green} [{elapsed_precise}] [{wide_bar:.cyan/blue}] {pos}/{len} meshes ({eta})",
        )
        .unwrap()
        .progress_chars("#>-"),
    );

    let converted = AtomicUsize::new(0);
    let empty_meshes = AtomicUsize::new(0);
    let skipped = AtomicUsize::new(0);

    let errors: Vec<String> = mesh_files
        .into_par_iter()
        .filter_map(|src| {
            let base_dst = match output_root {
                Some(out_dir) if input.is_dir() => {
                    let rel = src.strip_prefix(input).unwrap_or(&src);
                    out_dir.join(rel)
                }
                Some(out_dir) => {
                    let fname = src.file_name().unwrap_or_default();
                    out_dir.join(fname)
                }
                None => src.clone(),
            };

            let obj_dst = base_dst.with_extension("obj");
            let glb_dst = base_dst.with_extension("glb");

            let already_done = match format {
                MeshOutputFormat::Obj => obj_dst.exists(),
                MeshOutputFormat::Glb => glb_dst.exists(),
                MeshOutputFormat::Both => obj_dst.exists() && glb_dst.exists(),
            };
            if skip_existing && already_done {
                skipped.fetch_add(1, Ordering::Relaxed);
                pb.inc(1);
                return None;
            }

            let raw = match fs::read(&src) {
                Ok(b) => b,
                Err(e) => {
                    pb.inc(1);
                    return Some(format!("read {}: {e}", src.display()));
                }
            };

            let res = match parse_poe_mesh(&src, &raw) {
                Ok(None) => {
                    empty_meshes.fetch_add(1, Ordering::Relaxed);
                    None
                }
                Ok(Some(mesh)) => {
                    if let Some(parent) = base_dst.parent() {
                        if let Err(e) = fs::create_dir_all(parent) {
                            pb.inc(1);
                            return Some(format!("mkdir {}: {e}", parent.display()));
                        }
                    }
                    let mut write_err = None;
                    if matches!(format, MeshOutputFormat::Obj | MeshOutputFormat::Both) {
                        let obj_text = export_obj(&mesh);
                        if let Err(e) = fs::write(&obj_dst, obj_text) {
                            write_err = Some(format!("write {}: {e}", obj_dst.display()));
                        }
                    }
                    if write_err.is_none()
                        && matches!(format, MeshOutputFormat::Glb | MeshOutputFormat::Both)
                    {
                        match export_glb(&mesh) {
                            Ok(glb_bytes) => {
                                if let Err(e) = fs::write(&glb_dst, glb_bytes) {
                                    write_err = Some(format!("write {}: {e}", glb_dst.display()));
                                }
                            }
                            Err(e) => {
                                write_err = Some(format!("glb {}: {e:#}", src.display()));
                            }
                        }
                    }
                    if write_err.is_none() {
                        converted.fetch_add(1, Ordering::Relaxed);
                    }
                    write_err
                }
                Err(e) => Some(format!("{}: {e:#}", src.display())),
            };

            pb.inc(1);
            res
        })
        .collect();

    pb.finish_and_clear();

    Ok(MeshConvertSummary {
        total_files,
        converted: converted.load(Ordering::Relaxed),
        empty_meshes: empty_meshes.load(Ordering::Relaxed),
        skipped: skipped.load(Ordering::Relaxed),
        errors,
    })
}

fn collect_mesh_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_mesh_files_recursive(&path, out)?;
        } else if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
            if ext.eq_ignore_ascii_case("smd") || ext.eq_ignore_ascii_case("fmt") {
                out.push(path);
            }
        }
    }
    Ok(())
}

fn decode_utf16le_lossy(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

#[inline]
fn read_u16(b: &[u8], off: usize) -> Result<u16> {
    if off + 2 > b.len() {
        bail!("Unexpected EOF reading u16 at {off}");
    }
    Ok(u16::from_le_bytes([b[off], b[off + 1]]))
}

#[inline]
fn read_u32(b: &[u8], off: usize) -> Result<u32> {
    if off + 4 > b.len() {
        bail!("Unexpected EOF reading u32 at {off}");
    }
    Ok(u32::from_le_bytes(b[off..off + 4].try_into().unwrap()))
}

#[inline]
fn read_f32(b: &[u8], off: usize) -> f32 {
    f32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dolm_stride_matches_verified_poe2_bitmasks() {
        assert_eq!(dolm_vertex_stride(0x0038), 24);
        assert_eq!(dolm_vertex_stride(0x0238), 24);
        assert_eq!(dolm_vertex_stride(0x003C), 32);
        assert_eq!(dolm_vertex_stride(0x023C), 32);
        assert_eq!(dolm_vertex_stride(0x0278), 28);
        assert_eq!(dolm_vertex_stride(0x027C), 36);
        assert_eq!(dolm_vertex_stride(0x027B), 36);
    }

    #[test]
    fn exports_valid_glb_header_and_obj() {
        let mesh = ParsedMesh {
            source_format: "test".to_owned(),
            bbox: BoundingBox {
                min: [0.0, 0.0, 0.0],
                max: [1.0, 1.0, 0.0],
            },
            positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            uvs: vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]],
            indices: vec![0, 1, 2],
            shapes: vec![MeshShape {
                name: "tri".to_owned(),
                index_offset: 0,
                index_count: 3,
            }],
        };

        let obj = export_obj(&mesh);
        assert!(obj.contains("f 1/1 2/2 3/3"));

        let glb = export_glb(&mesh).unwrap();
        assert_eq!(&glb[0..4], b"glTF");
        assert_eq!(u32::from_le_bytes(glb[4..8].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(glb[8..12].try_into().unwrap()) as usize, glb.len());
    }
}
