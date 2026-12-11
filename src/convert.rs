use anyhow::{Context, Result, bail};
use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

const DDS_MAGIC: &[u8; 4] = b"DDS ";

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum DdsDecodeOutcome {
    /// Decoded into RGBA8 PNG bytes (plus dimensions and DXGI/FourCC info).
    Decoded {
        png_bytes: Vec<u8>,
        width: u32,
        height: u32,
        was_brotli: bool,
    },
    /// PoE texture redirect file (starts with `*` followed by target virtual path).
    Redirect(String),
}

/// Unwrap PoE's optional Brotli container or prefix bytes to locate a standard `DDS ` stream,
/// then decode the top mipmap (BC1–BC7, DX10, RGBA, etc.) into PNG bytes.
pub fn decode_poe_dds_to_png(raw: &[u8]) -> Result<DdsDecodeOutcome> {
    if raw.is_empty() {
        bail!("Empty DDS payload");
    }

    // 1. PoE texture redirect stub (`*Art/Textures/...dds`)
    if raw[0] == b'*' {
        let target = String::from_utf8_lossy(&raw[1..]).trim().to_owned();
        return Ok(DdsDecodeOutcome::Redirect(target));
    }

    // 2. Direct standard `DDS ` header or Brotli-wrapped `[u32 uncomp_size][brotli stream]`
    let (dds_bytes, was_brotli): (std::borrow::Cow<'_, [u8]>, bool) =
        if raw.starts_with(DDS_MAGIC) {
            (std::borrow::Cow::Borrowed(raw), false)
        } else if let Some(pos) = find_dds_magic_near_start(raw, 64) {
            (std::borrow::Cow::Borrowed(&raw[pos..]), false)
        } else if raw.len() > 4 {
            // Try Brotli decompression skipping the 4-byte uncompressed size prefix
            let mut decompressed = Vec::new();
            let mut reader = brotli::Decompressor::new(&raw[4..], 4096);
            reader
                .read_to_end(&mut decompressed)
                .context("Not a raw DDS file and Brotli decompression failed")?;
            if let Some(pos) = find_dds_magic_near_start(&decompressed, 64) {
                (std::borrow::Cow::Owned(decompressed[pos..].to_vec()), true)
            } else {
                bail!("Brotli decompressed {} bytes, but no 'DDS ' header found", decompressed.len());
            }
        } else {
            bail!("File too small to be a valid DDS texture ({} bytes)", raw.len());
        };

    // 3. Parse DDS container via `ddsfile`
    let mut cursor = Cursor::new(dds_bytes.as_ref());
    let dds = ddsfile::Dds::read(&mut cursor).context("Failed parsing DDS header/payload")?;

    // 4. Decode mip 0 (layer 0) via `image_dds` -> RGBA8 `image::RgbaImage`
    let rgba = image_dds::image_from_dds(&dds, 0)
        .context("Failed decoding DDS pixel format (image_dds)")?;
    let (width, height) = rgba.dimensions();

    // 5. Encode to PNG in memory
    let mut png_bytes = Vec::new();
    let dyn_img = image::DynamicImage::ImageRgba8(rgba);
    dyn_img
        .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .context("Failed encoding PNG")?;

    Ok(DdsDecodeOutcome::Decoded {
        png_bytes,
        width,
        height,
        was_brotli,
    })
}

fn find_dds_magic_near_start(bytes: &[u8], max_offset: usize) -> Option<usize> {
    let limit = bytes.len().saturating_sub(4).min(max_offset);
    for i in 0..=limit {
        if &bytes[i..i + 4] == DDS_MAGIC {
            return Some(i);
        }
    }
    None
}

#[derive(Debug, Default)]
pub struct ConvertSummary {
    pub total_files: usize,
    pub converted: usize,
    pub redirects: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
}

/// Convert a single `.dds` file or recursively convert all `.dds` files under `input`.
pub fn convert_dds_path(
    input: &Path,
    output_root: Option<&Path>,
    skip_existing: bool,
) -> Result<ConvertSummary> {
    let mut dds_files = Vec::new();
    if input.is_file() {
        dds_files.push(input.to_path_buf());
    } else if input.is_dir() {
        collect_dds_files_recursive(input, &mut dds_files)?;
    } else {
        bail!("Input path does not exist: {}", input.display());
    }

    let total_files = dds_files.len();
    if total_files == 0 {
        return Ok(ConvertSummary::default());
    }

    let pb = ProgressBar::new(total_files as u64);
    pb.set_style(
        ProgressStyle::with_template(
            "{spinner:.green} [{elapsed_precise}] [{wide_bar:.cyan/blue}] {pos}/{len} textures ({eta})",
        )
        .unwrap()
        .progress_chars("#>-"),
    );

    let converted = AtomicUsize::new(0);
    let redirects = AtomicUsize::new(0);
    let skipped = AtomicUsize::new(0);

    let errors: Vec<String> = dds_files
        .into_par_iter()
        .filter_map(|src| {
            let dst = match output_root {
                Some(out_dir) if input.is_dir() => {
                    let rel = src.strip_prefix(input).unwrap_or(&src);
                    out_dir.join(rel).with_extension("png")
                }
                Some(out_dir) => {
                    let fname = src.file_name().unwrap_or_default();
                    out_dir.join(fname).with_extension("png")
                }
                None => src.with_extension("png"),
            };

            if skip_existing && dst.exists() {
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

            let res = match decode_poe_dds_to_png(&raw) {
                Ok(DdsDecodeOutcome::Decoded { png_bytes, .. }) => {
                    if let Some(parent) = dst.parent() {
                        if let Err(e) = fs::create_dir_all(parent) {
                            pb.inc(1);
                            return Some(format!("mkdir {}: {e}", parent.display()));
                        }
                    }
                    match fs::write(&dst, png_bytes) {
                        Ok(()) => {
                            converted.fetch_add(1, Ordering::Relaxed);
                            None
                        }
                        Err(e) => Some(format!("write {}: {e}", dst.display())),
                    }
                }
                Ok(DdsDecodeOutcome::Redirect(_)) => {
                    redirects.fetch_add(1, Ordering::Relaxed);
                    None
                }
                Err(e) => Some(format!("{}: {e:#}", src.display())),
            };

            pb.inc(1);
            res
        })
        .collect();

    pb.finish_and_clear();

    Ok(ConvertSummary {
        total_files,
        converted: converted.load(Ordering::Relaxed),
        redirects: redirects.load(Ordering::Relaxed),
        skipped: skipped.load(Ordering::Relaxed),
        errors,
    })
}

fn collect_dds_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_dds_files_recursive(&path, out)?;
        } else if path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.eq_ignore_ascii_case("dds"))
            .unwrap_or(false)
        {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_poe_texture_redirect() {
        let res = decode_poe_dds_to_png(b"*Art/Textures/Other.dds").unwrap();
        match res {
            DdsDecodeOutcome::Redirect(p) => assert_eq!(p, "Art/Textures/Other.dds"),
            _ => panic!("Expected Redirect"),
        }
    }
}
