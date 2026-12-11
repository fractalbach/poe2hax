mod bundle;
mod convert;
mod dat;
mod extract;
mod index;
mod mesh;
mod murmur;
mod probe;
mod safety;
mod schema;
mod survey;

use anyhow::Result;
use clap::{Parser, Subcommand};
use globset::Glob;
use std::path::PathBuf;
use std::time::Instant;

const DEFAULT_GAME_DIR: &str = r"C:\Program Files (x86)\Steam\steamapps\common\Path of Exile 2";
const DEFAULT_OUTPUT_DIR: &str = "extracted";
const DEFAULT_SCHEMA_PATH: &str = "schemas/schema.min.json";

#[derive(Parser)]
#[command(
    name = "poe2-unpack",
    about = "Read-only Path of Exile 2 Bundles2 asset inspector, text-first extractor, and schema-verified .datc64 decoder"
)]
struct Cli {
    /// Path to your Steam Path of Exile 2 install directory (opened strictly read-only).
    #[arg(long, global = true, default_value = DEFAULT_GAME_DIR)]
    game_dir: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Show exact file counts and uncompressed sizes by top-level directory and extension.
    Stats {
        /// Number of top extensions to display.
        #[arg(long, default_value_t = 40)]
        top: usize,
        /// Also compute SHA-256 of Bundles2/_.index.bin for integrity tracking.
        #[arg(long)]
        hash_index: bool,
    },
    /// Survey logical asset categories and drill down into large folders (Textures, 3D, Audio, Shaders, Text, Data).
    Survey {
        /// Drill down to depth 3 for any subfolder at or above this uncompressed size in MB.
        #[arg(long, default_value_t = 1024)]
        drill_mb: u64,
    },
    /// Empirically sample every file extension in memory (zero disk writes) to identify text vs binary assets.
    Probe {
        /// Number of sample files to inspect per extension.
        #[arg(long, default_value_t = 3)]
        samples: usize,
    },
    /// Search virtual file paths inside Bundles2/_.index.bin matching a glob pattern.
    List {
        /// Case-insensitive glob pattern (e.g. "data/*.datc64", "**/*.csd", "metadata/items/**").
        pattern: String,
        /// Maximum number of paths to print.
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Extract selected assets in parallel to a local directory (strictly read-only on Steam files).
    Extract {
        /// Destination folder (safety-checked to never overlap with --game-dir).
        #[arg(short, long, default_value = DEFAULT_OUTPUT_DIR)]
        output: PathBuf,
        /// Curated or empirical preset to extract.
        #[arg(long, value_enum)]
        preset: Option<extract::ExtractPreset>,
        /// One or more case-insensitive glob patterns (repeatable).
        #[arg(long = "glob")]
        globs: Vec<String>,
        /// Text file containing exact virtual paths (one per line) to extract.
        #[arg(long)]
        from_list: Option<PathBuf>,
        /// Include non-English localized data/<lang>/*.datc64 tables when using --preset core or data.
        #[arg(long)]
        all_langs: bool,
        /// Convert UTF-16LE text files (BOM FF FE) to UTF-8 on write (~50% smaller & searchable everywhere).
        #[arg(long)]
        normalize_utf8: bool,
        /// Convert extracted .dds textures straight to viewable .png images on the fly.
        #[arg(long)]
        convert_dds: bool,
        /// When --convert-dds is set, also keep the raw .dds file alongside the .png.
        #[arg(long)]
        keep_raw_dds: bool,
        /// Show matched file counts and sizes without writing anything to disk.
        #[arg(long)]
        dry_run: bool,
        /// Skip files that already exist in --output.
        #[arg(long)]
        skip_existing: bool,
        /// Optional cap on number of files to extract (useful for quick test runs).
        #[arg(long)]
        limit: Option<usize>,
        /// Compute _.index.bin SHA-256 before and after extraction to prove Steam files stayed untouched.
        #[arg(long)]
        verify_index_hash: bool,
    },
    /// Download and cache the authoritative poe-tool-dev/dat-schema JSON (schema.min.json).
    FetchSchema {
        /// Local path to save schema.min.json.
        #[arg(long, default_value = DEFAULT_SCHEMA_PATH)]
        out: PathBuf,
        /// Override download URL (e.g. a pinned historical release/commit).
        #[arg(long, default_value = schema::LATEST_SCHEMA_URL)]
        url: String,
    },
    /// Mathematically audit your local PoE2 .datc64 tables against schema.min.json (row-width + pointer checks).
    VerifySchema {
        /// Path to local schema.min.json (auto-downloads if missing and --auto-fetch is passed).
        #[arg(long, default_value = DEFAULT_SCHEMA_PATH)]
        schema_path: PathBuf,
        /// Download latest schema.min.json automatically if --schema-path does not exist.
        #[arg(long)]
        auto_fetch: bool,
        /// Maximum number of mismatched/unmapped tables to list individually.
        #[arg(long, default_value_t = 25)]
        show_details: usize,
    },
    /// Decode verified PoE2 .datc64 tables directly into JSON files and/or a queryable SQLite database.
    DecodeDat {
        /// Path to local schema.min.json.
        #[arg(long, default_value = DEFAULT_SCHEMA_PATH)]
        schema_path: PathBuf,
        /// Destination folder for decoded JSON files and/or poe2.sqlite.
        #[arg(short, long, default_value = "extracted/decoded_dat")]
        output: PathBuf,
        /// Output format: json, sqlite, or both.
        #[arg(long, value_enum, default_value_t = dat::DecodeFormat::Both)]
        format: dat::DecodeFormat,
        /// Optional substring filter to decode only matching table paths (e.g. "baseitemtypes").
        #[arg(long)]
        filter: Option<String>,
    },
    /// Convert already-extracted .dds texture file(s) to .png (handles raw DDS, DX10/BC1-BC7, and Brotli-wrapped DDS).
    ConvertDds {
        /// A single .dds file or directory to scan recursively for .dds files.
        input: PathBuf,
        /// Optional output directory (defaults to writing .png next to each .dds file).
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Skip textures whose target .png already exists.
        #[arg(long)]
        skip_existing: bool,
    },
    /// Convert extracted PoE2 3D meshes (.smd v1-v3, .fmt v4-v9 / DOLm) into standard .obj and/or .glb (glTF 2.0).
    ConvertMesh {
        /// A single .smd/.fmt file or directory to scan recursively.
        input: PathBuf,
        /// Optional output directory (defaults to writing .obj/.glb next to each mesh file).
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Output 3D format: obj, glb, or both.
        #[arg(long, value_enum, default_value_t = mesh::MeshOutputFormat::Glb)]
        format: mesh::MeshOutputFormat,
        /// Skip meshes whose target output already exists.
        #[arg(long)]
        skip_existing: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::FetchSchema { out, url } => {
            println!("Fetching authoritative PoE2 schema from {url} ...");
            let meta = schema::fetch_latest_schema(&out, &url)?;
            println!(
                "Saved {} | version={} | createdAt={} | {} PoE2 tables | SHA-256={}",
                out.display(),
                meta.schema_version,
                meta.schema_created_at,
                meta.poe2_table_count,
                meta.sha256
            );
            return Ok(());
        }
        Commands::ConvertDds {
            input,
            output,
            skip_existing,
        } => {
            // Still enforce safety guard against Steam game dir if output or input is inside it!
            let target_dir = output.as_deref().unwrap_or(&input);
            if cli.game_dir.exists() {
                safety::ensure_safe_output_dir(&cli.game_dir, target_dir)?;
            }
            let t0 = Instant::now();
            let summary = convert::convert_dds_path(&input, output.as_deref(), skip_existing)?;
            println!(
                "Converted {}/{} .dds files to .png in {:.2?} (redirects: {}, skipped: {}, errors: {})",
                summary.converted,
                summary.total_files,
                t0.elapsed(),
                summary.redirects,
                summary.skipped,
                summary.errors.len()
            );
            for err in summary.errors.iter().take(15) {
                eprintln!("  ERROR: {err}");
            }
            return Ok(());
        }
        Commands::ConvertMesh {
            input,
            output,
            format,
            skip_existing,
        } => {
            let target_dir = output.as_deref().unwrap_or(&input);
            if cli.game_dir.exists() {
                safety::ensure_safe_output_dir(&cli.game_dir, target_dir)?;
            }
            let t0 = Instant::now();
            let summary =
                mesh::convert_mesh_path(&input, output.as_deref(), format, skip_existing)?;
            println!(
                "Converted {}/{} meshes in {:.2?} (empty/dummy: {}, skipped: {}, errors: {})",
                summary.converted,
                summary.total_files,
                t0.elapsed(),
                summary.empty_meshes,
                summary.skipped,
                summary.errors.len()
            );
            for err in summary.errors.iter().take(20) {
                eprintln!("  ERROR: {err}");
            }
            return Ok(());
        }
        _ => {}
    }

    let store = safety::ReadOnlyBundleStore::open(&cli.game_dir)?;

    match cli.command {
        Commands::FetchSchema { .. }
        | Commands::ConvertDds { .. }
        | Commands::ConvertMesh { .. } => unreachable!(),
        Commands::Stats { top, hash_index } => {
            if hash_index {
                let digest = store.index_sha256()?;
                println!("_.index.bin SHA-256: {digest}");
            }
            let t0 = Instant::now();
            let idx = index::BundleIndex::load(&store)?;
            let elapsed = t0.elapsed();

            let total_bytes: u64 = idx.files.iter().map(|f| f.size as u64).sum();
            println!(
                "Loaded _.index.bin in {:.2?} | {} bundles | {} indexed paths (raw entries: {}, unmapped hashes: {}) | Total uncompressed: {}",
                elapsed,
                idx.bundles.len(),
                idx.files.len(),
                idx.total_raw_file_entries,
                idx.unmapped_file_entries,
                probe::format_bytes(total_bytes),
            );

            let (dirs, exts) = probe::compute_stats(&idx);
            println!("\n=== Top-Level Directories ===");
            println!("{:<24} {:>10} {:>12}", "Directory", "Files", "Uncompressed");
            for d in &dirs {
                println!(
                    "{:<24} {:>10} {:>12}",
                    d.top_dir,
                    d.count,
                    probe::format_bytes(d.total_bytes)
                );
            }

            println!("\n=== Top {top} Extensions (by uncompressed size) ===");
            println!(
                "{:<16} {:>10} {:>12}  {}",
                "Extension", "Files", "Uncompressed", "Example"
            );
            for e in exts.iter().take(top) {
                println!(
                    "{:<16} {:>10} {:>12}  {}",
                    e.extension,
                    e.count,
                    probe::format_bytes(e.total_bytes),
                    e.sample_path
                );
            }
            println!("\nTotal distinct extensions: {}", exts.len());
        }
        Commands::Survey { drill_mb } => {
            let idx = index::BundleIndex::load(&store)?;
            survey::print_survey(&idx, drill_mb);
        }
        Commands::Probe { samples } => {
            let t0 = Instant::now();
            let idx = index::BundleIndex::load(&store)?;
            println!(
                "Loaded {} paths in {:.2?}. Probing up to {samples} samples per extension (read-only, in-memory)...",
                idx.files.len(),
                t0.elapsed()
            );

            let t1 = Instant::now();
            let probed = probe::probe_extensions(&store, &idx, samples)?;
            println!("Probed {} extensions in {:.2?}.\n", probed.len(), t1.elapsed());

            let mut text_files = 0usize;
            let mut text_bytes = 0u64;
            let mut dat_files = 0usize;
            let mut dat_bytes = 0u64;
            let mut mixed_files = 0usize;
            let mut mixed_bytes = 0u64;
            let mut bin_files = 0usize;
            let mut bin_bytes = 0u64;

            println!("=== Text & Structured Data Extensions ===");
            println!(
                "{:<16} {:<16} {:>10} {:>12}  {}",
                "Extension", "Detected Type", "Files", "Uncompressed", "Example"
            );
            for e in &probed {
                match e.kind {
                    Some(probe::ContentKind::Utf8Text | probe::ContentKind::Utf16LeText) => {
                        text_files += e.count;
                        text_bytes += e.total_bytes;
                        println!(
                            "{:<16} {:<16} {:>10} {:>12}  {}",
                            e.extension,
                            e.kind.unwrap().to_string(),
                            e.count,
                            probe::format_bytes(e.total_bytes),
                            e.sample_path
                        );
                    }
                    Some(probe::ContentKind::Datc64) => {
                        dat_files += e.count;
                        dat_bytes += e.total_bytes;
                        println!(
                            "{:<16} {:<16} {:>10} {:>12}  {}",
                            e.extension,
                            e.kind.unwrap().to_string(),
                            e.count,
                            probe::format_bytes(e.total_bytes),
                            e.sample_path
                        );
                    }
                    Some(probe::ContentKind::Mixed) => {
                        mixed_files += e.count;
                        mixed_bytes += e.total_bytes;
                        println!(
                            "{:<16} {:<16} {:>10} {:>12}  {}",
                            e.extension,
                            e.kind.unwrap().to_string(),
                            e.count,
                            probe::format_bytes(e.total_bytes),
                            e.sample_path
                        );
                    }
                    _ => {
                        bin_files += e.count;
                        bin_bytes += e.total_bytes;
                    }
                }
            }

            println!("\n=== Summary ===");
            println!(
                "Pure text extensions : {:>9} files | {:>10}",
                text_files,
                probe::format_bytes(text_bytes)
            );
            println!(
                "datc64 tables        : {:>9} files | {:>10}",
                dat_files,
                probe::format_bytes(dat_bytes)
            );
            println!(
                "Mixed (text+bin)     : {:>9} files | {:>10}",
                mixed_files,
                probe::format_bytes(mixed_bytes)
            );
            println!(
                "Binary assets        : {:>9} files | {:>10}",
                bin_files,
                probe::format_bytes(bin_bytes)
            );
            println!(
                "Text + datc64 total  : {:>9} files | {:>10}",
                text_files + dat_files,
                probe::format_bytes(text_bytes + dat_bytes)
            );
        }
        Commands::List { pattern, limit } => {
            let idx = index::BundleIndex::load(&store)?;
            let matcher = Glob::new(&pattern.to_ascii_lowercase())?.compile_matcher();
            let mut matched = 0usize;
            let mut total_bytes = 0u64;
            for f in &idx.files {
                if matcher.is_match(f.path.to_ascii_lowercase()) {
                    if matched < limit {
                        println!("{:>10}  {}", probe::format_bytes(f.size as u64), f.path);
                    }
                    matched += 1;
                    total_bytes += f.size as u64;
                }
            }
            println!(
                "\nMatched {matched} files ({} uncompressed){}",
                probe::format_bytes(total_bytes),
                if matched > limit {
                    format!(" [showing first {limit}]")
                } else {
                    String::new()
                }
            );
        }
        Commands::Extract {
            output,
            preset,
            globs,
            from_list,
            all_langs,
            normalize_utf8,
            convert_dds,
            keep_raw_dds,
            dry_run,
            skip_existing,
            limit,
            verify_index_hash,
        } => {
            let t0 = Instant::now();
            let idx = index::BundleIndex::load(&store)?;
            let opts = extract::ExtractOptions {
                output_dir: output,
                preset,
                globs,
                from_list,
                all_langs,
                normalize_utf8,
                convert_dds,
                keep_raw_dds,
                dry_run,
                skip_existing,
                limit,
                verify_index_hash,
            };
            let report = extract::run_extract(&store, &idx, &opts)?;
            if !dry_run {
                println!(
                    "Done in {:.2?} | extracted: {} files ({}) | UTF-16LE->UTF-8: {} | DDS->PNG: {} | skipped: {} | errors: {}",
                    t0.elapsed(),
                    report.extracted_files,
                    probe::format_bytes(report.bytes_written),
                    report.normalized_utf8_files,
                    report.converted_dds_files,
                    report.skipped_files,
                    report.errors.len()
                );
                for err in report.errors.iter().take(15) {
                    eprintln!("  ERROR: {err}");
                }
            }
        }
        Commands::VerifySchema {
            schema_path,
            auto_fetch,
            show_details,
        } => {
            if !schema_path.exists() && auto_fetch {
                println!("Schema not found at {}; fetching latest...", schema_path.display());
                schema::fetch_latest_schema(&schema_path, schema::LATEST_SCHEMA_URL)?;
            }
            let poe2_schema = schema::Poe2Schema::load_from_file(&schema_path)?;
            let t0 = Instant::now();
            let idx = index::BundleIndex::load(&store)?;
            let results = dat::run_verify_schema(&store, &idx, &poe2_schema)?;

            let mut verified = 0usize;
            let mut empty = 0usize;
            let mut width_mismatch = Vec::new();
            let mut ptr_warn = Vec::new();
            let mut unmapped = Vec::new();
            let mut parse_err = Vec::new();

            for r in &results {
                match &r.status {
                    dat::TableAuditStatus::Verified { .. } => verified += 1,
                    dat::TableAuditStatus::EmptyTable { .. } => empty += 1,
                    dat::TableAuditStatus::WidthMismatch { .. } => width_mismatch.push(r),
                    dat::TableAuditStatus::PointerWarning { .. } => ptr_warn.push(r),
                    dat::TableAuditStatus::Unmapped { .. } => unmapped.push(r),
                    dat::TableAuditStatus::ParseError(_) => parse_err.push(r),
                }
            }

            println!(
                "Audited {} base PoE2 .datc64 files in {:.2?} against schema v{} (createdAt={}, {} PoE2 tables):",
                results.len(),
                t0.elapsed(),
                poe2_schema.version,
                poe2_schema.created_at,
                poe2_schema.tables.len(),
            );
            println!("  VERIFIED (exact width + pointers valid) : {verified}");
            println!("  EMPTY    (0 rows, schema present)       : {empty}");
            println!("  WIDTH MISMATCH (patch/schema skew)      : {}", width_mismatch.len());
            println!("  POINTER WARNING (width ok, bad offset)  : {}", ptr_warn.len());
            println!("  UNMAPPED (not in dat-schema yet)        : {}", unmapped.len());
            println!("  PARSE ERROR                             : {}", parse_err.len());

            if !width_mismatch.is_empty() {
                println!("\n--- Sample Width Mismatches (first {show_details}) ---");
                for r in width_mismatch.iter().take(show_details) {
                    if let dat::TableAuditStatus::WidthMismatch {
                        row_count,
                        actual_width,
                        expected_width,
                    } = r.status
                    {
                        let delta = actual_width as isize - expected_width as isize;
                        println!(
                            "  {:<48} rows={:<6} actual={}B expected={}B (delta={:+})",
                            r.virtual_path, row_count, actual_width, expected_width, delta
                        );
                    }
                }
            }

            if !ptr_warn.is_empty() {
                println!("\n--- Sample Pointer Warnings (first {show_details}) ---");
                for r in ptr_warn.iter().take(show_details) {
                    if let dat::TableAuditStatus::PointerWarning { reason, .. } = &r.status {
                        println!("  {:<48} {}", r.virtual_path, reason);
                    }
                }
            }

            if !unmapped.is_empty() {
                println!("\n--- Sample Unmapped Tables (first {show_details}) ---");
                for r in unmapped.iter().take(show_details) {
                    if let dat::TableAuditStatus::Unmapped {
                        row_count,
                        actual_width,
                    } = r.status
                    {
                        println!(
                            "  {:<48} rows={:<6} width={}B",
                            r.virtual_path, row_count, actual_width
                        );
                    }
                }
            }
        }
        Commands::DecodeDat {
            schema_path,
            output,
            format,
            filter,
        } => {
            let safe_out = safety::ensure_safe_output_dir(store.game_dir(), &output)?;
            let poe2_schema = schema::Poe2Schema::load_from_file(&schema_path)?;
            let t0 = Instant::now();
            let idx = index::BundleIndex::load(&store)?;
            let summary = dat::run_decode_dat(
                &store,
                &idx,
                &poe2_schema,
                &safe_out,
                format,
                filter.as_deref(),
            )?;
            println!(
                "Decoded {} verified tables ({} total rows) in {:.2?} -> {} | empty: {}, skipped mismatched: {}, skipped unmapped: {}",
                summary.decoded_tables,
                summary.total_rows,
                t0.elapsed(),
                safe_out.display(),
                summary.empty_tables,
                summary.skipped_mismatched,
                summary.skipped_unmapped,
            );
        }
    }

    Ok(())
}
