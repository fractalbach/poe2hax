use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// Strictly read-only handle to a Path of Exile 2 installation directory.
///
/// Every file access goes through `File::open` (OS `GENERIC_READ` / `FILE_SHARE_READ`),
/// making it impossible for this type to create, modify, rename, or delete any file
/// inside the Steam game installation.
#[derive(Debug, Clone)]
pub struct ReadOnlyBundleStore {
    game_dir: PathBuf,
    bundles_dir: PathBuf,
}

impl ReadOnlyBundleStore {
    pub fn open(game_dir: impl AsRef<Path>) -> Result<Self> {
        let game_dir = std::fs::canonicalize(game_dir.as_ref()).with_context(|| {
            format!(
                "Could not locate game directory: {}",
                game_dir.as_ref().display()
            )
        })?;

        let bundles_dir = game_dir.join("Bundles2");
        if !bundles_dir.is_dir() {
            bail!(
                "Expected a 'Bundles2' directory inside {} (Steam PoE2 layout)",
                game_dir.display()
            );
        }

        let index_path = bundles_dir.join("_.index.bin");
        if !index_path.is_file() {
            bail!(
                "Missing master index file: {}",
                index_path.display()
            );
        }

        Ok(Self {
            game_dir,
            bundles_dir,
        })
    }

    pub fn game_dir(&self) -> &Path {
        &self.game_dir
    }

    #[allow(dead_code)]
    pub fn bundles_dir(&self) -> &Path {
        &self.bundles_dir
    }

    pub fn index_path(&self) -> PathBuf {
        self.bundles_dir.join("_.index.bin")
    }

    /// Open `_.index.bin` strictly read-only.
    pub fn open_index_readonly(&self) -> Result<File> {
        let p = self.index_path();
        File::open(&p).with_context(|| format!("Failed to open {} read-only", p.display()))
    }

    /// Resolve a bundle name from `_.index.bin` (e.g. `Art/Textures/...` -> `Bundles2/Art/Textures/....bundle.bin`)
    /// and open it strictly read-only, rejecting any path traversal attempts.
    pub fn open_bundle_readonly(&self, bundle_name: &str) -> Result<File> {
        let path = self.resolve_bundle_path(bundle_name)?;
        File::open(&path).with_context(|| format!("Failed to open bundle read-only: {}", path.display()))
    }

    pub fn resolve_bundle_path(&self, bundle_name: &str) -> Result<PathBuf> {
        let rel = sanitize_relative_path(bundle_name)?;
        let mut path = self.bundles_dir.join(rel);
        let needs_ext = path
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| !s.ends_with(".bundle.bin"))
            .unwrap_or(true);
        if needs_ext {
            let mut os = path.into_os_string();
            os.push(".bundle.bin");
            path = PathBuf::from(os);
        }
        Ok(path)
    }

    /// Compute SHA-256 hex digest of `Bundles2/_.index.bin` (read-only).
    pub fn index_sha256(&self) -> Result<String> {
        sha256_file(&self.index_path())
    }
}

/// Ensure that `output_dir` does NOT overlap with `game_dir` (neither equal, inside, nor a parent).
pub fn ensure_safe_output_dir(game_dir: &Path, output_dir: &Path) -> Result<PathBuf> {
    let canon_game = normalize_path_best_effort(game_dir)?;
    let canon_out = normalize_path_best_effort(output_dir)?;

    if canon_out == canon_game {
        bail!(
            "Safety guard: output directory ({}) must not be the game directory ({})",
            canon_out.display(),
            canon_game.display()
        );
    }
    if canon_out.starts_with(&canon_game) {
        bail!(
            "Safety guard: output directory ({}) must not be inside the game directory ({})",
            canon_out.display(),
            canon_game.display()
        );
    }
    if canon_game.starts_with(&canon_out) {
        bail!(
            "Safety guard: output directory ({}) must not be a parent of the game directory ({})",
            canon_out.display(),
            canon_game.display()
        );
    }

    Ok(canon_out)
}

/// Sanitize a virtual path from `_.index.bin` so it can never escape a target root directory.
pub fn sanitize_relative_path(virtual_path: &str) -> Result<PathBuf> {
    let mut clean = PathBuf::new();
    for segment in virtual_path.split(['/', '\\']) {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." || segment.contains(':') {
            bail!("Unsafe path component in virtual path: {virtual_path:?}");
        }
        clean.push(segment);
    }
    if clean.as_os_str().is_empty() {
        bail!("Empty virtual path");
    }
    Ok(clean)
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

fn normalize_path_best_effort(path: &Path) -> Result<PathBuf> {
    if path.exists() {
        return std::fs::canonicalize(path)
            .with_context(|| format!("Failed to canonicalize {}", path.display()));
    }

    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };

    // Walk up until we find an existing ancestor to canonicalize (handles symlinks / \\?\ prefix on Windows)
    let mut tail = Vec::new();
    let mut cur = abs.as_path();
    while !cur.exists() {
        match cur.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                cur = cur.parent().context("Path has no existing ancestor")?;
            }
            None => break,
        }
    }

    let mut base = if cur.exists() {
        std::fs::canonicalize(cur)?
    } else {
        cur.to_path_buf()
    };

    for part in tail.into_iter().rev() {
        base.push(part);
    }

    // Collapse any `.` or `..` lexically
    let mut out = PathBuf::new();
    for comp in base.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_overlapping_output_paths() {
        let base = std::env::temp_dir().join("poe2_unpack_safety_test");
        let game = base.join("steam_game");
        let _ = std::fs::create_dir_all(&game);

        // Equal
        assert!(ensure_safe_output_dir(&game, &game).is_err());
        // Child inside game dir
        assert!(ensure_safe_output_dir(&game, &game.join("extracted")).is_err());
        // Parent of game dir
        assert!(ensure_safe_output_dir(&game, &base).is_err());
        // Sibling outside game dir -> allowed
        assert!(ensure_safe_output_dir(&game, &base.join("extracted_safe")).is_ok());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_path_traversal_in_virtual_paths() {
        assert!(sanitize_relative_path("../evil.txt").is_err());
        assert!(sanitize_relative_path("data/../../evil.txt").is_err());
        assert!(sanitize_relative_path("C:/Windows/System32").is_err());
        assert_eq!(
            sanitize_relative_path("data/baseitemtypes.datc64").unwrap(),
            PathBuf::from("data").join("baseitemtypes.datc64")
        );
    }
}
