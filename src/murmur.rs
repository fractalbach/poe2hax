/// 64-bit MurmurHash64A (used by Path of Exile 1 & 2 `Bundles2/_.index.bin` since 3.21.2).
///
/// Seed used by GGG is `0x1337b33f` on lowercased virtual paths.
pub const POE_MURMUR_SEED: u64 = 0x1337_b33f;

pub fn murmurhash64a(data: &[u8], seed: u64) -> u64 {
    const M: u64 = 0xc6a4_a793_5bd1_e995;
    const R: u32 = 47;

    let len = data.len();
    let mut h: u64 = seed ^ ((len as u64).wrapping_mul(M));

    let chunks = data.chunks_exact(8);
    let remainder = chunks.remainder();

    for chunk in chunks {
        let mut k = u64::from_le_bytes(chunk.try_into().unwrap());
        k = k.wrapping_mul(M);
        k ^= k >> R;
        k = k.wrapping_mul(M);

        h ^= k;
        h = h.wrapping_mul(M);
    }

    if !remainder.is_empty() {
        let mut tail: u64 = 0;
        for (i, &b) in remainder.iter().enumerate() {
            tail |= (b as u64) << (i * 8);
        }
        h ^= tail;
        h = h.wrapping_mul(M);
    }

    h ^= h >> R;
    h = h.wrapping_mul(M);
    h ^= h >> R;

    h
}

pub fn hash_poe_path(path: &str) -> u64 {
    let lower = path.to_ascii_lowercase();
    murmurhash64a(lower.as_bytes(), POE_MURMUR_SEED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn murmurhash64a_is_deterministic_and_case_insensitive() {
        assert_eq!(
            hash_poe_path("Data/BaseItemTypes.datc64"),
            hash_poe_path("data/baseitemtypes.datc64")
        );
        assert_ne!(hash_poe_path("data/a"), hash_poe_path("data/b"));
    }
}
