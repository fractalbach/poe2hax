use crate::index::BundleIndex;
use crate::probe::{file_extension, format_bytes};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct CategoryRow {
    pub name: String,
    pub files: usize,
    pub bytes: u64,
    pub notes: &'static str,
}

#[derive(Debug, Clone)]
pub struct PathBucket {
    pub prefix: String,
    pub files: usize,
    pub bytes: u64,
}

pub fn print_survey(index: &BundleIndex, drill_threshold_mb: u64) {
    let total_files = index.files.len();
    let total_bytes: u64 = index.files.iter().map(|f| f.size as u64).sum();

    println!("=========================================================================");
    println!(
        "PoE2 Asset Survey: {} files | {} uncompressed",
        total_files,
        format_bytes(total_bytes)
    );
    println!("=========================================================================\n");

    // 1. High-level logical categories
    let mut cats: HashMap<&'static str, (usize, u64, &'static str)> = HashMap::new();
    for f in &index.files {
        let lower = f.path.to_ascii_lowercase();
        let ext = file_extension(&lower);
        let (cat, note) = classify_logical_category(&lower, &ext);
        let entry = cats.entry(cat).or_insert((0, 0, note));
        entry.0 += 1;
        entry.1 += f.size as u64;
    }

    let mut cat_rows: Vec<CategoryRow> = cats
        .into_iter()
        .map(|(name, (files, bytes, notes))| CategoryRow {
            name: name.to_owned(),
            files,
            bytes,
            notes,
        })
        .collect();
    cat_rows.sort_by(|a, b| b.bytes.cmp(&a.bytes));

    println!("=== 1. Asset Categories Overview ===");
    println!(
        "{:<34} {:>10} {:>12} {:>6}  {}",
        "Category", "Files", "Uncompressed", "Share", "Extract / View Notes"
    );
    for c in &cat_rows {
        let pct = if total_bytes > 0 {
            (c.bytes as f64 / total_bytes as f64) * 100.0
        } else {
            0.0
        };
        println!(
            "{:<34} {:>10} {:>12} {:>5.1}%  {}",
            c.name,
            c.files,
            format_bytes(c.bytes),
            pct,
            c.notes
        );
    }

    // 2. Drill-down of major folders (depth 2, and depth 3 for any depth-2 bucket > threshold)
    let threshold_bytes = drill_threshold_mb * 1024 * 1024;
    let major_roots = ["art", "metadata", "audio", "minimap", "data"];

    println!("\n=== 2. Breakdown of Major Asset Directories ===");
    for root in major_roots {
        let prefix = format!("{root}/");
        let mut root_files = 0usize;
        let mut root_bytes = 0u64;
        let mut depth2: HashMap<String, (usize, u64)> = HashMap::new();
        let mut depth3: HashMap<String, HashMap<String, (usize, u64)>> = HashMap::new();

        for f in &index.files {
            let lower = f.path.to_ascii_lowercase();
            if !lower.starts_with(&prefix) {
                continue;
            }
            root_files += 1;
            root_bytes += f.size as u64;

            let rest = &lower[prefix.len()..];
            let mut parts = rest.split('/');
            let p2 = parts.next().unwrap_or("(file)");
            let d2_key = if rest.contains('/') {
                format!("{root}/{p2}/")
            } else {
                format!("{root}/(root files)")
            };
            let e2 = depth2.entry(d2_key.clone()).or_insert((0, 0));
            e2.0 += 1;
            e2.1 += f.size as u64;

            if let Some(p3) = parts.next() {
                if parts.next().is_some() {
                    let d3_key = format!("{root}/{p2}/{p3}/");
                    let e3 = depth3
                        .entry(d2_key)
                        .or_default()
                        .entry(d3_key)
                        .or_insert((0, 0));
                    e3.0 += 1;
                    e3.1 += f.size as u64;
                }
            }
        }

        println!(
            "\n--- {root}/ ({root_files} files, {}) ---",
            format_bytes(root_bytes)
        );
        let mut d2_list: Vec<PathBucket> = depth2
            .into_iter()
            .map(|(prefix, (files, bytes))| PathBucket {
                prefix,
                files,
                bytes,
            })
            .collect();
        d2_list.sort_by(|a, b| b.bytes.cmp(&a.bytes));

        for b2 in d2_list.iter().take(15) {
            println!(
                "  {:<42} {:>9} files {:>11}",
                b2.prefix,
                b2.files,
                format_bytes(b2.bytes)
            );
            if b2.bytes >= threshold_bytes {
                if let Some(sub) = depth3.get(&b2.prefix) {
                    let mut d3_list: Vec<PathBucket> = sub
                        .iter()
                        .map(|(p, &(files, bytes))| PathBucket {
                            prefix: p.clone(),
                            files,
                            bytes,
                        })
                        .collect();
                    d3_list.sort_by(|a, b| b.bytes.cmp(&a.bytes));
                    for b3 in d3_list.iter().take(10) {
                        println!(
                            "      {:<38} {:>9} files {:>11}",
                            b3.prefix,
                            b3.files,
                            format_bytes(b3.bytes)
                        );
                    }
                    if d3_list.len() > 10 {
                        println!("      ... ({} more subfolders)", d3_list.len() - 10);
                    }
                }
            }
        }
        if d2_list.len() > 15 {
            println!("  ... ({} more subfolders)", d2_list.len() - 15);
        }
    }

    // 3. Dedicated breakdown of textures (.dds) by subcategory so user knows 2D UI vs 3D textures vs VFX!
    println!("\n=== 3. Textures (.dds) Sub-Category Breakdown ===");
    let mut dds_buckets: HashMap<String, (usize, u64)> = HashMap::new();
    let mut dds_total_files = 0usize;
    let mut dds_total_bytes = 0u64;
    for f in &index.files {
        let lower = f.path.to_ascii_lowercase();
        if !lower.ends_with(".dds") {
            continue;
        }
        dds_total_files += 1;
        dds_total_bytes += f.size as u64;
        let bucket = dds_bucket_name(&lower);
        let e = dds_buckets.entry(bucket).or_insert((0, 0));
        e.0 += 1;
        e.1 += f.size as u64;
    }
    let mut dds_rows: Vec<(String, usize, u64)> = dds_buckets
        .into_iter()
        .map(|(k, (c, b))| (k, c, b))
        .collect();
    dds_rows.sort_by(|a, b| b.2.cmp(&a.2));
    println!(
        "Total .dds: {} files | {}",
        dds_total_files,
        format_bytes(dds_total_bytes)
    );
    for (k, c, b) in dds_rows.iter().take(20) {
        println!("  {:<42} {:>9} files {:>11}", k, c, format_bytes(*b));
    }
}

fn dds_bucket_name(lower: &str) -> String {
    let parts: Vec<&str> = lower.split('/').collect();
    if parts.len() >= 3 && parts[0] == "art" {
        format!("{}/{}/{}/", parts[0], parts[1], parts[2])
    } else if parts.len() >= 2 {
        format!("{}/{}/", parts[0], parts[1])
    } else {
        "(root)".to_owned()
    }
}

fn classify_logical_category(lower: &str, ext: &str) -> (&'static str, &'static str) {
    if lower.starts_with("shadercache") || lower.starts_with("cachedhlslshaders/") {
        return (
            "GPU Shader Caches",
            "Precompiled Vulkan/DX11/DX12/console blobs (skip)",
        );
    }
    if ext == ".dds" || ext == ".header" {
        return (
            "Textures & 2D Art (.dds/.header)",
            "Convertible to PNG via convert-dds",
        );
    }
    if matches!(ext, ".tgm" | ".smd" | ".fmt" | ".ast" | ".mtp") {
        return (
            "3D Meshes, Terrain & Animations",
            "Proprietary binary geometry/rigs",
        );
    }
    if ext == ".ogg" || ext == ".wav" {
        return (
            "Audio (.ogg / .wav)",
            "Playable directly as-is once extracted!",
        );
    }
    if ext == ".datc64" || ext == ".dat" {
        if lower.contains("/french/")
            || lower.contains("/german/")
            || lower.contains("/japanese/")
            || lower.contains("/korean/")
            || lower.contains("/portuguese/")
            || lower.contains("/russian/")
            || lower.contains("/simplified chinese/")
            || lower.contains("/spanish/")
            || lower.contains("/thai/")
            || lower.contains("/traditional chinese/")
        {
            return (
                "Database Tables (Localized)",
                "Non-English .datc64 translations",
            );
        }
        return (
            "Database Tables (English Base)",
            "Decoded to JSON & poe2.sqlite via decode-dat",
        );
    }
    if ext == ".ttf" {
        return ("Fonts (.ttf)", "Usable directly as standard TrueType fonts");
    }
    if matches!(
        ext,
        ".mat" | ".pet" | ".fxgraph" | ".ao" | ".arm" | ".tdt" | ".tgt" | ".tmd" | ".trl" | ".amd" | ".sm" | ".epk"
    ) {
        return (
            "Text: VFX / Materials / Terrain",
            "UTF-16LE text (extracted via --preset text)",
        );
    }
    if matches!(
        ext,
        ".ot" | ".it" | ".csd" | ".txt" | ".ui" | ".json" | ".xml" | ".filter" | ".geal" | ".hlsl" | ".ffx" | ".h" | ".inc" | ".hideout" | ".env" | ".act" | ".dgr" | ".tst" | ".rs" | ".tsi" | ".ddt" | ".gt" | ".atlas" | ".atl" | ".tmo" | ".mtd" | ".gft" | ".tgr" | ".ecf" | ".dlp" | ".et" | ".toy" | ".cht" | ".clt" | ".dct" | ".fgp"
    ) {
        return (
            "Text: Core Gameplay & Shaders",
            "UTF-16LE/UTF-8 text (extracted via --preset core)",
        );
    }
    ("Other / Misc Binary", "Engine-specific binary files")
}
