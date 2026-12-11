use crate::safety::sha256_file;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const LATEST_SCHEMA_URL: &str =
    "https://github.com/poe-tool-dev/dat-schema/releases/download/latest/schema.min.json";

/// Bitmask flag for Path of Exile 2 in `poe-tool-dev/dat-schema`.
pub const VALID_FOR_POE2: u32 = 2;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaFile {
    pub version: u32,
    pub created_at: u64,
    pub tables: Vec<TableSchema>,
    #[serde(default)]
    pub enumerations: Vec<EnumSchema>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableSchema {
    pub valid_for: u32,
    pub name: String,
    pub columns: Vec<ColumnSchema>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnSchema {
    pub name: Option<String>,
    pub description: Option<String>,
    #[serde(default)]
    pub array: bool,
    #[serde(rename = "type")]
    pub col_type: String,
    #[serde(default)]
    pub unique: bool,
    #[serde(default)]
    pub localized: bool,
    pub references: Option<ColumnReference>,
    #[serde(default)]
    pub interval: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct ColumnReference {
    pub table: String,
    #[serde(default)]
    pub column: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnumSchema {
    pub valid_for: u32,
    pub name: String,
    #[serde(default)]
    pub indexing: u32,
    #[serde(default)]
    pub enumerators: Vec<Option<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaMeta {
    pub source_url: String,
    pub fetched_unix_secs: u64,
    pub schema_version: u32,
    pub schema_created_at: u64,
    pub sha256: String,
    pub poe2_table_count: usize,
}

impl ColumnSchema {
    /// Byte size of a single scalar element of this column's type inside a 64-bit `.datc64` file.
    pub fn scalar_byte_size(&self) -> Result<usize> {
        let base = match self.col_type.as_str() {
            "bool" | "i8" | "u8" => 1,
            "i16" | "u16" => 2,
            "i32" | "u32" | "f32" | "enumrow" => 4,
            "i64" | "u64" | "f64" | "string" | "row" => 8,
            "foreignrow" => 16,
            "array" => 16,
            other => bail!("Unsupported schema column type: {other:?}"),
        };
        Ok(if self.interval { base * 2 } else { base })
    }

    /// Byte size occupied directly inside each fixed-width row of a `.datc64` file.
    pub fn row_byte_size(&self) -> Result<usize> {
        if self.array {
            // 64-bit array header: [u64 count, u64 offset_into_var_data]
            Ok(16)
        } else {
            self.scalar_byte_size()
        }
    }

    /// Display/output column name, falling back to `unk_{index}` for unnamed schema fields.
    pub fn resolved_name(&self, idx: usize) -> String {
        match &self.name {
            Some(n) if !n.is_empty() => n.clone(),
            _ => format!("unk_{idx}"),
        }
    }
}

impl TableSchema {
    /// Sum of all column byte widths inside one fixed-width row of `.datc64`.
    pub fn expected_row_width(&self) -> Result<usize> {
        let mut total = 0usize;
        for col in &self.columns {
            total += col.row_byte_size()?;
        }
        Ok(total)
    }
}

/// Loaded PoE2 schema lookup index (filtered strictly to `validFor & 2 != 0`).
#[allow(dead_code)]
pub struct Poe2Schema {
    pub version: u32,
    pub created_at: u64,
    /// Lowercase table name -> `TableSchema`
    pub tables: HashMap<String, TableSchema>,
    /// Lowercase enum name -> `EnumSchema`
    pub enums: HashMap<String, EnumSchema>,
}

impl Poe2Schema {
    pub fn load_from_file(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("Failed to read schema file {}", path.display()))?;
        let parsed: SchemaFile = serde_json::from_str(&raw)
            .with_context(|| format!("Failed to parse JSON in {}", path.display()))?;

        let mut tables = HashMap::new();
        for t in parsed.tables {
            if (t.valid_for & VALID_FOR_POE2) != 0 {
                tables.insert(t.name.to_ascii_lowercase(), t);
            }
        }

        let mut enums = HashMap::new();
        for e in parsed.enumerations {
            if (e.valid_for & VALID_FOR_POE2) != 0 {
                enums.insert(e.name.to_ascii_lowercase(), e);
            }
        }

        Ok(Self {
            version: parsed.version,
            created_at: parsed.created_at,
            tables,
            enums,
        })
    }

    pub fn get_table(&self, table_name: &str) -> Option<&TableSchema> {
        self.tables.get(&table_name.to_ascii_lowercase())
    }
}

/// Download `schema.min.json` from `poe-tool-dev/dat-schema` and save provenance metadata.
pub fn fetch_latest_schema(schema_path: &Path, url: &str) -> Result<SchemaMeta> {
    if let Some(parent) = schema_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let client = reqwest::blocking::Client::builder()
        .user_agent("poe2-unpack/0.1")
        .build()?;
    let resp = client
        .get(url)
        .send()
        .with_context(|| format!("HTTP GET failed for {url}"))?
        .error_for_status()
        .with_context(|| format!("Non-success HTTP status for {url}"))?;

    let bytes = resp.bytes()?;
    fs::write(schema_path, &bytes)
        .with_context(|| format!("Failed writing {}", schema_path.display()))?;

    let schema = Poe2Schema::load_from_file(schema_path)?;
    let digest = sha256_file(schema_path)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let meta = SchemaMeta {
        source_url: url.to_owned(),
        fetched_unix_secs: now,
        schema_version: schema.version,
        schema_created_at: schema.created_at,
        sha256: digest,
        poe2_table_count: schema.tables.len(),
    };

    let meta_path: PathBuf = schema_path.with_extension("meta.json");
    fs::write(&meta_path, serde_json::to_string_pretty(&meta)?)?;

    Ok(meta)
}
