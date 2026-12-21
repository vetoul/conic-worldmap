# conic-worldmap

A lightweight Minecraft world map rendering library written in Rust. It reads a world save, decodes
its region/chunk data, resolves terrain and biome colors, and produces a raw RGBA bitmap — one block
per pixel.

```
Minecraft world save
    ↓
region/chunk data
    ↓
terrain and biome analysis
    ↓
RGBA bitmap
```

conic-worldmap is the map preview backend for the Conic Launcher. It is read-only and intentionally
narrow in scope:

- it is **not** a Minecraft editor,
- it **never modifies** world data,
- it **provides no UI**.

The renderer logic is a port of MCA Selector's `ChunkRenderer_21w43a` and its post-processing
`TileImage.shade` pass, and its color mapping data is taken from MCA Selector.

## Features

- **MCA region reading** — `r.*.*.mca` files in both world layouts: the legacy `<world>/region` and
  the 1.21.6+ `<world>/dimensions/<ns>/<name>/region` layout.
- **Chunk NBT parsing** — the Java section formats from 1.9 through 26.4, detected structurally
  rather than by `DataVersion`, with gzip, zlib, uncompressed and LZ4 region compression. Palette
  entries are decoded by shape, so every encoding shares one code path.
- **Biome-based coloring** — per-version color tables (block state colors and
  grass/foliage/water/dry-foliage biome tints) with vanilla `(base * tint) >> 8` tinting. State
  colors use semantic keys (`facing=north,part=foot`), so properties that do not affect the texture
  (e.g. `occupied` on beds) no longer block a match.
- **Top-down terrain rendering** — per-column surface scan with water-surface blending, slope
  shading and altitude shading (toggleable).
- **RGBA output** — raw RGBA bytes, 1 block = 1 pixel.
- **Dimension support** — open a specific dimension and enumerate the dimensions available in a
  world.
- **Chunk caching** — an in-memory LRU cache over parsed chunks (capacity 320 regions) to keep
  repeated renders cheap.
- **Version detection** — the color table is selected automatically from the world's DataVersion (<
  1451 pre-flattening CSV, 1451–2833 legacy JSON, 2834+ modern JSON). All mappings are compiled into
  one version timeline (interned definitions, ~35 KB embedded); a world newer than the newest
  timeline entry falls back to it.
- **Unknown-block reporting** — `RenderResult::unknown_blocks` lists block names the active color
  table cannot resolve (they render white), so callers can warn instead of silently showing a white
  map.
- **Per-column world data** — besides pixels, ask for what is under them:
  `WorldMap::column(x, z)` answers one position, `RenderOptions::columns` fills
  `RenderResult::columns` for a whole rectangle. Each column reports its surface/floor height, its
  height map value (transparent blocks included), water depth, biome and surface block state.

## Usage

Add the dependency:

```toml
[dependencies]
conic-worldmap = "0.3"
```

Open a world, request a rectangle around the spawn point, and read the RGBA bytes:

```rust
use conic_worldmap::{RenderOptions, RenderRequest, WorldMap};

// The overworld; `open_dimension` accepts e.g. "minecraft:the_nether".
let mut world = WorldMap::open_dimension("saves/MyWorld", "minecraft:overworld")
    .expect("failed to open world");

let level = world.level();
println!(
    "{} (data version {}) spawn ({}, {})",
    level.level_name.as_deref().unwrap_or("(unnamed)"),
    level.data_version,
    level.spawn_x,
    level.spawn_z,
);

let (sx, sz) = world.spawn();
let result = world
    .render(&RenderRequest::new(sx, sz, 1024, 1024), &RenderOptions::default())
    .expect("render failed");

// result.pixels: RGBA, 1024 * 1024 * 4 bytes, 1 block = 1 pixel.
```

Get the data behind a pixel, either for one position or for a whole render:

```rust
use conic_worldmap::{RenderOptions, RenderRequest, WorldMap};

let world = WorldMap::open("saves/MyWorld").expect("failed to open world");

// One position (a hover tooltip, a route start, ...): no bitmap is rendered.
if let Some(column) = world.column(0, 0) {
    println!(
        "surface y {:?}, floor y {:?}, water depth {}, biome {:?}, block {:?}",
        column.surface_y, column.floor_y, column.water_depth, column.biome, column.block
    );
}

// The same data for every pixel of a render.
let result = world
    .render(
        &RenderRequest::new(0, 0, 512, 512),
        &RenderOptions {
            columns: true,
            ..Default::default()
        },
    )
    .expect("render failed");
let columns = result.columns.as_ref().expect("columns were requested");
for column in columns.columns() {
    let _ = (column.x, column.z, column.top_y, column.water);
}
```

Key API:

- `WorldMap::open(world_dir)` / `WorldMap::open_dimension(world_dir, dimension)`
- `WorldMap::available_dimensions()` — namespaced ids of renderable dimensions
- `WorldMap::spawn()` — world spawn as `(x, z)`
- `WorldMap::render(&RenderRequest, &RenderOptions) -> RenderResult`
- `WorldMap::color_mapping_version()` — Minecraft version label of the color mapping selected for
  the world (e.g. `"26.3"`)
- `WorldMap::color_table()` — the active `ColorTable` (e.g.
  `color_table.is_known("minecraft:stone")`)
- `RenderRequest::new(center_x, center_z, width, height)`
- `RenderOptions { water, shading, altitude_shading, columns }` (`water`, `shading` and
  `altitude_shading` default to `true`, `columns` to `false`)
- `RenderResult::columns: Option<ColumnData>` — per-column data, present when `RenderOptions::columns`
  is set
- `WorldMap::column(x, z) -> Option<ColumnInfo>` — the same data for a single position, without
  rendering (`None` = no chunk there)
- `ColumnData::{width, height, origin_x, origin_z, column, columns, biomes, blocks}` — grid access
  by world coordinates, iteration, and the distinct biomes/surface blocks of the rectangle
- `Column` / `ColumnInfo` fields: `top_y`, `surface_y`, `floor_y`, `water_depth`, `water`, `biome`,
  `legacy_biome`, `block`, `legacy_block`

`WorldMap::render` takes `&self`: the internal chunk cache is synchronized, so several renders (e.g.
map tiles) can run concurrently on one world.

## Output Format

- **1 block = 1 pixel.** A render is a fixed-size rectangle centered on `(center_x, center_z)`; the
  top-left pixel corresponds to `(center_x - width / 2, center_z - height / 2)`.
- `RenderResult.pixels` is **raw RGBA bytes** in row-major order (`width * height * 4`). Empty air
  renders as `(0, 0, 0, 0)` (transparent); rendered terrain is fully opaque.
- `RenderResult.unknown_blocks` is the sorted, deduplicated list of block names in the rendered area
  that the active color table does not know. They render white; an empty name is reported as
  `<unparsed palette entry>` and means the chunk used a palette encoding this build does not
  understand.
- The library returns pixel data only. Encode it as PNG/WebP yourself (see the `render` example,
  which uses the `image` crate), and implement zoom/pan in the caller by issuing new render
  requests. The library does not downsample, so rendering an entire large world is a large buffer.

### Column data

`RenderResult::columns` and `WorldMap::column` describe one block column each, in world block
coordinates:

- `top_y` — highest y holding any non-air block, **transparent blocks included** (glass, leaves,
  water): the height map value. `None` for a column that is all air.
- `surface_y` — y of the block whose color the map shows. On a lake that is the water surface, on dry
  land the block itself. `None` when the column renders as empty air.
- `floor_y` — y of the terrain top under any water; equal to `surface_y` on dry land.
- `water_depth` — water blocks between the surface and the floor (`0` on dry land).
- `water` — whether the surface is water (a water block, or a waterlogged block whose water fills
  the block itself, in which case `water_depth` stays `0`).
- `biome` — namespaced biome id at the surface (1.18+ worlds); `legacy_biome` — numeric biome id
  (1.9-1.17 worlds, which store ids instead of names).
- `block` — surface block state, e.g. `minecraft:oak_stairs[facing=north]` (1.13+ worlds);
  `legacy_block` — `(block_id << 4) | data` (1.9-1.12 worlds, which store numeric ids).

`ColumnData` is row-major and 1:1 with the pixels of the same render; `ColumnData::column(x, z)`
accepts world coordinates. Biome names and block states are interned into per-render palettes, so a
column costs 24 bytes (24 MB for a 1024x1024 render), which is why the data is opt-in.

## Command-line Examples

The `examples/` directory ships five runnable tools:

- **`render`** — render one rectangle of one world to a PNG:
  ```
  cargo run --release --example render -- [world_dir] [dimension] [png_path]
  ```
- **`previews`** — batch preview generator. Renders a PNG for every world save under a directory
  into an output folder. It reuses the library render pipeline but picks the view per world: it
  starts at the spawn, and if the spawn area is sparse it scans the region files for the densest
  1024-block cluster (deterministic windowed chunk-density scoring, evaluated over the top
  candidates) and re-centers there. Near-empty skyblock/void worlds get a small 64×64 island-focus
  view instead.
  ```
  cargo run --release --example previews -- [worlds_root] [out_dir]
  ```
- **`diagnose`** — print a world's chunk formats, sections and non-empty block counts for sparse
  worlds (skyblock/void) to confirm what actually exists.
- **`probe`** — render a rectangle and print pixel statistics (opacity, vegetation/water/blue sky
  ratios, top colors) for validating a render.
- **`columns`** — print the per-column data of a rectangle (surface height range, water columns,
  biome and surface-block shares) plus one `WorldMap::column` query for the center position:
  ```
  cargo run --release --example columns -- [world_dir] [center_x] [center_z] [size]
  ```

## Architecture

The crate is split into small, single-purpose modules:

- **`nbt`** — a minimal, lossless NBT reader (big-endian) that turns raw bytes into owned `Nbt`
  values. Only what world data needs.
- **`region`** — MCA region container reading: header parsing, chunk offsets, payload decompression
  (gzip, zlib, raw, LZ4 block streams).
- **`chunk`** — the parsed chunk model (`Chunk`/`Section`) and the bit-packed palette-index decode
  for blocks and biomes, covering every section format from 1.9 through 26.4. Palette entries are
  decoded by shape with key aliases, so their encodings share one path.
- **`level`** — `level.dat` parsing into `LevelInfo` (DataVersion, spawn, name, game type, version).
- **`color`** — the dependency-free color model: `ColorTable` resolves a block name + properties
  into a `BlockDef` (base color + `TintKind`) and a biome into tint colors. State matching is
  semantic (sorted property sets), and the model imports no serialization or file-system code.
- **`mapping`** — adapters that produce the model: `json` (MCA Selector color JSON, also backing the
  public `ColorTable::load*` constructors), `csv` (1.9–1.12 block/biome CSVs), and `embedded`
  (version selection and materialization of the compiled mapping blob).
- **`column`** — the top-down column scan shared by everything that needs to know what a column
  contains: which block colors it, the surface/floor/height-map heights, water depth and the biome.
  It is the only place that decides those, so the renderer and the column API cannot disagree.
- **`render`** — the renderer: iterates chunks, asks `column::scan` for each block column, writes the
  colors, collects the optional per-column data, and runs the shade pass (water blend +
  slope/altitude shading).
- **`cache`** — an LRU cache over parsed chunks, keyed by region and indexed by chunk position, so
  panning renders reuse already-decoded chunks. Cached section colors carry the mapping's identity,
  so a cache shared across mapping tables cannot return stale colors.

Color mapping data lives in `data/mapping/` and is compiled into `src/mapping/mapping.bin.zlib`:

- `versions/1.13.json` … `versions/26.4.json` — canonical per-version deltas, reviewable as diffs
  (the previous per-version JSONs, ~1.3 MB, are no longer embedded),
- `color_properties.json` — transparent/water/foliage lists,
- `pre_flattening/colors.csv`, `pre_flattening/biome_colors.csv` — 1.9–1.12.

The compiled blob interns definitions and stores each block/biome as a version timeline (~33 KB
compressed). Regenerate with:

```sh
cargo run -p mapping-gen -- --check --data data/mapping --blob src/mapping/mapping.bin.zlib
```

See [`data/mapping/README.md`](data/mapping/README.md) and
[`docs/mapping-data.md`](docs/mapping-data.md).

## Supported Versions

- **Chunk parsing:** Minecraft 1.9 through 26.4, detected structurally rather than by `DataVersion`.
- **Color mappings:** selected by `DataVersion` from a compiled version timeline; a world newer than
  its newest entry uses that entry.
- **World layouts:** legacy `<world>/region` and 1.21.6+
  `<world>/dimensions/<namespace>/<name>/region`.
- **Dimensions:** any dimension with a region directory. Legacy worlds only have an overworld;
  opening any other dimension on a legacy world fails.
- **Version gate:** `supports_data_version` / `MIN_DATA_VERSION` / `MAX_DATA_VERSION` expose the
  `DataVersion` window this build was checked against, for callers that would rather show
  "unsupported" than risk a wrong map for a world saved by a version this build has never seen.

See [`docs/version-support.md`](docs/version-support.md) for how chunk encodings, world layouts and
color mappings are decoupled, the checklist for adding a new Minecraft version, and
[`docs/mapping-data.md`](docs/mapping-data.md) for the mapping model and the draft external-palette
(mod/resource-pack) contract.

## Preview

A 1024×1024 render of a test world, produced by conic-worldmap:

![conic-worldmap render](map.png)

## Limitations

- **1 block = 1 pixel.** There is no scaling/downsampling in the renderer.
- **Read-only.** conic-worldmap never writes to or modifies the world save.
- **Versions before 1.9 are unsupported.**
- **Biome tinting in pre-1.18 worlds is approximate**: biomes are sampled at the surface height, so
  tint edges can differ slightly from the game.
- **Renders per request, synchronously.** Large rectangles are slow on big worlds; the in-memory LRU
  cache only helps repeated/smaller renders.
- **No entity, light, cave, slime-chunk or structure rendering.**
- **Blocks absent from the color table render white** (modern) or **black** (pre-flattening), e.g.
  blocks added after the embedded table for the world's version. They are listed in
  `RenderResult::unknown_blocks`; render a world from an unknown/newer version and check that list
  before trusting the preview.
- **Compact block palettes** use registry defaults for the state-dependent colors in 26.3
  and 26.4. Modded states and resource pack overrides can differ from the built-in colors.
- **Water handling is a top-down approximation** (waterlogged blocks, depth blending and surface
  shading as in MCA Selector's `shade` pass), not a faithful volumetric water model.
- **Column data is surface-only.** It describes the block column that the map draws, not the blocks
  in between: caves, ores, trees under the surface block and other interior blocks are not reported.
- **Older worlds report ids, not names.** 1.9-1.12 worlds only yield `legacy_block`
  (`(block_id << 4) | data`) and 1.9-1.17 worlds only yield `legacy_biome` (a numeric biome id); the
  save stores no names for them, and the crate embeds no id-to-name table.
- **No UI, no map stitching/export of huge areas**, and no incremental world updates.

## Future Work

These are planned directions, not implemented features:

- Additional rendering styles (e.g. caves, height maps, biome-only maps) built on the same
  per-column data.
- Versions before 1.9.
- WASM integration so maps can render in a browser.
- An interactive, pannable world viewer built on this crate.

## Thanks

Special thanks to the [MCA Selector](https://github.com/Querz/mcaselector) project.

The map rendering logic and world data processing approach of this project were inspired by MCA
Selector. Its excellent implementation provided valuable references for understanding Minecraft
region data, chunk parsing, biome handling, and terrain visualization.

This project is an independent Rust implementation focused on providing a lightweight map preview
library for Conic Launcher. It does not contain code copied from MCA Selector.

