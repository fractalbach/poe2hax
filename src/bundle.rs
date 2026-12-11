use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

/// Parsed header of a PoE1/PoE2 `.bundle.bin` container (including `_.index.bin` and nested bundles).
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct BundleHeader {
    pub uncompressed_size: u64,
    pub total_payload_size: u64,
    pub head_payload_size: u32,
    pub first_file_encode: u32,
    pub block_count: u32,
    pub block_granularity: u32,
    pub block_sizes: Vec<u32>,
    /// Byte offset inside the bundle stream where the first compressed block starts.
    pub payload_start: u64,
}

impl BundleHeader {
    pub fn parse_from_slice(data: &[u8]) -> Result<Self> {
        if data.len() < 12 {
            bail!("Bundle too small for outer header ({} bytes)", data.len());
        }
        let uncompressed_size_32 = read_u32(data, 0);
        let total_payload_size_32 = read_u32(data, 4);
        let head_payload_size = read_u32(data, 8);

        let payload_start = 12usize + head_payload_size as usize;
        if data.len() < payload_start {
            bail!(
                "Bundle truncated in head payload (need {} bytes, have {})",
                payload_start,
                data.len()
            );
        }

        Self::parse_head_payload(
            uncompressed_size_32,
            total_payload_size_32,
            head_payload_size,
            &data[12..payload_start],
        )
    }

    pub fn parse_from_file(file: &mut File) -> Result<Self> {
        let mut outer = [0u8; 12];
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut outer)
            .context("Failed reading 12-byte bundle outer header")?;

        let uncompressed_size_32 = read_u32(&outer, 0);
        let total_payload_size_32 = read_u32(&outer, 4);
        let head_payload_size = read_u32(&outer, 8);

        let mut head = vec![0u8; head_payload_size as usize];
        file.read_exact(&mut head)
            .with_context(|| format!("Failed reading {head_payload_size}-byte bundle head payload"))?;

        Self::parse_head_payload(
            uncompressed_size_32,
            total_payload_size_32,
            head_payload_size,
            &head,
        )
    }

    fn parse_head_payload(
        _uncompressed_size_32: u32,
        _total_payload_size_32: u32,
        head_payload_size: u32,
        head: &[u8],
    ) -> Result<Self> {
        if head.len() < 48 {
            bail!("Bundle head payload too small ({} bytes)", head.len());
        }
        let first_file_encode = read_u32(head, 0);
        let _unk10 = read_u32(head, 4);
        let uncompressed_size = read_u64(head, 8);
        let total_payload_size = read_u64(head, 16);
        let block_count = read_u32(head, 24);
        let block_granularity = read_u32(head, 28);
        // 16 bytes of reserved/unknown u32[4] at offsets 32..48

        let expected_head = 48usize + (block_count as usize) * 4;
        if head.len() < expected_head {
            bail!(
                "Bundle head payload shorter than block_sizes table (have {}, need {})",
                head.len(),
                expected_head
            );
        }

        let mut block_sizes = Vec::with_capacity(block_count as usize);
        for i in 0..block_count as usize {
            block_sizes.push(read_u32(head, 48 + i * 4));
        }

        Ok(Self {
            uncompressed_size,
            total_payload_size,
            head_payload_size,
            first_file_encode,
            block_count,
            block_granularity,
            block_sizes,
            payload_start: 12 + head_payload_size as u64,
        })
    }

    /// Uncompressed size of block `block_idx` (256 KiB for all blocks except possibly the last).
    pub fn block_uncompressed_size(&self, block_idx: usize) -> usize {
        let gran = self.block_granularity as u64;
        let start = (block_idx as u64) * gran;
        let rem = self.uncompressed_size.saturating_sub(start);
        rem.min(gran) as usize
    }

    /// Precompute file offsets for each compressed block.
    pub fn block_file_offsets(&self) -> Vec<u64> {
        let mut offsets = Vec::with_capacity(self.block_sizes.len());
        let mut cur = self.payload_start;
        for &sz in &self.block_sizes {
            offsets.push(cur);
            cur += sz as u64;
        }
        offsets
    }
}

/// Decompress an entire `.bundle.bin` byte slice into its uncompressed payload.
pub fn decompress_bundle_slice(data: &[u8]) -> Result<Vec<u8>> {
    let header = BundleHeader::parse_from_slice(data)?;
    let mut out = vec![0u8; header.uncompressed_size as usize];
    let mut extractor = oozextract::Extractor::new();

    let mut comp_pos = header.payload_start as usize;
    let mut out_pos = 0usize;

    for (block_idx, &comp_size) in header.block_sizes.iter().enumerate() {
        let comp_end = comp_pos + comp_size as usize;
        if comp_end > data.len() {
            bail!(
                "Block {block_idx} exceeds bundle slice bounds ({comp_end} > {})",
                data.len()
            );
        }
        let uncomp_size = header.block_uncompressed_size(block_idx);
        let comp_slice = &data[comp_pos..comp_end];
        let dst = &mut out[out_pos..out_pos + uncomp_size];

        decompress_block(&mut extractor, comp_slice, dst, block_idx)?;

        comp_pos = comp_end;
        out_pos += uncomp_size;
    }

    Ok(out)
}

/// Decompress an entire `.bundle.bin` from a read-only `File`.
pub fn decompress_bundle_file(file: &mut File) -> Result<Vec<u8>> {
    let mut raw = Vec::new();
    file.seek(SeekFrom::Start(0))?;
    file.read_to_end(&mut raw)?;
    decompress_bundle_slice(&raw)
}

/// A requested byte range `(offset, size)` inside an uncompressed bundle.
#[derive(Debug, Clone, Copy)]
pub struct SliceRequest {
    pub offset: u32,
    pub size: u32,
}

/// Read and decompress *only* the Oodle blocks needed to satisfy a batch of file ranges
/// from a single `.bundle.bin`, decompressing each required block at most once!
pub fn read_bundle_slices(
    file: &mut File,
    requests: &[SliceRequest],
) -> Result<Vec<Vec<u8>>> {
    if requests.is_empty() {
        return Ok(Vec::new());
    }

    let header = BundleHeader::parse_from_file(file)?;
    let gran = header.block_granularity as usize;
    if gran == 0 {
        bail!("Bundle has zero block granularity");
    }

    // Determine the exact sorted set of unique block indices needed.
    let mut needed_blocks: BTreeMap<usize, Vec<u8>> = BTreeMap::new();
    for req in requests {
        if req.size == 0 {
            continue;
        }
        let start = req.offset as usize;
        let end = start + req.size as usize;
        if end as u64 > header.uncompressed_size {
            bail!(
                "Requested range {}..{} exceeds bundle uncompressed size {}",
                start,
                end,
                header.uncompressed_size
            );
        }
        let first_block = start / gran;
        let last_block = (end - 1) / gran;
        for b in first_block..=last_block {
            needed_blocks.entry(b).or_default();
        }
    }

    // Read and decompress each required block sequentially by file offset.
    let block_offsets = header.block_file_offsets();
    let mut extractor = oozextract::Extractor::new();
    let mut comp_buf = Vec::new();

    for (&block_idx, decoded) in needed_blocks.iter_mut() {
        let comp_size = header.block_sizes[block_idx] as usize;
        let uncomp_size = header.block_uncompressed_size(block_idx);

        file.seek(SeekFrom::Start(block_offsets[block_idx]))?;
        comp_buf.resize(comp_size, 0);
        file.read_exact(&mut comp_buf).with_context(|| {
            format!("Failed reading compressed block {block_idx} ({comp_size} bytes)")
        })?;

        decoded.resize(uncomp_size, 0);
        decompress_block(&mut extractor, &comp_buf, decoded, block_idx)?;
    }

    // Stitch each requested range out of the decompressed blocks.
    let mut results = Vec::with_capacity(requests.len());
    for req in requests {
        if req.size == 0 {
            results.push(Vec::new());
            continue;
        }
        let start = req.offset as usize;
        let end = start + req.size as usize;
        let mut out = Vec::with_capacity(req.size as usize);

        let mut cur = start;
        while cur < end {
            let b_idx = cur / gran;
            let in_block_start = cur % gran;
            let block = &needed_blocks[&b_idx];
            let take = (end - cur).min(block.len() - in_block_start);
            out.extend_from_slice(&block[in_block_start..in_block_start + take]);
            cur += take;
        }
        results.push(out);
    }

    Ok(results)
}

fn decompress_block(
    extractor: &mut oozextract::Extractor,
    comp: &[u8],
    dst: &mut [u8],
    block_idx: usize,
) -> Result<()> {
    match extractor.read_from_slice(comp, dst) {
        Ok(written) => {
            if written != dst.len() {
                bail!(
                    "Oodle block {block_idx} size mismatch: expected {}, got {written}",
                    dst.len()
                );
            }
            Ok(())
        }
        Err(err) => {
            // Some PoE bundles store an incompressible block verbatim when comp.len() == dst.len().
            if comp.len() == dst.len() {
                dst.copy_from_slice(comp);
                Ok(())
            } else {
                bail!(
                    "Failed to decompress Oodle block {block_idx} (comp={} -> uncomp={}): {err:?}",
                    comp.len(),
                    dst.len()
                );
            }
        }
    }
}

#[inline]
fn read_u32(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

#[inline]
fn read_u64(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}
