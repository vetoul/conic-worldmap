//! End-to-end tests for per-column data: the single-position query
//! (`WorldMap::column`) and the column grid a render can return
//! (`RenderOptions::columns`).
//!
//! A tiny 1.18+ world is synthesized on disk (one chunk: a water pool next to
//! dry land), so no external fixtures are needed.

use std::io::Write;
use std::path::{Path, PathBuf};

use conic_worldmap::{RenderOptions, RenderRequest, WorldMap};

const TAG_INT: u8 = 3;
const TAG_STRING: u8 = 8;
const TAG_LIST: u8 = 9;
const TAG_COMPOUND: u8 = 10;
const TAG_LONG_ARRAY: u8 = 12;

/// Water level of the fixture pool: blocks y = 1..=3 over a stone floor.
const WATER_TOP: i32 = 3;

// --- minimal NBT writer ---------------------------------------------------

fn nbt_string(value: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + value.len());
    out.extend_from_slice(&(value.len() as u16).to_be_bytes());
    out.extend_from_slice(value.as_bytes());
    out
}

/// A named tag: `tag_id`, name, payload.
fn tag(tag_id: u8, name: &str, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![tag_id];
    out.extend_from_slice(&nbt_string(name));
    out.extend_from_slice(payload);
    out
}

/// Compound payload (named tags, terminated by `TAG_End`).
fn compound(fields: &[Vec<u8>]) -> Vec<u8> {
    let mut out: Vec<u8> = fields.concat();
    out.push(0);
    out
}

fn int_payload(value: i32) -> Vec<u8> {
    value.to_be_bytes().to_vec()
}

fn string_payload(value: &str) -> Vec<u8> {
    nbt_string(value)
}

/// List payload (element type, then bare element payloads).
fn list_payload(element: u8, items: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![element];
    out.extend_from_slice(&(items.len() as i32).to_be_bytes());
    for item in items {
        out.extend_from_slice(item);
    }
    out
}

fn long_array_payload(values: &[i64]) -> Vec<u8> {
    let mut out = (values.len() as i32).to_be_bytes().to_vec();
    for value in values {
        out.extend_from_slice(&value.to_be_bytes());
    }
    out
}

fn root(fields: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![TAG_COMPOUND];
    out.extend_from_slice(&nbt_string(""));
    out.extend_from_slice(&compound(fields));
    out
}

// --- synthetic world save -------------------------------------------------

fn block(name: &str) -> Vec<u8> {
    compound(&[tag(TAG_STRING, "Name", &string_payload(name))])
}

/// A 1.18+ chunk with one section: for `x < 8` a stone floor at y = 0 under
/// water up to y = 3, for `x >= 8` a grass block at y = 0. Everything else is
/// air. The biome palette has a single entry, so no biome data is needed.
fn layered_chunk() -> Vec<u8> {
    let palette = list_payload(
        TAG_COMPOUND,
        &[
            block("minecraft:air"),
            block("minecraft:stone"),
            block("minecraft:water"),
            block("minecraft:grass_block"),
        ],
    );

    // 4096 entries, 4 bits each (minimum width), 16 per long, LSB first.
    let mut data = vec![0i64; 256];
    let mut set = |x: usize, y: usize, z: usize, value: i64| {
        let index = y * 256 + z * 16 + x;
        data[index / 16] |= value << ((index % 16) * 4);
    };
    for z in 0..16 {
        for x in 0..16 {
            if x < 8 {
                set(x, 0, z, 1); // stone floor
                for y in 1..=WATER_TOP as usize {
                    set(x, y, z, 2); // water
                }
            } else {
                set(x, 0, z, 3); // grass_block
            }
        }
    }

    let section = compound(&[
        tag(TAG_INT, "Y", &int_payload(0)),
        tag(
            TAG_COMPOUND,
            "block_states",
            &compound(&[
                tag(TAG_LIST, "palette", &palette),
                tag(TAG_LONG_ARRAY, "data", &long_array_payload(&data)),
            ]),
        ),
        tag(
            TAG_COMPOUND,
            "biomes",
            &compound(&[tag(
                TAG_LIST,
                "palette",
                &list_payload(TAG_STRING, &[string_payload("minecraft:plains")]),
            )]),
        ),
    ]);

    root(&[
        tag(TAG_INT, "xPos", &int_payload(0)),
        tag(TAG_INT, "zPos", &int_payload(0)),
        tag(TAG_INT, "yPos", &int_payload(0)),
        tag(TAG_STRING, "Status", &string_payload("terrain")),
        tag(
            TAG_LIST,
            "sections",
            &list_payload(TAG_COMPOUND, &[section]),
        ),
    ])
}

fn zlib(data: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

/// Writes a one-chunk region file (chunk 0,0).
fn write_region(path: &Path, nbt: &[u8]) {
    let compressed = zlib(nbt);
    let mut entry = Vec::with_capacity(compressed.len() + 5);
    entry.extend_from_slice(&((compressed.len() + 1) as u32).to_be_bytes());
    entry.push(2); // zlib
    entry.extend_from_slice(&compressed);
    entry.resize(entry.len().div_ceil(4096) * 4096, 0);

    let mut file = vec![0u8; 8192];
    let sectors = (entry.len() / 4096) as u8;
    let location = (2u32 << 8) | u32::from(sectors);
    file[0..4].copy_from_slice(&location.to_be_bytes());
    file.extend_from_slice(&entry);
    std::fs::write(path, file).unwrap();
}

fn write_level_dat(path: &Path, data_version: i32) {
    let data = root(&[tag(
        TAG_COMPOUND,
        "Data",
        &compound(&[
            tag(TAG_INT, "DataVersion", &int_payload(data_version)),
            tag(TAG_STRING, "LevelName", &string_payload("columns-fixture")),
            tag(TAG_INT, "SpawnX", &int_payload(8)),
            tag(TAG_INT, "SpawnZ", &int_payload(8)),
        ]),
    )]);
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&data).unwrap();
    std::fs::write(path, encoder.finish().unwrap()).unwrap();
}

/// A temp world directory that removes itself on drop.
struct TempWorld {
    dir: PathBuf,
}

impl TempWorld {
    fn new(name: &str) -> TempWorld {
        let dir =
            std::env::temp_dir().join(format!("conic-worldmap-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("region")).unwrap();
        write_level_dat(&dir.join("level.dat"), 2975); // 1.18.2
        write_region(&dir.join("region").join("r.0.0.mca"), &layered_chunk());
        TempWorld { dir }
    }

    fn open(&self) -> WorldMap {
        WorldMap::open(&self.dir).expect("failed to open synthetic world")
    }
}

impl Drop for TempWorld {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// --- tests ----------------------------------------------------------------

#[test]
fn column_query_reports_water_and_land() {
    let world = TempWorld::new("columns-query");
    let map = world.open();

    let water = map.column(0, 0).expect("chunk exists");
    assert_eq!(water.x, 0);
    assert_eq!(water.z, 0);
    assert_eq!(water.top_y, Some(WATER_TOP));
    assert_eq!(water.surface_y, Some(WATER_TOP), "the water surface");
    assert_eq!(water.floor_y, Some(0), "the stone floor");
    assert_eq!(water.water_depth, WATER_TOP as u16);
    assert!(water.water);
    assert_eq!(water.biome.as_deref(), Some("minecraft:plains"));
    assert_eq!(
        water.block.map(|state| state.name),
        Some("minecraft:water".to_string())
    );

    let land = map.column(8, 0).expect("chunk exists");
    assert_eq!(land.top_y, Some(0));
    assert_eq!(land.surface_y, Some(0));
    assert_eq!(land.floor_y, Some(0));
    assert_eq!(land.water_depth, 0);
    assert!(!land.water);
    assert_eq!(
        land.block.map(|state| state.name),
        Some("minecraft:grass_block".to_string())
    );

    // Blocks outside the only chunk that exists.
    assert!(map.column(0, 16).is_none());
    assert!(map.column(2000, 2000).is_none());
}

#[test]
fn render_reports_the_same_columns_as_the_query() {
    let world = TempWorld::new("columns-render");
    let map = world.open();
    let request = RenderRequest::new(8, 8, 16, 16);
    let result = map
        .render(
            &request,
            &RenderOptions {
                columns: true,
                ..Default::default()
            },
        )
        .unwrap();

    let columns = result.columns.as_ref().expect("columns were requested");
    assert_eq!(columns.width(), result.width);
    assert_eq!(columns.height(), result.height);
    assert_eq!((columns.origin_x(), columns.origin_z()), (0, 0));
    assert_eq!(columns.columns().count(), 16 * 16);
    assert_eq!(columns.biomes(), ["minecraft:plains".to_string()]);
    assert_eq!(
        columns
            .blocks()
            .iter()
            .map(|state| state.name.as_str())
            .collect::<Vec<_>>(),
        ["minecraft:water", "minecraft:grass_block"],
        "the surface blocks of the fixture, in first-seen order"
    );

    // Both entry points must agree on every column of the rectangle.
    for column in columns.columns() {
        let queried = map.column(column.x, column.z).unwrap();
        assert_eq!(
            queried.surface_y, column.surface_y,
            "column ({}, {})",
            column.x, column.z
        );
        assert_eq!(queried.floor_y, column.floor_y);
        assert_eq!(queried.top_y, column.top_y);
        assert_eq!(queried.water_depth, column.water_depth);
        assert_eq!(queried.water, column.water);
        assert_eq!(queried.biome.as_deref(), column.biome);
        assert_eq!(
            queried.block.as_ref().map(|state| &state.name),
            column.block.map(|state| &state.name)
        );
    }

    let pool = columns.column(0, 0).unwrap();
    assert_eq!(pool.water_depth, WATER_TOP as u16);
    let shore = columns.column(8, 0).unwrap();
    assert_eq!(shore.water_depth, 0);
    assert_eq!(shore.top_y, Some(0));

    // Column data is opt-in: the same render without it carries no metadata.
    let plain = map.render(&request, &RenderOptions::default()).unwrap();
    assert!(plain.columns.is_none());
    assert_eq!(
        plain.pixels, result.pixels,
        "columns must not change pixels"
    );
}
