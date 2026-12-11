use crate::bundle::{SliceRequest, read_bundle_slices};
use crate::index::{BundleIndex, IndexedFile};
use crate::safety::ReadOnlyBundleStore;
use anyhow::Result;
use rayon::prelude::*;
use std::collections::HashMap;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContentKind {
    Utf8Text,
    Utf16LeText,
    Datc64,
    Binary,
    Mixed,
    Empty,
}

impl fmt::Display for ContentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ContentKind::Utf8Text => write!(f, "UTF-8 text"),
            ContentKind::Utf16LeText => write!(f, "UTF-16LE text"),
            ContentKind::Datc64 => write!(f, "datc64 table"),
            ContentKind::Binary => write!(f, "binary"),
            ContentKind::Mixed => write!(f, "mixed (text+bin)"),
            ContentKind::Empty => write!(f, "empty"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExtStats {
    pub extension: String,
    pub count: usize,
    pub total_bytes: u64,
    pub kind: Option<ContentKind>,
    pub sample_path: String,
}

#[derive(Debug, Clone)]
pub struct DirStats {
    pub top_dir: String,
    pub count: usize,
    pub total_bytes: u64,
}

pub fn file_extension(path: &str) -> String {
    let fname = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match fname.rfind('.') {
        Some(dot) if dot > 0 && dot + 1 < fname.len() => fname[dot..].to_ascii_lowercase(),
        _ => "(no ext)".to_string(),
    }
}

pub fn top_level_dir(path: &str) -> String {
    match path.find(['/', '\\']) {
        Some(idx) => path[..idx].to_ascii_lowercase(),
        None => "(root)".to_string(),
    }
}

pub fn compute_stats(index: &BundleIndex) -> (Vec<DirStats>, Vec<ExtStats>) {
    let mut dirs: HashMap<String, (usize, u64)> = HashMap::new();
    let mut exts: HashMap<String, (usize, u64, String)> = HashMap::new();

    for f in &index.files {
        let d = dirs.entry(top_level_dir(&f.path)).or_insert((0, 0));
        d.0 += 1;
        d.1 += f.size as u64;

        let ext = file_extension(&f.path);
        let e = exts.entry(ext).or_insert_with(|| (0, 0, f.path.clone()));
        e.0 += 1;
        e.1 += f.size as u64;
    }

    let mut dir_list: Vec<DirStats> = dirs
        .into_iter()
        .map(|(top_dir, (count, total_bytes))| DirStats {
            top_dir,
            count,
            total_bytes,
        })
        .collect();
    dir_list.sort_by(|a, b| b.total_bytes.cmp(&a.total_bytes));

    let mut ext_list: Vec<ExtStats> = exts
        .into_iter()
        .map(|(extension, (count, total_bytes, sample_path))| ExtStats {
            extension,
            count,
            total_bytes,
            kind: None,
            sample_path,
        })
        .collect();
    ext_list.sort_by(|a, b| b.total_bytes.cmp(&a.total_bytes));

    (dir_list, ext_list)
}

/// Sample up to `samples_per_ext` non-empty files for each extension directly from
/// `ReadOnlyBundleStore` (in memory, zero disk writes!) and classify each extension.
pub fn probe_extensions(
    store: &ReadOnlyBundleStore,
    index: &BundleIndex,
    samples_per_ext: usize,
) -> Result<Vec<ExtStats>> {
    let mut by_ext: HashMap<String, Vec<&IndexedFile>> = HashMap::new();
    let mut totals: HashMap<String, (usize, u64, String)> = HashMap::new();

    for f in &index.files {
        let ext = file_extension(&f.path);
        let t = totals
            .entry(ext.clone())
            .or_insert_with(|| (0, 0, f.path.clone()));
        t.0 += 1;
        t.1 += f.size as u64;

        // Collect a few reasonably sized non-empty candidates (prefer <= 64 KiB for fast probing)
        let list = by_ext.entry(ext).or_default();
        if f.size > 0 && list.len() < samples_per_ext * 4 {
            list.push(f);
        }
    }

    // Pick up to `samples_per_ext` smallest non-empty files per extension, and group by bundle_index.
    let mut bundle_jobs: HashMap<u32, Vec<(String, &IndexedFile)>> = HashMap::new();
    for (ext, mut candidates) in by_ext {
        candidates.sort_by_key(|f| f.size);
        for f in candidates.into_iter().take(samples_per_ext) {
            bundle_jobs
                .entry(f.bundle_index)
                .or_default()
                .push((ext.clone(), f));
        }
    }

    // Read samples in parallel grouped by bundle!
    let jobs_vec: Vec<(u32, Vec<(String, &IndexedFile)>)> = bundle_jobs.into_iter().collect();
    let classifications: Vec<(String, ContentKind)> = jobs_vec
        .into_par_iter()
        .flat_map(|(bundle_idx, items)| {
            let bundle_name = &index.bundles[bundle_idx as usize].name;
            let mut file = match store.open_bundle_readonly(bundle_name) {
                Ok(f) => f,
                Err(_) => return Vec::new(),
            };
            // Only need up to first 4096 bytes of each sample to classify text vs binary!
            let reqs: Vec<SliceRequest> = items
                .iter()
                .map(|(_, f)| SliceRequest {
                    offset: f.offset,
                    size: f.size.min(4096),
                })
                .collect();
            let blobs = match read_bundle_slices(&mut file, &reqs) {
                Ok(b) => b,
                Err(_) => return Vec::new(),
            };
            items
                .into_iter()
                .zip(blobs)
                .map(|((ext, f), blob)| (ext.clone(), classify_sample(&ext, &f.path, &blob)))
                .collect::<Vec<_>>()
        })
        .collect();

    let mut ext_kinds: HashMap<String, Vec<ContentKind>> = HashMap::new();
    for (ext, k) in classifications {
        ext_kinds.entry(ext).or_default().push(k);
    }

    let mut out: Vec<ExtStats> = totals
        .into_iter()
        .map(|(ext, (count, total_bytes, sample_path))| {
            let kind = ext_kinds.get(&ext).map(|ks| merge_kinds(ks));
            ExtStats {
                extension: ext,
                count,
                total_bytes,
                kind: kind.or(Some(ContentKind::Empty)),
                sample_path,
            }
        })
        .collect();

    out.sort_by(|a, b| b.total_bytes.cmp(&a.total_bytes));
    Ok(out)
}

pub fn classify_sample(ext: &str, _path: &str, bytes: &[u8]) -> ContentKind {
    if ext == ".datc64" || ext == ".dat64" || ext == ".datl64" {
        return ContentKind::Datc64;
    }
    if bytes.is_empty() {
        return ContentKind::Empty;
    }

    // Check UTF-16LE BOM (FF FE)
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        if is_mostly_printable_utf16le(&bytes[2..]) {
            return ContentKind::Utf16LeText;
        }
    }

    // Check UTF-16LE without BOM (common for PoE metadata files: even bytes ASCII, odd bytes 0x00)
    if bytes.len() >= 8 && bytes.len() % 2 == 0 {
        let pairs = bytes.len() / 2;
        let zero_hi = bytes.chunks_exact(2).filter(|c| c[1] == 0).count();
        if zero_hi * 100 / pairs >= 85 && is_mostly_printable_utf16le(bytes) {
            return ContentKind::Utf16LeText;
        }
    }

    // Check UTF-8 text (optional UTF-8 BOM EF BB BF)
    let slice = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        &bytes[3..]
    } else {
        bytes
    };
    // Truncate up to 3 trailing bytes in case our 4096-byte sample sliced a multi-byte UTF-8 char
    let utf8_str = valid_utf8_prefix(slice);
    if !utf8_str.is_empty() && utf8_str.len() + 4 >= slice.len() {
        let total = utf8_str.chars().count();
        if total > 0 {
            let printable = utf8_str
                .chars()
                .filter(|&c| {
                    c == '\n'
                        || c == '\r'
                        || c == '\t'
                        || (!c.is_control() && c != '\u{FFFD}')
                })
                .count();
            if printable * 100 / total >= 95 {
                return ContentKind::Utf8Text;
            }
        }
    }

    ContentKind::Binary
}

fn is_mostly_printable_utf16le(bytes: &[u8]) -> bool {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    if units.is_empty() {
        return false;
    }
    let mut total = 0usize;
    let mut printable = 0usize;
    for res in char::decode_utf16(units) {
        total += 1;
        if let Ok(c) = res {
            if c == '\n' || c == '\r' || c == '\t' || !c.is_control() {
                printable += 1;
            }
        }
    }
    total > 0 && printable * 100 / total >= 92
}

fn valid_utf8_prefix(bytes: &[u8]) -> &str {
    match std::str::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap_or(""),
    }
}

fn merge_kinds(kinds: &[ContentKind]) -> ContentKind {
    if kinds.is_empty() {
        return ContentKind::Empty;
    }
    let first = kinds[0];
    if kinds.iter().all(|&k| k == first) {
        return first;
    }
    let has_text = kinds
        .iter()
        .any(|k| matches!(k, ContentKind::Utf8Text | ContentKind::Utf16LeText));
    let has_bin = kinds.iter().any(|k| matches!(k, ContentKind::Binary));
    if has_text && !has_bin {
        // Mix of UTF-8 and UTF-16LE -> still text (prefer UTF-16LE if present so normalizer handles it)
        if kinds.contains(&ContentKind::Utf16LeText) {
            ContentKind::Utf16LeText
        } else {
            ContentKind::Utf8Text
        }
    } else if has_text && has_bin {
        ContentKind::Mixed
    } else {
        ContentKind::Binary
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_utf8_utf16le_and_binary() {
        assert_eq!(
            classify_sample(".txt", "a.txt", b"hello world\r\nfoo = 1\n"),
            ContentKind::Utf8Text
        );

        let mut utf16 = vec![0xFF, 0xFE];
        for u in "version 2\r\nextends \"Metadata/Items/Item\"\r\n".encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(
            classify_sample(".it", "a.it", &utf16),
            ContentKind::Utf16LeText
        );

        assert_eq!(
            classify_sample(".dds", "a.dds", &[0x44, 0x44, 0x53, 0x20, 0x7C, 0x00, 0x00, 0x00, 0xFF, 0x01, 0x02]),
            ContentKind::Binary
        );
    }
}
