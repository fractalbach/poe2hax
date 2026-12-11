use crate::bundle::{decompress_bundle_file, decompress_bundle_slice};
use crate::murmur::hash_poe_path;
use crate::safety::ReadOnlyBundleStore;
use anyhow::{Context, Result, bail};
use std::collections::HashMap;

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct BundleInfo {
    pub name: String,
    pub uncompressed_size: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct RawFileEntry {
    pub hash: u64,
    pub bundle_index: u32,
    pub offset: u32,
    pub size: u32,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub struct PathRepEntry {
    pub hash: u64,
    pub payload_offset: u32,
    pub payload_size: u32,
    pub payload_recursive_size: u32,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct IndexedFile {
    pub path: String,
    pub hash: u64,
    pub bundle_index: u32,
    pub offset: u32,
    pub size: u32,
}

#[derive(Debug)]
pub struct BundleIndex {
    pub bundles: Vec<BundleInfo>,
    pub files: Vec<IndexedFile>,
    pub total_raw_file_entries: usize,
    pub unmapped_file_entries: usize,
}

impl BundleIndex {
    pub fn load(store: &ReadOnlyBundleStore) -> Result<Self> {
        let mut index_file = store.open_index_readonly()?;
        let data = decompress_bundle_file(&mut index_file)
            .context("Failed to decompress Bundles2/_.index.bin")?;
        Self::parse(&data)
    }

    pub fn parse(data: &[u8]) -> Result<Self> {
        let mut cur = Cursor::new(data);

        // 1. Bundle list
        let bundle_count = cur.read_u32()? as usize;
        let mut bundles = Vec::with_capacity(bundle_count);
        for _ in 0..bundle_count {
            let name_len = cur.read_u32()? as usize;
            let name_bytes = cur.read_bytes(name_len)?;
            let name = std::str::from_utf8(name_bytes)
                .context("Invalid UTF-8 in bundle name")?
                .to_owned();
            let uncompressed_size = cur.read_u32()?;
            bundles.push(BundleInfo {
                name,
                uncompressed_size,
            });
        }

        // 2. File lookup entries
        let file_count = cur.read_u32()? as usize;
        let mut file_map: HashMap<u64, RawFileEntry> = HashMap::with_capacity(file_count);
        for _ in 0..file_count {
            let hash = cur.read_u64()?;
            let bundle_index = cur.read_u32()?;
            let offset = cur.read_u32()?;
            let size = cur.read_u32()?;
            file_map.insert(
                hash,
                RawFileEntry {
                    hash,
                    bundle_index,
                    offset,
                    size,
                },
            );
        }

        // 3. Path representation entries
        let path_rep_count = cur.read_u32()? as usize;
        let mut path_reps = Vec::with_capacity(path_rep_count);
        for _ in 0..path_rep_count {
            let hash = cur.read_u64()?;
            let payload_offset = cur.read_u32()?;
            let payload_size = cur.read_u32()?;
            let payload_recursive_size = cur.read_u32()?;
            path_reps.push(PathRepEntry {
                hash,
                payload_offset,
                payload_size,
                payload_recursive_size,
            });
        }

        // 4. Nested path_rep bundle (rest of `_.index.bin`)
        let path_rep_bundle_raw = cur.remaining();
        let path_rep_data = decompress_bundle_slice(path_rep_bundle_raw)
            .context("Failed to decompress nested path_rep bundle in _.index.bin")?;

        // 5. Reconstruct all virtual file paths and join with file_map by MurmurHash64A
        let mut files = Vec::with_capacity(file_count);
        let mut seen_hashes = HashMap::<u64, bool>::with_capacity(file_count);

        for rep in &path_reps {
            let start = rep.payload_offset as usize;
            let end = start + rep.payload_size as usize;
            if end > path_rep_data.len() {
                bail!(
                    "path_rep slice {}..{} exceeds path_rep_data length {}",
                    start,
                    end,
                    path_rep_data.len()
                );
            }
            let slice = &path_rep_data[start..end];
            decode_path_rep_slice(slice, |path| {
                let h = hash_poe_path(&path);
                if let Some(entry) = file_map.get(&h) {
                    if seen_hashes.insert(h, true).is_none() {
                        files.push(IndexedFile {
                            path,
                            hash: entry.hash,
                            bundle_index: entry.bundle_index,
                            offset: entry.offset,
                            size: entry.size,
                        });
                    }
                }
            })?;
        }

        let unmapped_file_entries = file_map.len().saturating_sub(seen_hashes.len());

        Ok(Self {
            bundles,
            files,
            total_raw_file_entries: file_count,
            unmapped_file_entries,
        })
    }
}

fn decode_path_rep_slice<F>(slice: &[u8], mut on_path: F) -> Result<()>
where
    F: FnMut(String),
{
    let mut bases: Vec<String> = Vec::new();
    let mut base_phase = false;
    let mut pos = 0usize;

    while pos + 4 <= slice.len() {
        let cmd = u32::from_le_bytes(slice[pos..pos + 4].try_into().unwrap());
        pos += 4;

        if cmd == 0 {
            base_phase = !base_phase;
            if base_phase {
                bases.clear();
            }
            continue;
        }

        let nul_rel = slice[pos..]
            .iter()
            .position(|&b| b == 0)
            .context("Unterminated string in path_rep payload")?;
        let text = std::str::from_utf8(&slice[pos..pos + nul_rel])
            .context("Non-UTF8 path segment in path_rep payload")?;
        pos += nul_rel + 1;

        let idx = (cmd - 1) as usize;
        let built = if idx < bases.len() {
            let mut s = String::with_capacity(bases[idx].len() + text.len());
            s.push_str(&bases[idx]);
            s.push_str(text);
            s
        } else {
            text.to_owned()
        };

        if base_phase {
            bases.push(built);
        } else {
            on_path(built);
        }
    }

    Ok(())
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self.pos + len;
        if end > self.data.len() {
            bail!("Unexpected EOF at offset {} (needed {len} bytes)", self.pos);
        }
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn read_u32(&mut self) -> Result<u32> {
        let b = self.read_bytes(4)?;
        Ok(u32::from_le_bytes(b.try_into().unwrap()))
    }

    fn read_u64(&mut self) -> Result<u64> {
        let b = self.read_bytes(8)?;
        Ok(u64::from_le_bytes(b.try_into().unwrap()))
    }

    fn remaining(&self) -> &'a [u8] {
        &self.data[self.pos..]
    }
}
