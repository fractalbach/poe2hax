use crate::bundle::{SliceRequest, read_bundle_slices};
use crate::index::BundleIndex;
use crate::safety::ReadOnlyBundleStore;
use crate::schema::{ColumnSchema, Poe2Schema, TableSchema};
use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;
use rusqlite::{Connection, params_from_iter};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// 8-byte sentinel separating fixed-width row records from variable-length data in `.datc64`.
pub const DAT_SENTINEL: [u8; 8] = [0xBB; 8];

/// Null row index sentinel in 64-bit `.datc64` `row` and `foreignrow` columns.
pub const NULL_ROW_64: u64 = 0xFEFE_FEFE_FEFE_FEFE;

/// Null enum sentinel in 32-bit `enumrow` columns.
pub const NULL_ENUM_32: u32 = 0xFEFE_FEFE;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DecodeFormat {
    Json,
    Sqlite,
    Both,
}

/// Raw parsed structure of a `.datc64` binary file (schema-independent).
#[derive(Debug)]
pub struct RawDat64<'a> {
    pub row_count: usize,
    pub row_width: usize,
    pub fixed_data: &'a [u8],
    /// Variable-length data section starting *at* the 8-byte `0xBB * 8` sentinel.
    /// (All 64-bit offsets in `.datc64` are relative to the start of the sentinel!)
    pub var_data: &'a [u8],
}

impl<'a> RawDat64<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        if bytes.len() < 12 {
            bail!("datc64 too small ({} bytes)", bytes.len());
        }
        let row_count = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;

        // Locate the `0xBBBBBBBBBBBBBBBB` separator starting at offset 4.
        // Note: if `row_count == 0`, the sentinel sits immediately at offset 4.
        let sentinel_pos = find_sentinel(bytes, row_count)
            .context("Could not locate 0xBBBBBBBBBBBBBBBB sentinel in datc64")?;

        let fixed_len = sentinel_pos - 4;
        let row_width = if row_count == 0 {
            0
        } else {
            if fixed_len % row_count != 0 {
                bail!(
                    "Fixed section length ({fixed_len}) not divisible by row_count ({row_count})"
                );
            }
            fixed_len / row_count
        };

        Ok(Self {
            row_count,
            row_width,
            fixed_data: &bytes[4..sentinel_pos],
            var_data: &bytes[sentinel_pos..],
        })
    }

    pub fn row_slice(&self, row_idx: usize) -> &'a [u8] {
        let start = row_idx * self.row_width;
        &self.fixed_data[start..start + self.row_width]
    }
}

/// Find the sentinel position where `(pos - 4)` is evenly divisible by `row_count`.
fn find_sentinel(bytes: &[u8], row_count: usize) -> Option<usize> {
    if row_count == 0 {
        return if bytes.len() >= 12 && bytes[4..12] == DAT_SENTINEL {
            Some(4)
        } else {
            None
        };
    }

    // Search for `DAT_SENTINEL` in `bytes[4..]`. Normally the first occurrence whose
    // `(pos - 4) % row_count == 0` is the real boundary (extremely rare for row data to
    // contain 8 consecutive 0xBB bytes at a row-aligned offset).
    let mut i = 4usize;
    while i + 8 <= bytes.len() {
        if bytes[i..i + 8] == DAT_SENTINEL && (i - 4) % row_count == 0 {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[derive(Debug, Clone)]
pub enum TableAuditStatus {
    /// Exact row_width match + all string & array pointers verified in bounds.
    Verified {
        row_count: usize,
        row_width: usize,
    },
    /// File has 0 rows (cannot confirm row_width from binary, but schema exists).
    EmptyTable { expected_width: usize },
    /// Binary row_width != schema expected_row_width.
    WidthMismatch {
        row_count: usize,
        actual_width: usize,
        expected_width: usize,
    },
    /// Row width matched, but at least one string/array pointer fell out of bounds or wasn't valid UTF-16LE.
    PointerWarning {
        row_count: usize,
        row_width: usize,
        reason: String,
    },
    /// Table name not present in `schema.min.json` (for PoE2 `validFor & 2`).
    Unmapped {
        row_count: usize,
        actual_width: usize,
    },
    /// Failed to parse binary `.datc64` container.
    ParseError(String),
}

#[derive(Debug, Clone)]
pub struct TableAuditResult {
    pub virtual_path: String,
    pub table_name: String,
    pub status: TableAuditStatus,
}

/// Audit a single `.datc64` binary against `Poe2Schema`.
pub fn audit_dat_bytes(
    virtual_path: &str,
    bytes: &[u8],
    schema: &Poe2Schema,
) -> TableAuditResult {
    let table_name = dat_table_name_from_path(virtual_path);
    let raw = match RawDat64::parse(bytes) {
        Ok(r) => r,
        Err(e) => {
            return TableAuditResult {
                virtual_path: virtual_path.to_owned(),
                table_name,
                status: TableAuditStatus::ParseError(format!("{e:#}")),
            };
        }
    };

    let Some(table_schema) = schema.get_table(&table_name) else {
        return TableAuditResult {
            virtual_path: virtual_path.to_owned(),
            table_name,
            status: TableAuditStatus::Unmapped {
                row_count: raw.row_count,
                actual_width: raw.row_width,
            },
        };
    };

    let expected_width = match table_schema.expected_row_width() {
        Ok(w) => w,
        Err(e) => {
            return TableAuditResult {
                virtual_path: virtual_path.to_owned(),
                table_name,
                status: TableAuditStatus::ParseError(format!("{e:#}")),
            };
        }
    };

    if raw.row_count == 0 {
        return TableAuditResult {
            virtual_path: virtual_path.to_owned(),
            table_name,
            status: TableAuditStatus::EmptyTable { expected_width },
        };
    }

    if raw.row_width != expected_width {
        return TableAuditResult {
            virtual_path: virtual_path.to_owned(),
            table_name,
            status: TableAuditStatus::WidthMismatch {
                row_count: raw.row_count,
                actual_width: raw.row_width,
                expected_width,
            },
        };
    }

    // Stage 2: Pointer & UTF-16LE bounds check across every row!
    if let Err(reason) = validate_pointers(&raw, table_schema) {
        return TableAuditResult {
            virtual_path: virtual_path.to_owned(),
            table_name,
            status: TableAuditStatus::PointerWarning {
                row_count: raw.row_count,
                row_width: raw.row_width,
                reason,
            },
        };
    }

    TableAuditResult {
        virtual_path: virtual_path.to_owned(),
        table_name,
        status: TableAuditStatus::Verified {
            row_count: raw.row_count,
            row_width: raw.row_width,
        },
    }
}

fn validate_pointers(raw: &RawDat64<'_>, table: &TableSchema) -> std::result::Result<(), String> {
    // Precompute column byte offsets
    let mut col_offsets = Vec::with_capacity(table.columns.len());
    let mut off = 0usize;
    for col in &table.columns {
        let sz = col.row_byte_size().map_err(|e| e.to_string())?;
        col_offsets.push((off, col));
        off += sz;
    }

    for r in 0..raw.row_count {
        let row = raw.row_slice(r);
        for &(col_off, col) in &col_offsets {
            if col.array {
                let count = u64::from_le_bytes(row[col_off..col_off + 8].try_into().unwrap());
                let ptr = u64::from_le_bytes(row[col_off + 8..col_off + 16].try_into().unwrap());
                if count > 0 {
                    let elem_sz = if col.col_type == "array" {
                        1usize
                    } else {
                        col.scalar_byte_size().map_err(|e| e.to_string())?
                    };
                    let total = count
                        .checked_mul(elem_sz as u64)
                        .ok_or_else(|| format!("row {r} col {:?}: array size overflow", col.name))?;
                    let end = ptr
                        .checked_add(total)
                        .ok_or_else(|| format!("row {r} col {:?}: array ptr overflow", col.name))?;
                    if ptr < 8 || end > raw.var_data.len() as u64 {
                        return Err(format!(
                            "row {r} col {:?}: array ptr {ptr}..{end} out of var_data (len {})",
                            col.name,
                            raw.var_data.len()
                        ));
                    }
                    if col.col_type == "string" {
                        let base = ptr as usize;
                        for j in 0..count as usize {
                            let s_ptr = u64::from_le_bytes(
                                raw.var_data[base + j * 8..base + j * 8 + 8]
                                    .try_into()
                                    .unwrap(),
                            );
                            read_utf16_string(raw.var_data, s_ptr).map_err(|e| {
                                format!("row {r} col {:?}[{j}]: {e}", col.name)
                            })?;
                        }
                    }
                }
            } else if col.col_type == "string" {
                let ptr = u64::from_le_bytes(row[col_off..col_off + 8].try_into().unwrap());
                read_utf16_string(raw.var_data, ptr)
                    .map_err(|e| format!("row {r} col {:?}: {e}", col.name))?;
            }
        }
    }
    Ok(())
}

fn read_utf16_string(var_data: &[u8], offset: u64) -> std::result::Result<String, String> {
    let off = offset as usize;
    if off < 8 || off + 2 > var_data.len() {
        return Err(format!(
            "string offset {offset} out of var_data bounds (len {})",
            var_data.len()
        ));
    }
    let mut units = Vec::new();
    let mut pos = off;
    loop {
        if pos + 2 > var_data.len() {
            return Err(format!("unterminated UTF-16 string at offset {offset}"));
        }
        let u = u16::from_le_bytes([var_data[pos], var_data[pos + 1]]);
        pos += 2;
        if u == 0 {
            break;
        }
        units.push(u);
    }
    Ok(String::from_utf16_lossy(&units))
}

/// Decode a verified `.datc64` file into a `Vec<Map<String, Value>>` (one JSON object per row).
pub fn decode_dat_rows(raw: &RawDat64<'_>, table: &TableSchema) -> Result<Vec<Map<String, Value>>> {
    let mut col_layout = Vec::with_capacity(table.columns.len());
    let mut off = 0usize;
    let mut used_names: HashMap<String, usize> = HashMap::new();
    for (idx, col) in table.columns.iter().enumerate() {
        let sz = col.row_byte_size()?;
        let base_name = col.resolved_name(idx);
        let count = used_names.entry(base_name.clone()).or_insert(0);
        let col_name = if *count == 0 {
            base_name
        } else {
            format!("{base_name}_{count}")
        };
        *count += 1;
        col_layout.push((off, col_name, col));
        off += sz;
    }

    let mut rows = Vec::with_capacity(raw.row_count);
    for r in 0..raw.row_count {
        let row = raw.row_slice(r);
        let mut obj = Map::with_capacity(col_layout.len() + 1);
        obj.insert("_row".to_owned(), json!(r));

        for (col_off, col_name, col) in &col_layout {
            let val = decode_cell(row, *col_off, raw.var_data, col)?;
            obj.insert(col_name.clone(), val);
        }
        rows.push(obj);
    }

    Ok(rows)
}

fn decode_cell(row: &[u8], off: usize, var_data: &[u8], col: &ColumnSchema) -> Result<Value> {
    if col.array {
        let count = u64::from_le_bytes(row[off..off + 8].try_into().unwrap()) as usize;
        let ptr = u64::from_le_bytes(row[off + 8..off + 16].try_into().unwrap());
        if count == 0 {
            return Ok(Value::Array(Vec::new()));
        }
        if col.col_type == "array" {
            return Ok(json!({ "count": count, "offset": ptr }));
        }
        let elem_sz = col.scalar_byte_size()?;
        let base = ptr as usize;
        let mut items = Vec::with_capacity(count);
        for i in 0..count {
            let v = decode_scalar(var_data, base + i * elem_sz, var_data, col)?;
            items.push(v);
        }
        return Ok(Value::Array(items));
    }

    decode_scalar(row, off, var_data, col)
}

fn decode_scalar(buf: &[u8], off: usize, var_data: &[u8], col: &ColumnSchema) -> Result<Value> {
    if col.interval {
        let single_sz = col.scalar_byte_size()? / 2;
        let a = decode_primitive(buf, off, var_data, &col.col_type)?;
        let b = decode_primitive(buf, off + single_sz, var_data, &col.col_type)?;
        return Ok(Value::Array(vec![a, b]));
    }
    decode_primitive(buf, off, var_data, &col.col_type)
}

fn decode_primitive(buf: &[u8], off: usize, var_data: &[u8], ty: &str) -> Result<Value> {
    let v = match ty {
        "bool" => Value::Bool(buf[off] != 0),
        "i8" => json!(buf[off] as i8),
        "u8" => json!(buf[off]),
        "i16" => json!(i16::from_le_bytes(buf[off..off + 2].try_into().unwrap())),
        "u16" => json!(u16::from_le_bytes(buf[off..off + 2].try_into().unwrap())),
        "i32" => json!(i32::from_le_bytes(buf[off..off + 4].try_into().unwrap())),
        "u32" => json!(u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())),
        "enumrow" => {
            let raw = u32::from_le_bytes(buf[off..off + 4].try_into().unwrap());
            if raw == NULL_ENUM_32 {
                Value::Null
            } else {
                json!(raw)
            }
        }
        "f32" => {
            let f = f32::from_le_bytes(buf[off..off + 4].try_into().unwrap());
            if f.is_finite() {
                json!(f)
            } else {
                Value::Null
            }
        }
        "i64" => json!(i64::from_le_bytes(buf[off..off + 8].try_into().unwrap())),
        "u64" => json!(u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())),
        "f64" => {
            let f = f64::from_le_bytes(buf[off..off + 8].try_into().unwrap());
            if f.is_finite() {
                json!(f)
            } else {
                Value::Null
            }
        }
        "string" => {
            let ptr = u64::from_le_bytes(buf[off..off + 8].try_into().unwrap());
            let s = read_utf16_string(var_data, ptr).map_err(anyhow::Error::msg)?;
            Value::String(s)
        }
        "row" | "foreignrow" => {
            // Both `row` (8B) and `foreignrow` (16B: [row_idx, table_ptr]) store the row index in the first 8 bytes.
            let idx = u64::from_le_bytes(buf[off..off + 8].try_into().unwrap());
            if idx == NULL_ROW_64 {
                Value::Null
            } else {
                json!(idx)
            }
        }
        other => bail!("Unsupported primitive type: {other:?}"),
    };
    Ok(v)
}

/// Extract canonical table name from a virtual path like `data/balance/baseitemtypes.datc64` -> `baseitemtypes`.
pub fn dat_table_name_from_path(path: &str) -> String {
    let fname = path.rsplit(['/', '\\']).next().unwrap_or(path);
    fname
        .strip_suffix(".datc64")
        .or_else(|| fname.strip_suffix(".DATC64"))
        .or_else(|| fname.strip_suffix(".dat64"))
        .unwrap_or(fname)
        .to_owned()
}

/// Collect base (English) `.datc64` entries directly from `BundleIndex`.
/// Skips localized mirror directories (`data/balance/<lang>/` and `data/<lang>/`).
pub fn collect_base_dat_entries(index: &BundleIndex) -> Vec<(String, u32, u32, u32)> {
    const LOCALE_SEGMENTS: &[&str] = &[
        "/french/",
        "/german/",
        "/japanese/",
        "/korean/",
        "/portuguese/",
        "/russian/",
        "/simplified chinese/",
        "/spanish/",
        "/thai/",
        "/traditional chinese/",
    ];

    let mut out = Vec::new();
    for f in &index.files {
        let lower = f.path.to_ascii_lowercase();
        if !lower.ends_with(".datc64") {
            continue;
        }
        if LOCALE_SEGMENTS.iter().any(|seg| lower.contains(seg)) {
            continue;
        }
        out.push((f.path.clone(), f.bundle_index, f.offset, f.size));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Read all base `.datc64` files directly from `ReadOnlyBundleStore` in memory and audit them.
pub fn run_verify_schema(
    store: &ReadOnlyBundleStore,
    index: &BundleIndex,
    schema: &Poe2Schema,
) -> Result<Vec<TableAuditResult>> {
    let entries = collect_base_dat_entries(index);
    let mut by_bundle: HashMap<u32, Vec<(String, u32, u32)>> = HashMap::new();
    for (path, b_idx, off, sz) in entries {
        by_bundle.entry(b_idx).or_default().push((path, off, sz));
    }

    let jobs: Vec<(u32, Vec<(String, u32, u32)>)> = by_bundle.into_iter().collect();
    let mut results: Vec<TableAuditResult> = jobs
        .into_par_iter()
        .flat_map(|(b_idx, items)| {
            let bundle_name = &index.bundles[b_idx as usize].name;
            let mut file = match store.open_bundle_readonly(bundle_name) {
                Ok(f) => f,
                Err(e) => {
                    return items
                        .into_iter()
                        .map(|(p, _, _)| TableAuditResult {
                            table_name: dat_table_name_from_path(&p),
                            virtual_path: p,
                            status: TableAuditStatus::ParseError(format!("{e:#}")),
                        })
                        .collect::<Vec<_>>();
                }
            };
            let reqs: Vec<SliceRequest> = items
                .iter()
                .map(|(_, off, sz)| SliceRequest {
                    offset: *off,
                    size: *sz,
                })
                .collect();
            let blobs = match read_bundle_slices(&mut file, &reqs) {
                Ok(b) => b,
                Err(e) => {
                    return items
                        .into_iter()
                        .map(|(p, _, _)| TableAuditResult {
                            table_name: dat_table_name_from_path(&p),
                            virtual_path: p,
                            status: TableAuditStatus::ParseError(format!("{e:#}")),
                        })
                        .collect::<Vec<_>>();
                }
            };
            items
                .into_iter()
                .zip(blobs)
                .map(|((path, _, _), bytes)| audit_dat_bytes(&path, &bytes, schema))
                .collect::<Vec<_>>()
        })
        .collect();

    results.sort_by(|a, b| a.virtual_path.cmp(&b.virtual_path));
    Ok(results)
}

#[derive(Debug, Default)]
pub struct DecodeSummary {
    pub decoded_tables: usize,
    pub total_rows: usize,
    pub skipped_mismatched: usize,
    pub skipped_unmapped: usize,
    pub empty_tables: usize,
}

/// Decode all verified PoE2 `.datc64` tables directly from `ReadOnlyBundleStore` into JSON and/or SQLite.
pub fn run_decode_dat(
    store: &ReadOnlyBundleStore,
    index: &BundleIndex,
    schema: &Poe2Schema,
    output_dir: &Path,
    format: DecodeFormat,
    table_filter: Option<&str>,
) -> Result<DecodeSummary> {
    let entries = collect_base_dat_entries(index);
    let filtered: Vec<(String, u32, u32, u32)> = match table_filter {
        Some(f) => {
            let needle = f.to_ascii_lowercase();
            entries
                .into_iter()
                .filter(|(p, _, _, _)| p.to_ascii_lowercase().contains(&needle))
                .collect()
        }
        None => entries,
    };

    let json_dir = output_dir.join("json");
    if matches!(format, DecodeFormat::Json | DecodeFormat::Both) {
        fs::create_dir_all(&json_dir)?;
    }

    let mut sqlite_conn = if matches!(format, DecodeFormat::Sqlite | DecodeFormat::Both) {
        fs::create_dir_all(output_dir)?;
        let db_path: PathBuf = output_dir.join("poe2.sqlite");
        if db_path.exists() {
            fs::remove_file(&db_path)?;
        }
        let conn = Connection::open(&db_path)
            .with_context(|| format!("Failed creating SQLite DB at {}", db_path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = OFF;
             PRAGMA synchronous = OFF;
             PRAGMA temp_store = MEMORY;
             CREATE TABLE _meta (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE _audit (table_name TEXT, virtual_path TEXT, status TEXT, row_count INTEGER, row_width INTEGER);",
        )?;
        conn.execute(
            "INSERT INTO _meta (key, value) VALUES (?1, ?2)",
            ("schema_version", schema.version.to_string()),
        )?;
        conn.execute(
            "INSERT INTO _meta (key, value) VALUES (?1, ?2)",
            ("schema_created_at", schema.created_at.to_string()),
        )?;
        Some(conn)
    } else {
        None
    };

    // Group reads by bundle
    let mut by_bundle: HashMap<u32, Vec<(String, u32, u32)>> = HashMap::new();
    for (path, b_idx, off, sz) in &filtered {
        by_bundle
            .entry(*b_idx)
            .or_default()
            .push((path.clone(), *off, *sz));
    }

    let pb = ProgressBar::new(filtered.len() as u64);
    pb.set_style(
        ProgressStyle::with_template(
            "{spinner:.green} [{elapsed_precise}] [{wide_bar:.cyan/blue}] {pos}/{len} tables ({eta})",
        )
        .unwrap()
        .progress_chars("#>-"),
    );

    // Parallel read + audit + decode
    let jobs: Vec<(u32, Vec<(String, u32, u32)>)> = by_bundle.into_iter().collect();
    let decoded_items: Vec<(TableAuditResult, Option<(String, Vec<String>, Vec<Map<String, Value>>)>)> = jobs
        .into_par_iter()
        .flat_map(|(b_idx, items)| {
            let bundle_name = &index.bundles[b_idx as usize].name;
            let mut file = match store.open_bundle_readonly(bundle_name) {
                Ok(f) => f,
                Err(e) => {
                    pb.inc(items.len() as u64);
                    return items
                        .into_iter()
                        .map(|(p, _, _)| {
                            (
                                TableAuditResult {
                                    table_name: dat_table_name_from_path(&p),
                                    virtual_path: p,
                                    status: TableAuditStatus::ParseError(format!("{e:#}")),
                                },
                                None,
                            )
                        })
                        .collect::<Vec<_>>();
                }
            };
            let reqs: Vec<SliceRequest> = items
                .iter()
                .map(|(_, off, sz)| SliceRequest {
                    offset: *off,
                    size: *sz,
                })
                .collect();
            let blobs = match read_bundle_slices(&mut file, &reqs) {
                Ok(b) => b,
                Err(e) => {
                    pb.inc(items.len() as u64);
                    return items
                        .into_iter()
                        .map(|(p, _, _)| {
                            (
                                TableAuditResult {
                                    table_name: dat_table_name_from_path(&p),
                                    virtual_path: p,
                                    status: TableAuditStatus::ParseError(format!("{e:#}")),
                                },
                                None,
                            )
                        })
                        .collect::<Vec<_>>();
                }
            };

            let mut out = Vec::with_capacity(items.len());
            for ((path, _, _), bytes) in items.into_iter().zip(blobs) {
                let audit = audit_dat_bytes(&path, &bytes, schema);
                let payload = match &audit.status {
                    TableAuditStatus::Verified { .. } => {
                        let ts = schema.get_table(&audit.table_name).unwrap();
                        if let Ok(raw) = RawDat64::parse(&bytes) {
                            if let Ok(rows) = decode_dat_rows(&raw, ts) {
                                // Write JSON immediately in parallel if requested!
                                if matches!(format, DecodeFormat::Json | DecodeFormat::Both) {
                                    let jp = json_dir.join(format!("{}.json", ts.name));
                                    if let Ok(text) = serde_json::to_string_pretty(&rows) {
                                        let _ = fs::write(jp, text);
                                    }
                                }
                                let cols = collect_unique_col_names(ts);
                                Some((ts.name.clone(), cols, rows))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                pb.inc(1);
                out.push((audit, payload));
            }
            out
        })
        .collect();

    pb.finish_and_clear();

    let mut summary = DecodeSummary::default();
    let mut created_sql_tables: HashMap<String, usize> = HashMap::new();

    if let Some(conn) = sqlite_conn.as_mut() {
        let tx = conn.transaction()?;
        for (audit, payload) in &decoded_items {
            match &audit.status {
                TableAuditStatus::Verified {
                    row_count,
                    row_width,
                } => {
                    tx.execute(
                        "INSERT INTO _audit VALUES (?1, ?2, 'verified', ?3, ?4)",
                        (&audit.table_name, &audit.virtual_path, *row_count as i64, *row_width as i64),
                    )?;
                    if let Some((schema_name, cols, rows)) = payload {
                        let base_sql_name = sql_table_name(&audit.virtual_path, schema_name);
                        let n = created_sql_tables.entry(base_sql_name.clone()).or_insert(0);
                        let sql_name = if *n == 0 {
                            base_sql_name
                        } else {
                            format!("{base_sql_name}_{n}")
                        };
                        *n += 1;
                        write_table_to_sqlite(&tx, &sql_name, cols, rows)?;
                    }
                }
                TableAuditStatus::EmptyTable { expected_width } => {
                    tx.execute(
                        "INSERT INTO _audit VALUES (?1, ?2, 'empty', 0, ?3)",
                        (&audit.table_name, &audit.virtual_path, *expected_width as i64),
                    )?;
                }
                TableAuditStatus::WidthMismatch {
                    row_count,
                    actual_width,
                    expected_width,
                } => {
                    tx.execute(
                        "INSERT INTO _audit VALUES (?1, ?2, ?3, ?4, ?5)",
                        (
                            &audit.table_name,
                            &audit.virtual_path,
                            format!("width_mismatch(actual={actual_width},expected={expected_width})"),
                            *row_count as i64,
                            *actual_width as i64,
                        ),
                    )?;
                }
                TableAuditStatus::PointerWarning {
                    row_count,
                    row_width,
                    reason,
                } => {
                    tx.execute(
                        "INSERT INTO _audit VALUES (?1, ?2, ?3, ?4, ?5)",
                        (
                            &audit.table_name,
                            &audit.virtual_path,
                            format!("pointer_warning({reason})"),
                            *row_count as i64,
                            *row_width as i64,
                        ),
                    )?;
                }
                TableAuditStatus::Unmapped {
                    row_count,
                    actual_width,
                } => {
                    tx.execute(
                        "INSERT INTO _audit VALUES (?1, ?2, 'unmapped', ?3, ?4)",
                        (&audit.table_name, &audit.virtual_path, *row_count as i64, *actual_width as i64),
                    )?;
                }
                TableAuditStatus::ParseError(err) => {
                    tx.execute(
                        "INSERT INTO _audit VALUES (?1, ?2, ?3, 0, 0)",
                        (&audit.table_name, &audit.virtual_path, format!("parse_error({err})")),
                    )?;
                }
            }
        }
        tx.commit()?;
    }

    for (audit, payload) in decoded_items {
        match audit.status {
            TableAuditStatus::Verified { row_count, .. } => {
                if payload.is_some() {
                    summary.decoded_tables += 1;
                    summary.total_rows += row_count;
                }
            }
            TableAuditStatus::EmptyTable { .. } => summary.empty_tables += 1,
            TableAuditStatus::WidthMismatch { .. } | TableAuditStatus::PointerWarning { .. } => {
                summary.skipped_mismatched += 1
            }
            TableAuditStatus::Unmapped { .. } => summary.skipped_unmapped += 1,
            TableAuditStatus::ParseError(_) => summary.skipped_mismatched += 1,
        }
    }

    Ok(summary)
}

fn collect_unique_col_names(ts: &TableSchema) -> Vec<String> {
    let mut used: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::with_capacity(ts.columns.len());
    for (i, c) in ts.columns.iter().enumerate() {
        let base = c.resolved_name(i);
        let n = used.entry(base.clone()).or_insert(0);
        let name = if *n == 0 { base } else { format!("{base}_{n}") };
        *n += 1;
        out.push(name);
    }
    out
}

fn sql_table_name(_virtual_path: &str, schema_name: &str) -> String {
    schema_name.to_owned()
}

fn write_table_to_sqlite(
    tx: &rusqlite::Transaction<'_>,
    table_name: &str,
    cols: &[String],
    rows: &[Map<String, Value>],
) -> Result<()> {
    let mut col_defs = vec!["\"_row\" INTEGER PRIMARY KEY".to_owned()];
    for c in cols {
        col_defs.push(format!("\"{}\" TEXT", c.replace('"', "\"\"")));
    }
    let create_sql = format!(
        "CREATE TABLE \"{}\" ({})",
        table_name.replace('"', "\"\""),
        col_defs.join(", ")
    );
    tx.execute(&create_sql, [])?;

    let placeholders: Vec<&str> = (0..cols.len() + 1).map(|_| "?").collect();
    let insert_sql = format!(
        "INSERT INTO \"{}\" VALUES ({})",
        table_name.replace('"', "\"\""),
        placeholders.join(", ")
    );
    let mut stmt = tx.prepare(&insert_sql)?;

    for row in rows {
        let mut vals: Vec<rusqlite::types::Value> = Vec::with_capacity(cols.len() + 1);
        let row_id = row.get("_row").and_then(|v| v.as_i64()).unwrap_or(0);
        vals.push(rusqlite::types::Value::Integer(row_id));
        for c in cols {
            let v = match row.get(c) {
                None | Some(Value::Null) => rusqlite::types::Value::Null,
                Some(Value::Bool(b)) => rusqlite::types::Value::Integer(if *b { 1 } else { 0 }),
                Some(Value::Number(n)) => {
                    if let Some(i) = n.as_i64() {
                        rusqlite::types::Value::Integer(i)
                    } else if let Some(u) = n.as_u64() {
                        rusqlite::types::Value::Integer(u as i64)
                    } else if let Some(f) = n.as_f64() {
                        rusqlite::types::Value::Real(f)
                    } else {
                        rusqlite::types::Value::Text(n.to_string())
                    }
                }
                Some(Value::String(s)) => rusqlite::types::Value::Text(s.clone()),
                Some(other) => rusqlite::types::Value::Text(other.to_string()),
            };
            vals.push(v);
        }
        stmt.execute(params_from_iter(vals))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_synthetic_datc64_and_verifies_string_pointer() {
        // 1 row: [i32 = 42][string offset = 8] + sentinel (8B of 0xBB) + UTF-16LE "Hi\0"
        let mut buf = Vec::new();
        buf.extend_from_slice(&1u32.to_le_bytes()); // row_count = 1
        buf.extend_from_slice(&42i32.to_le_bytes()); // col0 = 42
        buf.extend_from_slice(&8u64.to_le_bytes()); // col1 = offset 8 into var_data
        buf.extend_from_slice(&DAT_SENTINEL);
        for u in "Hi\0".encode_utf16() {
            buf.extend_from_slice(&u.to_le_bytes());
        }

        let raw = RawDat64::parse(&buf).unwrap();
        assert_eq!(raw.row_count, 1);
        assert_eq!(raw.row_width, 12);
        assert_eq!(read_utf16_string(raw.var_data, 8).unwrap(), "Hi");
    }
}
