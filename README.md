# `poe2-unpack`

Read-only Path of Exile 2 (`Bundles2/`) asset surveyor, text-first parallel extractor, pure-Rust `.dds` -> `.png` converter, and schema-verified `.datc64` decoder.

## Safety Guarantees (Steam Integrity & Account Safety)

* **Offline & static only:** Never runs Path of Exile 2, never calls Steam APIs, never accesses your GGG account, and never reads process memory.
* **Read-only kernel handles:** Every read inside `--game-dir` goes through `ReadOnlyBundleStore` (`std::fs::File::open` only — Windows `GENERIC_READ`).
* **Path overlap guard:** Refuses to run if `--output` equals, is inside, or is a parent of `--game-dir`.
* **Optional SHA-256 verification:** Pass `--verify-index-hash` to `extract` to verify `Bundles2/_.index.bin` has the exact same SHA-256 before and after extraction.

## Quick Start

Build the optimized binary:

```powershell
cargo build --release
```

### 1. Survey & inspect the bundle index (zero disk writes)

```powershell
# High-level asset category overview + automatic subfolder breakdown for large directories
.\target\release\poe2-unpack.exe survey

# Exact file counts and uncompressed sizes by top-level directory & extension
.\target\release\poe2-unpack.exe stats --hash-index

# Sample every extension in memory to classify UTF-8 / UTF-16LE / datc64 / binary
.\target\release\poe2-unpack.exe probe

# Search virtual paths without extracting
.\target\release\poe2-unpack.exe list "art/particles/**/*.dds" --limit 30
```

### 2. Extract assets (presets, globs, or path lists)

Available `--preset` values:
* `core` — Core gameplay text (`.ot`, `.it`, `.csd`, `.txt`, `.ui`, `.hlsl`, etc.) + English `.datc64` (~210 MB normalized)
* `text` — All 47 empirically probed text extensions including `.mat`, `.pet`, `.fxgraph`, `.ao`, `.arm` (~2.8 GB normalized)
* `data` — English `.datc64` database tables (~140 MB; pass `--all-langs` for all locales)
* `icons` — 2D item & skill icons (`art/2ditems/**/*.dds` + `art/2dart/skillicons/**/*.dds`)
* `ui` — UI artwork, passive tree & class illustrations
* `vfx` — VFX particle textures (`art/particles/**/*.dds`)
* `audio` — Playable `.ogg` dialogue & `.wav` haptics (~2.16 GB)
* `fonts` — Standard TrueType `.ttf` fonts (~71 MB)
* `all` — Everything in `Bundles2/` (~262 GB — use `--dry-run` first!)

```powershell
# Preview size before writing anything
.\target\release\poe2-unpack.exe extract --preset icons --dry-run

# Extract all text assets normalized to UTF-8
.\target\release\poe2-unpack.exe extract --preset text --normalize-utf8 --skip-existing --verify-index-hash

# Stream .dds textures straight from Bundles2/ into ready-to-view .png images
.\target\release\poe2-unpack.exe extract --preset vfx --convert-dds --limit 25 --output extracted/vfx_pngs
.\target\release\poe2-unpack.exe extract --glob "art/2ditems/flasks/*.dds" --convert-dds

# Pull exact asset paths discovered inside the extracted text files
.\target\release\poe2-unpack.exe extract --from-list my_paths.txt --convert-dds

# Convert already-extracted .dds files to .png (handles raw DDS, DX10/BC1-BC7, and Brotli-wrapped DDS)
.\target\release\poe2-unpack.exe convert-dds extracted/samples

# Convert extracted 3D meshes (.smd v1-v3, .fmt v4-v9 / DOLm) into standard .glb (glTF 2.0) and/or .obj
.\target\release\poe2-unpack.exe convert-mesh extracted/art --output extracted/converted_meshes --format glb
.\target\release\poe2-unpack.exe convert-mesh extracted/art/models/effects --output extracted/converted_meshes_obj --format obj
```

### 3. Verify & decode `.datc64` tables (JSON + SQLite)

```powershell
# Download/refresh the authoritative poe-tool-dev/dat-schema JSON (writes schemas/schema.meta.json)
.\target\release\poe2-unpack.exe fetch-schema

# Mathematically verify row widths + string/array pointers against your local PoE2 install
.\target\release\poe2-unpack.exe verify-schema

# Decode all verified PoE2 tables into extracted/decoded_dat/json/*.json AND extracted/decoded_dat/poe2.sqlite
.\target\release\poe2-unpack.exe decode-dat --format both
```
