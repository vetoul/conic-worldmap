//! End-to-end tests for pre-1.18 chunk formats.
//!
//! A minimal 1.13-style (palette) and a 1.9-style (pre-flattening) world are
//! synthesized on disk: a `level.dat` plus a single-chunk region file. The
//! hand-rolled NBT writer emits the exact big-endian layout `nbt::read`
//! consumes (list: element type byte, then count).

use std::io::Write;
use std::path::Path;

use conic_worldmap::{RenderOptions, RenderRequest, WorldMap};

// --- minimal NBT writer ---------------------------------------------------

fn push_str(buf: &mut Vec<u8>, s: &str) {
    buf.extend_from_slice(&(s.len() as u16).to_be_bytes());
    buf.extend_from_slice(s.as_bytes());
}

fn compound(fields: &[(u8, &str, Vec<u8>)]) -> Vec<u8> {
    let mut buf = Vec::new();
    for (id, name, value) in fields {
        buf.push(*id);
        push_str(&mut buf, name);
        buf.extend_from_slice(value);
    }
    buf.push(0); // TAG_End
    buf
}

/// List payload: element type byte, then u32 length, then elements.
fn list(items: Vec<Vec<u8>>, element_type: u8) -> Vec<u8> {
    let mut buf = vec![element_type];
    buf.extend_from_slice(&(items.len() as u32).to_be_bytes());
    for item in items {
        buf.extend_from_slice(&item);
    }
    buf
}

fn int(v: i32) -> Vec<u8> {
    v.to_be_bytes().to_vec()
}

fn string(s: &str) -> Vec<u8> {
    let mut buf = Vec::new();
    push_str(&mut buf, s);
    buf
}

fn byte_array(v: &[u8]) -> Vec<u8> {
    let mut buf = (v.len() as u32).to_be_bytes().to_vec();
    buf.extend_from_slice(v);
    buf
}

/// Wraps a tag with a name inside a compound (used for the unnamed root).
/// A root compound is a full tag: type byte + (empty) name + fields + end.
fn root(fields: &[(u8, &str, Vec<u8>)]) -> Vec<u8> {
    let mut buf = vec![10u8]; // TAG_Compound
    push_str(&mut buf, ""); // empty root name
    buf.extend(compound(fields));
    buf
}

// --- region file writer ---------------------------------------------------

fn write_region(dir: &Path, region_x: i32, region_z: i32, chunk_nbt: &[u8]) {
    use flate2::write::ZlibEncoder;
    use flate2::Compression;

    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(chunk_nbt).unwrap();
    let compressed = encoder.finish().unwrap();

    let mut payload = Vec::new();
    payload.extend_from_slice(&((compressed.len() + 1) as u32).to_be_bytes());
    payload.push(2); // zlib
    payload.extend_from_slice(&compressed);

    let sectors = payload.len().div_ceil(4096);
    let offset_sector = 2usize;
    let mut file = vec![0u8; 8192 + sectors * 4096];

    // Chunk index 0 offset: 3-byte big-endian sector offset + 1 byte count.
    file[0] = (offset_sector >> 16) as u8;
    file[1] = (offset_sector >> 8) as u8;
    file[2] = offset_sector as u8;
    file[3] = sectors as u8;

    file[offset_sector * 4096..offset_sector * 4096 + payload.len()].copy_from_slice(&payload);

    let path = dir.join(format!("region/r.{region_x}.{region_z}.mca"));
    std::fs::write(path, file).unwrap();
}

fn write_level_dat(dir: &Path, data_version: i32) {
    use flate2::write::GzEncoder;
    use flate2::Compression;

    let level = root(&[(
        10,
        "Data",
        compound(&[
            (3, "DataVersion", int(data_version)),
            (3, "SpawnX", int(8)),
            (3, "SpawnZ", int(8)),
            (8, "LevelName", string("legacy-test")),
        ]),
    )]);

    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&level).unwrap();
    std::fs::write(dir.join("level.dat"), encoder.finish().unwrap()).unwrap();
}

fn block_name(name: &str) -> Vec<u8> {
    compound(&[(8, "Name", string(name))])
}

/// A 1.13-1.17 chunk: Level.Sections with Palette/BlockStates, chunk-level
/// Biomes byte array. The whole surface is grass_block.
fn palette_chunk(data_version: i32) -> Vec<u8> {
    let sections = list(
        vec![
            compound(&[
                (3, "Y", int(0)),
                (
                    9,
                    "Palette",
                    list(vec![block_name("minecraft:grass_block")], 10),
                ),
            ]),
            compound(&[
                (3, "Y", int(1)),
                (9, "Palette", list(vec![block_name("minecraft:air")], 10)),
            ]),
        ],
        10,
    );
    root(&[
        (3, "DataVersion", int(data_version)),
        (3, "xPos", int(0)),
        (3, "zPos", int(0)),
        (8, "Status", string("full")),
        (
            10,
            "Level",
            compound(&[
                (9, "Sections", sections),
                (7, "Biomes", byte_array(&[0u8; 256])),
            ]),
        ),
    ])
}

/// A 1.9-1.12 chunk: Level.Sections with Blocks/Data byte arrays. All blocks
/// are grass (id 2).
fn legacy_chunk(data_version: i32) -> Vec<u8> {
    let sections = list(
        vec![compound(&[
            (3, "Y", int(0)),
            (7, "Blocks", byte_array(&vec![2u8; 4096])),
            (7, "Data", byte_array(&vec![0u8; 2048])),
        ])],
        10,
    );
    root(&[
        (3, "DataVersion", int(data_version)),
        (3, "xPos", int(0)),
        (3, "zPos", int(0)),
        (8, "Status", string("full")),
        (
            10,
            "Level",
            compound(&[
                (9, "Sections", sections),
                (7, "Biomes", byte_array(&[0u8; 256])),
            ]),
        ),
    ])
}

fn make_world(dir: &Path, data_version: i32, chunk: Vec<u8>) {
    std::fs::create_dir_all(dir.join("region")).unwrap();
    write_level_dat(dir, data_version);
    write_region(dir, 0, 0, &chunk);
}

fn render_16x16(world: &mut WorldMap, bytes: &[u8]) -> Vec<u8> {
    let request = RenderRequest::new(8, 8, 16, 16);
    let options = RenderOptions {
        water: true,
        shading: false,
        altitude_shading: false,
        ..Default::default()
    };
    let result = world.render(&request, &options).unwrap();
    let streamed = conic_worldmap::render_streamed(
        world.level().data_version,
        &request,
        &options,
        conic_worldmap::VerticalView::Surface,
        |_, _, out| {
            out.extend_from_slice(bytes);
            Ok(true)
        },
    )
    .unwrap();
    assert_eq!(result.pixels, streamed.pixels);
    assert_eq!(result.pixels.len(), 16 * 16 * 4);
    result.pixels
}

#[test]
fn renders_palette_format_world() {
    let dir = std::env::temp_dir().join("cwm-legacy-palette");
    let _ = std::fs::remove_dir_all(&dir);
    make_world(&dir, 1631, palette_chunk(1631));

    let mut world = WorldMap::open(&dir).unwrap();
    assert_eq!(world.level().data_version, 1631);
    let pixels = render_16x16(&mut world, &palette_chunk(1631));

    let opaque = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[3] != 0)
        .count();
    assert_eq!(opaque, 16 * 16, "grass surface should cover the chunk");
    for px in pixels.as_chunks::<4>().0 {
        if px[3] != 0 {
            // Grass: green channel dominates over red and blue.
            assert!(
                px[1] > px[0] && px[1] > px[2],
                "expected grass green, got rgb({},{},{})",
                px[0],
                px[1],
                px[2]
            );
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn renders_pre_flattening_world() {
    let dir = std::env::temp_dir().join("cwm-legacy-preflat");
    let _ = std::fs::remove_dir_all(&dir);
    make_world(&dir, 1343, legacy_chunk(1343));

    let mut world = WorldMap::open(&dir).unwrap();
    assert_eq!(world.level().data_version, 1343);
    let pixels = render_16x16(&mut world, &legacy_chunk(1343));

    let opaque = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[3] != 0)
        .count();
    assert_eq!(opaque, 16 * 16, "grass surface should cover the chunk");
    for px in pixels.as_chunks::<4>().0 {
        if px[3] != 0 {
            assert!(
                px[1] > px[0] && px[1] > px[2],
                "expected grass green, got rgb({},{},{})",
                px[0],
                px[1],
                px[2]
            );
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}
