use crate::bundle::{SliceRequest, read_bundle_slices};
use crate::convert::{DdsDecodeOutcome, decode_poe_dds_to_png};
use crate::index::{BundleIndex, IndexedFile};
use crate::probe::{ContentKind, file_extension, format_bytes, probe_extensions};
use crate::safety::{ReadOnlyBundleStore, ensure_safe_output_dir, sanitize_relative_path};
use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use globset::{Glob, GlobSet, GlobSetBuilder};
use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ExtractPreset {
    /// Core gameplay text (.ot, .it, .csd, .txt, .ui, .json, .xml, .filter, .geal, .hlsl, .ffx, .h, .inc, .hideout) + English .datc64 tables.
    Core,
    /// All empirically probed text extensions (UTF-8 + UTF-16LE) — excludes heavy binary textures/meshes/audio.
    Text,
    /// Only .datc64 database tables (English/base by default; pass --all-langs for all locales).
    Data,
    /// 2D item & skill icons (art/2ditems/**/*.dds + art/2dart/skillicons/**/*.dds — ~2.3 GB raw).
    Icons,
    /// UI artwork, passive tree & class illustrations (art/textures/interface + art/2dart/passivetree + baseclassillustrations).
    Ui,
    /// VFX particle textures (art/particles/**/*.dds — ~7.6 GB raw).
    Vfx,
    /// Playable audio (.ogg dialogue & .wav haptics — ~2.16 GB).
    Audio,
    /// Standard TrueType fonts (art/2dart/fonts/*.ttf — ~71 MB).
    Fonts,
    /// Everything in Bundles2/ (~262 GB uncompressed, 4.3M files — use with --dry-run first!).
    All,
}

pub const CORE_TEXT_EXTS: &[&str] = &[
    ".csd", ".ot", ".it", ".txt", ".ui", ".json", ".xml", ".filter", ".geal", ".hlsl", ".ffx",
    ".h", ".inc", ".hideout", ".env", ".act", ".dgr", ".tst", ".rs", ".tsi", ".ddt", ".gt",
    ".atlas",
];

/// Localized subdirectories under `data/` or `data/balance/` that mirror base English `.datc64` tables.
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

pub struct ExtractOptions {
    pub output_dir: PathBuf,
    pub preset: Option<ExtractPreset>,
    pub globs: Vec<String>,
    pub from_list: Option<PathBuf>,
    pub all_langs: bool,
    pub normalize_utf8: bool,
    pub convert_dds: bool,
    pub keep_raw_dds: bool,
    pub dry_run: bool,
    pub skip_existing: bool,
    pub limit: Option<usize>,
    pub verify_index_hash: bool,
}

#[allow(dead_code)]
#[derive(Debug, Default)]
pub struct ExtractReport {
    pub matched_files: usize,
    pub matched_bytes: u64,
    pub extracted_files: usize,
    pub skipped_files: usize,
    pub normalized_utf8_files: usize,
    pub converted_dds_files: usize,
    pub bytes_written: u64,
    pub errors: Vec<String>,
}

pub fn run_extract(
    store: &ReadOnlyBundleStore,
    index: &BundleIndex,
    opts: &ExtractOptions,
) -> Result<ExtractReport> {
    // Hard safety guard: never allow output to overlap with Steam game dir!
    let safe_out = ensure_safe_output_dir(store.game_dir(), &opts.output_dir)?;

    let hash_before = if opts.verify_index_hash {
        let h = store.index_sha256()?;
        println!("Integrity check (before) _.index.bin SHA-256: {h}");
        Some(h)
    } else {
        None
    };

    // Select target files
    let selected = select_files(store, index, opts)?;
    let matched_files = selected.len();
    let matched_bytes: u64 = selected.iter().map(|f| f.size as u64).sum();

    if opts.dry_run {
        println!(
            "[DRY RUN] Would extract {} files ({} uncompressed) to {}",
            matched_files,
            format_bytes(matched_bytes),
            safe_out.display()
        );
        // Print extension breakdown of matched files
        let mut by_ext: HashMap<String, (usize, u64)> = HashMap::new();
        for f in &selected {
            let e = by_ext.entry(file_extension(&f.path)).or_insert((0, 0));
            e.0 += 1;
            e.1 += f.size as u64;
        }
        let mut rows: Vec<(String, usize, u64)> = by_ext
            .into_iter()
            .map(|(ext, (c, b))| (ext, c, b))
            .collect();
        rows.sort_by(|a, b| b.2.cmp(&a.2));
        println!("\n{:<16} {:>10} {:>12}", "Extension", "Files", "Uncompressed");
        for (ext, c, b) in rows.iter().take(30) {
            println!("{:<16} {:>10} {:>12}", ext, c, format_bytes(*b));
        }
        return Ok(ExtractReport {
            matched_files,
            matched_bytes,
            ..Default::default()
        });
    }

    fs::create_dir_all(&safe_out)
        .with_context(|| format!("Failed to create output directory {}", safe_out.display()))?;

    // Group selected files by bundle_index so each `.bundle.bin` is opened and needed blocks decompressed once!
    let mut by_bundle: HashMap<u32, Vec<&IndexedFile>> = HashMap::new();
    let mut skipped_files = 0usize;

    for f in selected {
        if opts.skip_existing {
            if let Ok(rel) = sanitize_relative_path(&f.path) {
                let target = if opts.convert_dds && file_extension(&f.path) == ".dds" {
                    safe_out.join(rel).with_extension("png")
                } else {
                    safe_out.join(rel)
                };
                if target.exists() {
                    skipped_files += 1;
                    continue;
                }
            }
        }
        by_bundle.entry(f.bundle_index).or_default().push(f);
    }

    let todo_files: usize = by_bundle.values().map(|v| v.len()).sum();
    let todo_bundles = by_bundle.len();
    println!(
        "Extracting {todo_files} files across {todo_bundles} bundles (skipped existing: {skipped_files}) -> {}",
        safe_out.display()
    );

    let pb = ProgressBar::new(todo_files as u64);
    pb.set_style(
        ProgressStyle::with_template(
            "{spinner:.green} [{elapsed_precise}] [{wide_bar:.cyan/blue}] {pos}/{len} files ({per_sec}, ETA {eta})",
        )
        .unwrap()
        .progress_chars("#>-"),
    );

    let extracted_count = AtomicUsize::new(0);
    let normalized_count = AtomicUsize::new(0);
    let converted_dds_count = AtomicUsize::new(0);
    let bytes_written = AtomicU64::new(0);

    let bundle_jobs: Vec<(u32, Vec<&IndexedFile>)> = by_bundle.into_iter().collect();
    let normalize_utf8 = opts.normalize_utf8;
    let convert_dds = opts.convert_dds;
    let keep_raw_dds = opts.keep_raw_dds;

    let errors: Vec<String> = bundle_jobs
        .into_par_iter()
        .flat_map(|(bundle_idx, items)| {
            let mut local_errs = Vec::new();
            let bundle_name = &index.bundles[bundle_idx as usize].name;
            let mut file = match store.open_bundle_readonly(bundle_name) {
                Ok(f) => f,
                Err(e) => {
                    local_errs.push(format!("Bundle {bundle_name}: {e:#}"));
                    pb.inc(items.len() as u64);
                    return local_errs;
                }
            };

            let reqs: Vec<SliceRequest> = items
                .iter()
                .map(|f| SliceRequest {
                    offset: f.offset,
                    size: f.size,
                })
                .collect();

            let blobs = match read_bundle_slices(&mut file, &reqs) {
                Ok(b) => b,
                Err(e) => {
                    local_errs.push(format!("Decompress {bundle_name}: {e:#}"));
                    pb.inc(items.len() as u64);
                    return local_errs;
                }
            };

            for (meta, blob) in items.into_iter().zip(blobs) {
                let rel = match sanitize_relative_path(&meta.path) {
                    Ok(r) => r,
                    Err(e) => {
                        local_errs.push(format!("Unsafe path {}: {e}", meta.path));
                        pb.inc(1);
                        continue;
                    }
                };
                let dst = safe_out.join(rel);
                if let Some(parent) = dst.parent() {
                    if let Err(e) = fs::create_dir_all(parent) {
                        local_errs.push(format!("mkdir {}: {e}", parent.display()));
                        pb.inc(1);
                        continue;
                    }
                }

                let is_dds = file_extension(&meta.path) == ".dds";
                if convert_dds && is_dds {
                    if keep_raw_dds {
                        if let Err(e) = fs::write(&dst, &blob) {
                            local_errs.push(format!("write {}: {e}", dst.display()));
                        }
                    }
                    match decode_poe_dds_to_png(&blob) {
                        Ok(DdsDecodeOutcome::Decoded { png_bytes, .. }) => {
                            let png_dst = dst.with_extension("png");
                            match fs::write(&png_dst, &png_bytes) {
                                Ok(()) => {
                                    extracted_count.fetch_add(1, Ordering::Relaxed);
                                    converted_dds_count.fetch_add(1, Ordering::Relaxed);
                                    bytes_written
                                        .fetch_add(png_bytes.len() as u64, Ordering::Relaxed);
                                }
                                Err(e) => {
                                    local_errs.push(format!("write {}: {e}", png_dst.display()));
                                }
                            }
                        }
                        Ok(DdsDecodeOutcome::Redirect(_)) => {
                            // Keep redirect stub verbatim if requested; otherwise skip silently
                        }
                        Err(e) => {
                            local_errs.push(format!("convert-dds {}: {e:#}", meta.path));
                        }
                    }
                    pb.inc(1);
                    continue;
                }

                let (final_bytes, was_normalized) = if normalize_utf8 {
                    maybe_convert_utf16le_to_utf8(&meta.path, blob)
                } else {
                    (blob, false)
                };

                match fs::write(&dst, &final_bytes) {
                    Ok(()) => {
                        extracted_count.fetch_add(1, Ordering::Relaxed);
                        bytes_written.fetch_add(final_bytes.len() as u64, Ordering::Relaxed);
                        if was_normalized {
                            normalized_count.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Err(e) => {
                        local_errs.push(format!("write {}: {e}", dst.display()));
                    }
                }
                pb.inc(1);
            }
            local_errs
        })
        .collect();

    pb.finish_and_clear();

    if let Some(before) = hash_before {
        let after = store.index_sha256()?;
        if before != after {
            bail!("WARNING: _.index.bin SHA-256 changed during extraction! before={before} after={after}");
        }
        println!("Integrity check (after)  _.index.bin SHA-256: {after} [UNCHANGED]");
    }

    Ok(ExtractReport {
        matched_files,
        matched_bytes,
        extracted_files: extracted_count.load(Ordering::Relaxed),
        skipped_files,
        normalized_utf8_files: normalized_count.load(Ordering::Relaxed),
        converted_dds_files: converted_dds_count.load(Ordering::Relaxed),
        bytes_written: bytes_written.load(Ordering::Relaxed),
        errors,
    })
}

fn select_files<'a>(
    store: &ReadOnlyBundleStore,
    index: &'a BundleIndex,
    opts: &ExtractOptions,
) -> Result<Vec<&'a IndexedFile>> {
    if opts.preset.is_none() && opts.globs.is_empty() && opts.from_list.is_none() {
        bail!("Specify at least one selector: --preset <core|text|data|all>, --glob <pattern>, or --from-list <file>");
    }

    let mut selected_indices: HashSet<usize> = HashSet::new();

    if let Some(preset) = opts.preset {
        match preset {
            ExtractPreset::Core => {
                let core_set: HashSet<&str> = CORE_TEXT_EXTS.iter().copied().collect();
                for (i, f) in index.files.iter().enumerate() {
                    let ext = file_extension(&f.path);
                    let lower = f.path.to_ascii_lowercase();
                    if core_set.contains(ext.as_str()) {
                        selected_indices.insert(i);
                    } else if ext == ".datc64" && (opts.all_langs || !is_non_english_data(&lower)) {
                        selected_indices.insert(i);
                    }
                }
            }
            ExtractPreset::Text => {
                println!("Probing extensions in memory to select all confirmed text formats...");
                let probed = probe_extensions(store, index, 3)?;
                let text_exts: HashSet<String> = probed
                    .into_iter()
                    .filter(|e| {
                        matches!(
                            e.kind,
                            Some(ContentKind::Utf8Text | ContentKind::Utf16LeText)
                        )
                    })
                    .map(|e| e.extension)
                    .collect();
                for (i, f) in index.files.iter().enumerate() {
                    if text_exts.contains(&file_extension(&f.path)) {
                        selected_indices.insert(i);
                    }
                }
            }
            ExtractPreset::Data => {
                for (i, f) in index.files.iter().enumerate() {
                    let ext = file_extension(&f.path);
                    if ext == ".datc64" {
                        let lower = f.path.to_ascii_lowercase();
                        if opts.all_langs || !is_non_english_data(&lower) {
                            selected_indices.insert(i);
                        }
                    }
                }
            }
            ExtractPreset::Icons => {
                for (i, f) in index.files.iter().enumerate() {
                    let lower = f.path.to_ascii_lowercase();
                    if lower.ends_with(".dds")
                        && (lower.starts_with("art/2ditems/")
                            || lower.starts_with("art/2dart/skillicons/"))
                    {
                        selected_indices.insert(i);
                    }
                }
            }
            ExtractPreset::Ui => {
                for (i, f) in index.files.iter().enumerate() {
                    let lower = f.path.to_ascii_lowercase();
                    if lower.ends_with(".dds")
                        && (lower.starts_with("art/textures/interface/")
                            || lower.starts_with("art/2dart/passivetree/")
                            || lower.starts_with("art/2dart/baseclassillustrations/")
                            || lower.starts_with("art/2dart/uieffects/")
                            || lower.starts_with("art/2dart/logos/"))
                    {
                        selected_indices.insert(i);
                    }
                }
            }
            ExtractPreset::Vfx => {
                for (i, f) in index.files.iter().enumerate() {
                    let lower = f.path.to_ascii_lowercase();
                    if lower.ends_with(".dds") && lower.starts_with("art/particles/") {
                        selected_indices.insert(i);
                    }
                }
            }
            ExtractPreset::Audio => {
                for (i, f) in index.files.iter().enumerate() {
                    let lower = f.path.to_ascii_lowercase();
                    if lower.ends_with(".ogg") || lower.ends_with(".wav") {
                        selected_indices.insert(i);
                    }
                }
            }
            ExtractPreset::Fonts => {
                for (i, f) in index.files.iter().enumerate() {
                    if f.path.to_ascii_lowercase().ends_with(".ttf") {
                        selected_indices.insert(i);
                    }
                }
            }
            ExtractPreset::All => {
                for i in 0..index.files.len() {
                    selected_indices.insert(i);
                }
            }
        }
    }

    if !opts.globs.is_empty() {
        let gs = build_globset(&opts.globs)?;
        for (i, f) in index.files.iter().enumerate() {
            if gs.is_match(f.path.to_ascii_lowercase()) {
                selected_indices.insert(i);
            }
        }
    }

    if let Some(list_path) = &opts.from_list {
        let wanted = load_path_list(list_path)?;
        for (i, f) in index.files.iter().enumerate() {
            if wanted.contains(&f.path.to_ascii_lowercase()) {
                selected_indices.insert(i);
            }
        }
    }

    let mut out: Vec<&IndexedFile> = selected_indices
        .into_iter()
        .map(|i| &index.files[i])
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));

    if let Some(lim) = opts.limit {
        out.truncate(lim);
    }

    Ok(out)
}

fn is_non_english_data(lower_path: &str) -> bool {
    LOCALE_SEGMENTS.iter().any(|seg| lower_path.contains(seg))
}

fn build_globset(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for p in patterns {
        builder.add(Glob::new(&p.to_ascii_lowercase())?);
    }
    Ok(builder.build()?)
}

fn load_path_list(path: &Path) -> Result<HashSet<String>> {
    let f = fs::File::open(path)
        .with_context(|| format!("Failed to open path list {}", path.display()))?;
    let mut set = HashSet::new();
    for line in std::io::BufReader::new(f).lines() {
        let line = line?;
        let trimmed = line.trim().trim_matches('"').replace('\\', "/");
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        set.insert(trimmed.to_ascii_lowercase());
    }
    Ok(set)
}

/// If `bytes` is a UTF-16LE text file (with BOM `FF FE`), decode it cleanly to UTF-8.
/// Never touches `.datc64` or binary files.
fn maybe_convert_utf16le_to_utf8(path: &str, bytes: Vec<u8>) -> (Vec<u8>, bool) {
    let ext = file_extension(path);
    if ext == ".datc64" || ext == ".dat64" || ext == ".datl64" || ext == ".dds" || ext == ".ogg" {
        return (bytes, false);
    }
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE && bytes.len() % 2 == 0 {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        if let Ok(text) = String::from_utf16(&units) {
            return (text.into_bytes(), true);
        }
    }
    (bytes, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_utf16le_bom_to_utf8() {
        let mut raw = vec![0xFF, 0xFE];
        for u in "version 2\r\nname = \"Sword\"\r\n".encode_utf16() {
            raw.extend_from_slice(&u.to_le_bytes());
        }
        let (out, converted) = maybe_convert_utf16le_to_utf8("metadata/items/sword.it", raw);
        assert!(converted);
        assert_eq!(String::from_utf8(out).unwrap(), "version 2\r\nname = \"Sword\"\r\n");
    }

    #[test]
    fn skips_datc64_even_if_starts_with_fffe() {
        let raw = vec![0xFF, 0xFE, 0x00, 0x00];
        let (out, converted) = maybe_convert_utf16le_to_utf8("data/test.datc64", raw.clone());
        assert!(!converted);
        assert_eq!(out, raw);
    }
}
