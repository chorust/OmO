# Data Model: Unified Numeric Tile/Chunk Data Sources, Local Tile Proxy & WGSL Map Viewport

**Feature**: `009-unified-tile-source-wgsl-map` | **Date**: 2026-12-16 | **Spec**: [spec.md](spec.md)

All wire structs live in `omo-protocol` (UI-free, DuckDB-free) and serialize deterministically with `serde_json` (`float_roundtrip`, `-0.0` normalized to `0.0`, ordered `Vec`s rather than `HashMap`s). `PROTOCOL_VERSION` remains `1`.

---

## 1. Value Provenance & Decoding (`omo-protocol::data_source`)

### 1.1 `ValueProvenance`

Replaces/extends `omo_protocol::map::ValueProvenance` with a strict total trust order (`NativeNumeric < EncodedNumeric < PaletteDecoded < DisplayOnly`):

| Variant (wire `snake_case`) | Rank | Meaning | Allowed in `ComputeGraph` / `source_export_arrow`? |
| :--- | :---: | :--- | :--- |
| `native_numeric` | 0 | Raw `f32`/`f16` from `duckomo` (OM), `004` ERA5 Parquet snapshots, Zarr/Icechunk, or `InferenceTensor` | Yes |
| `encoded_numeric` | 1 | Formula-encoded raster tiles (`Terrain-RGB`, `Terrarium`, `Float-PNG`) | Yes |
| `palette_decoded` | 2 | Color-mapped scientific tiles inverted via `PaletteLut` (`Nearest` RGB → `f32`/`NaN`) | Yes (flagged in HUD & sidecar) |
| `display_only` | 3 | Visual basemaps (OSM, satellite, vector basemap) | **No** (`FailKind::InvalidArgument`) |

**Propagation rule**: For any multi-input node (`Binary`), `out.provenance = max(lhs.provenance, rhs.provenance)`. Single-input `Mask` preserves input provenance; `Colorize` produces visual RGBA while retaining its scalar input's provenance for HUD/export metadata.

### 1.2 `ValueDecoderSpec`

Canonical tagged enum (`#[serde(tag = "kind", rename_all = "snake_case")]`) compiled identically by `omo-engine::source::decoder::CpuValueDecoder` (Phase 2) and the WGSL shader generator (Phase 3):

```rust
pub enum ScalarDtype { F32, F16 }
pub enum ColorMetric { CieLab, RgbEuclidean }

pub struct PaletteStop {
    pub rgb: [u8; 3],
    pub value: f32,
}

pub enum ValueDecoderSpec {
    IdentityFloat {
        dtype: ScalarDtype,
        scale: f32,            // default 1.0
        offset: f32,           // default 0.0
        no_data: Option<f32>,
    },
    LinearRgb {
        weights: [f32; 3],     // val = offset + r*w[0] + g*w[1] + b*w[2]
        offset: f32,
        no_data_rgb: Option<[u8; 3]>,
    },
    PaletteLut {
        stops: Vec<PaletteStop>, // len >= 2, strictly monotonic value
        metric: ColorMetric,
        max_dist: f32,           // > 0.0; exceeding distance -> NaN
        reject_isolated_px: bool,
    },
    DisplayOnly,
}
```

**Validation invariants**:
- `IdentityFloat`: `scale` and `offset` MUST be finite; `scale != 0.0`.
- `LinearRgb`: all `weights` and `offset` MUST be finite; pixels with `alpha == 0` or matching `no_data_rgb` decode to `NaN`.
- `PaletteLut`: `stops.len() >= 2`; all `value` finite and strictly increasing; `max_dist.is_finite() && max_dist > 0.0`; `alpha == 0` decodes to `NaN`.
- `DecodeStats`: `{ total_px: u64, valid_px: u64, rejected_dist_px: u64, rejected_isolated_px: u64, alpha_zero_px: u64 }` returned by `CpuValueDecoder` and recorded in `source_export_arrow` metadata.

---

## 2. Unified Data Sources & Block References (`omo-protocol::data_source`)

### 2.1 `DataSourceSpec`

```rust
pub enum TileScheme { Xyz, Tms, Wmts }

pub enum DataSourceSpec {
    OmField {
        entry_id: String,
        variable: String,
        run: MapRunSelector,
        valid_time_utc: String,
    },
    SnapshotGrid {
        snapshot_id: String,   // 004 materialized Parquet snapshot
        variable: String,
        slice_selector: serde_json::Value,
    },
    ZarrChunk {
        store_url: String,
        variable: String,
        selector: serde_json::Value,
    },
    InferenceTensor {
        model_id: String,
        run_id: String,
        output_name: String,
    },
    WebTile {
        url_template: String,         // must contain {z}, {x}, {y}
        scheme: TileScheme,
        auth_profile: Option<String>, // profile name only; never plaintext secrets
        min_zoom: u8,
        max_zoom: u8,
        decoder: ValueDecoderSpec,
    },
    LocalPmtiles {
        path: String,
        decoder: ValueDecoderSpec,
    },
}
```

**Derived provenance**:
- `OmField`, `SnapshotGrid`, `ZarrChunk`, `InferenceTensor` → always `ValueProvenance::NativeNumeric`.
- `WebTile`, `LocalPmtiles` → derived from `decoder`: `IdentityFloat` → `NativeNumeric`, `LinearRgb` → `EncodedNumeric`, `PaletteLut` → `PaletteDecoded`, `DisplayOnly` → `DisplayOnly`.

### 2.2 `SourceDescriptor`

Returned by `source_register`:
- `source_id: String` (pattern `[A-Za-z0-9_-]{1,64}`)
- `source_hash: String` (lowercase hex SHA-256 of canonical `DataSourceSpec`, excluding runtime secrets)
- `provenance: ValueProvenance`
- `decoder: ValueDecoderSpec`
- `min_zoom: u8`, `max_zoom: u8`
- `supports_numeric_compute: bool` (`provenance != ValueProvenance::DisplayOnly`)

### 2.3 `GridGeometry`, `BlockPixelFormat`, `BlockTransport`, `NumericBlockRef`

```rust
pub enum GridGeometry {
    O1280Band { row_start: u16, row_end: u16 },
    RegularLonLat { bbox: MapBbox, width: u32, height: u32, lat_ascending: bool },
    WebMercatorTile { coord: TileCoord, width: u32, height: u32 },
}

pub enum BlockPixelFormat {
    R32Float,    // little-endian f32, 4 B/px
    R16Float,    // little-endian IEEE-754 f16, 2 B/px
    Rgba8Unorm,  // straight unpremultiplied RGBA8, 4 B/px
    PngEncoded,  // raw PNG/WebP/JPEG tile bytes (for Phase 2/3 tile passthrough)
}

pub enum BlockTransport {
    ArenaSlice { arena_path: String, offset: u64, byte_len: u64 },
    LocalHttp { path: String, byte_len: u64 },
}

pub struct NumericBlockRef {
    pub block_id: String,
    pub source_id: String,
    pub generation: u64,
    pub provenance: ValueProvenance,
    pub geometry: GridGeometry,
    pub pixel_format: BlockPixelFormat,
    pub decoder: ValueDecoderSpec,
    pub transport: BlockTransport,
    pub content_sha256: String,
}
```

---

## 3. Storage Formats & Lifecycles

### 3.1 Generation-Scoped `BlockArena` (`results/g{gen}/blocks.arena`)

Binary append-only arena file written exclusively by `omo-worker` and mapped read-only (`memmap2::Mmap`) by `omo-app::host`:

| Offset (bytes) | Size | Field | Notes |
| :--- | :---: | :--- | :--- |
| `0` | 4 | `magic` | ASCII `"OMBA"` (`0x4F 0x4D 0x42 0x41`) |
| `4` | 2 | `version` | `1u16` little-endian |
| `6` | 2 | `flags` | Reserved (`0`) |
| `8` | 8 | `block_id_hash` | Truncated SHA-256 prefix of `block_id` (`u64` LE) |
| `16` | 8 | `byte_len` | Payload byte length (`u64` LE) |
| `24` | 40 | `reserved` | Zero-filled; keeps payload start 64-byte aligned |
| `64` | `byte_len` | `payload` | Raw block bytes (`offset` in `ArenaSlice` points here) |
| `64 + byte_len` | `0..63` | `padding` | Zero-padded to next 64-byte boundary |

**Lifecycle**:
- Created lazily on first `block_acquire` in generation `g{gen}`.
- Soft cap default `256 MiB`; when exceeded, worker rotates to `blocks_{seq}.arena` (keeping at most 1 active writable arena per generation, old unreferenced segments removed).
- On worker crash, generation turnover, or app exit, `omo-app::host::supervisor` reaps `results/g{old_gen}/` recursively (`.arena` added to `remove_result_if_owned` allowlist).

### 3.2 Single-File `TileProxy` Cache (`<data_dir>/cache/tile_cache.sqlite`)

SQLite database opened with `PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA busy_timeout = 5000;`:

```sql
CREATE TABLE IF NOT EXISTS tiles (
    source_hash   TEXT    NOT NULL,
    z             INTEGER NOT NULL,
    x             INTEGER NOT NULL,
    y             INTEGER NOT NULL,
    content_type  TEXT    NOT NULL,
    bytes         BLOB    NOT NULL,
    byte_len      INTEGER NOT NULL,
    etag          TEXT,
    expires_at    INTEGER,
    last_used_at  INTEGER NOT NULL,
    PRIMARY KEY (source_hash, z, x, y)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_tiles_lru ON tiles (last_used_at ASC);
```

**Eviction invariant**: After inserting or updating a tile, if `SUM(byte_len) > max_cache_bytes` (default `512 MiB`), delete oldest rows ordered by `last_used_at ASC` until total size `<= 0.85 * max_cache_bytes` inside one transaction.

---

## 4. WGSL Compute Graph (`omo-protocol::compute`)

```rust
pub enum InterpMode { Nearest, Bilinear }
pub enum BinaryOp { Add, Sub, Mul, Div, Hypot, Min, Max }
pub enum CompareOp { Gt, Ge, Lt, Le, Eq, Ne }

pub struct ComputeGraph {
    pub output_node: String,
    pub nodes: Vec<ComputeNode>,
}

pub enum ComputeNode {
    Sample { id: String, source_id: String, interp: InterpMode },
    Binary { id: String, func: BinaryOp, lhs: String, rhs: String },
    Mask { id: String, input: String, condition: CompareOp, threshold: f32 },
    Colorize { id: String, input: String, palette: String, range: [f32; 2] },
}
```

**Static validation (`compute_validate`)**:
1. `nodes` is non-empty, `id`s are unique, graph is acyclic (topologically sortable), and `output_node` exists.
2. Every `Sample.source_id` references a registered source; if `Sample` feeds `Binary` or `Mask`, its source MUST NOT be `DisplayOnly` (`FailKind::InvalidArgument`).
3. `Colorize` produces visual RGBA and MUST NOT be consumed by `Binary` or `Mask`.
4. `PaletteDecoded` sources force `Nearest` RGB sampling prior to LUT inversion even when `Sample.interp == InterpMode::Bilinear` (bilinear applies only to decoded `f32` skipping `NaN`).
5. Output returns `{ valid: true, output_provenance: ValueProvenance, topo_order: Vec<String> }`.

---

## 5. Arrow IPC Export & Composite PNG Sidecar

### 5.1 `source_export_arrow` Output Schema

Standardized Arrow IPC `ResultRef` (generation-scoped, readable via existing `IpcPageReader` and DuckDB `read_parquet`/Arrow views):
- `lon: Float64` (WGS 84 degrees)
- `lat: Float64` (WGS 84 degrees)
- `value: Float32` (nullable; `NaN` / masked pixels stored as `NULL`)
- `provenance: Utf8` (`"native_numeric"` | `"encoded_numeric"` | `"palette_decoded"`)

### 5.2 Export Sidecar (`omo-export-sidecar/4`)

Extends `omo-export-sidecar/3` while preserving top-level `schema` and `/data/sha256` (`export_scan::is_saved` unchanged):
- `schema`: `"omo-export-sidecar/4"` (`is_supported_sidecar_schema` accepts `/1`..`/4`)
- `data`: `{ file, sha256, format: "png", width, height }`
- `sources`: array of `{ source_id, source_hash, spec_kind, provenance, decoder, content_sha256s, decode_stats }` (never includes `auth_profile` secrets)
- `compute_graph`: optional `ComputeGraph`
- `propagated_provenance`: worst-case `ValueProvenance` across all contributing numeric inputs
