//! Integration tests against the real world save in `../world`.
//!
//! These skip gracefully when the world directory is absent (e.g. CI).

use conic_worldmap::{RenderOptions, RenderRequest, WorldMap};

const WORLD_DIR: &str = "../world";

fn world_dir_exists() -> bool {
    std::path::Path::new(WORLD_DIR).is_dir()
}

#[test]
fn opens_world_and_reads_level() {
    if !world_dir_exists() {
        return;
    }
    let world = WorldMap::open(WORLD_DIR).unwrap();
    let level = world.level();
    assert_eq!(level.data_version, 2975, "expected 1.18.2 data version");
    assert_eq!(level.spawn_x, -112);
    assert_eq!(level.spawn_z, -66);
    assert!(world.spawn() == (-112, -66));
}

#[test]
fn renders_spawn_area() {
    if !world_dir_exists() {
        return;
    }
    let world = WorldMap::open(WORLD_DIR).unwrap();
    let (sx, sz) = world.spawn();
    let result = world
        .render(
            &RenderRequest::new(sx, sz, 256, 256),
            &RenderOptions::default(),
        )
        .unwrap();
    assert_eq!(result.width, 256);
    assert_eq!(result.height, 256);
    assert_eq!(result.pixels.len(), 256 * 256 * 4);

    let opaque = result
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[3] != 0)
        .count();
    assert!(opaque > 0, "no terrain rendered");
    assert!(opaque < 256 * 256, "world is mostly empty by design");

    // The visible world should contain more than a couple of distinct colors
    // (grass, dirt, sand, water, stone, ...).
    let mut colors = std::collections::HashSet::new();
    for px in result.pixels.as_chunks::<4>().0 {
        if px[3] != 0 {
            colors.insert((px[0], px[1], px[2]));
        }
    }
    assert!(
        colors.len() > 100,
        "too few distinct colors: {}",
        colors.len()
    );
}

#[test]
fn renders_without_water_and_shading() {
    if !world_dir_exists() {
        return;
    }
    let world = WorldMap::open(WORLD_DIR).unwrap();
    let (sx, sz) = world.spawn();
    let result = world
        .render(
            &RenderRequest::new(sx, sz, 128, 128),
            &RenderOptions {
                water: false,
                shading: false,
                altitude_shading: false,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(
        result.pixels.as_chunks::<4>().0.iter().any(|p| p[3] != 0),
        "expected terrain without water pass"
    );
}

#[test]
fn multiple_renders_are_stable() {
    if !world_dir_exists() {
        return;
    }
    let world = WorldMap::open(WORLD_DIR).unwrap();
    let (sx, sz) = world.spawn();
    let req = RenderRequest::new(sx, sz, 64, 64);
    let a = world.render(&req, &RenderOptions::default()).unwrap();
    let b = world.render(&req, &RenderOptions::default()).unwrap();
    assert_eq!(a.pixels, b.pixels, "renders should be deterministic");
}

// --- 1.21.6+/26.x world (`../world_2`) -----------------------------------

const WORLD_2_DIR: &str = "../world_2";

fn world_2_exists() -> bool {
    std::path::Path::new(WORLD_2_DIR).is_dir()
}

#[test]
fn opens_world_2_and_reads_level() {
    if !world_2_exists() {
        return;
    }
    let world = WorldMap::open(WORLD_2_DIR).unwrap();
    let level = world.level();
    assert_eq!(level.data_version, 4903, "expected 26.2 data version");
    assert_eq!(level.level_name.as_deref(), Some("world_2"));
    // 26.x stores spawn in the `spawn.pos` list instead of SpawnX/SpawnZ.
    assert_eq!(level.spawn_x, 0);
    assert_eq!(level.spawn_z, 0);
    assert_eq!(world.spawn(), (0, 0));
    assert_eq!(world.dimension(), "minecraft:overworld");
}

#[test]
fn lists_available_dimensions() {
    if world_2_exists() {
        let world = WorldMap::open(WORLD_2_DIR).unwrap();
        assert!(
            world
                .available_dimensions()
                .contains(&"minecraft:overworld".to_string()),
            "26.x overworld should be listed"
        );
    }
    if world_dir_exists() {
        let world = WorldMap::open(WORLD_DIR).unwrap();
        assert_eq!(
            world.available_dimensions(),
            vec!["minecraft:overworld".to_string()],
            "legacy worlds only have an overworld"
        );
    }
}

#[test]
fn unknown_dimension_is_rejected() {
    if !world_2_exists() {
        return;
    }
    let err = WorldMap::open_dimension(WORLD_2_DIR, "minecraft:the_nether").unwrap_err();
    assert!(
        err.to_string().contains("the_nether"),
        "unexpected error: {err}"
    );
}

#[test]
fn renders_world_2_spawn() {
    if !world_2_exists() {
        return;
    }
    let world = WorldMap::open(WORLD_2_DIR).unwrap();
    let (sx, sz) = world.spawn();
    let result = world
        .render(
            &RenderRequest::new(sx, sz, 256, 256),
            &RenderOptions::default(),
        )
        .unwrap();
    assert_eq!(result.width, 256);
    assert_eq!(result.height, 256);

    let opaque = result
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[3] != 0)
        .count();
    assert!(opaque > 0, "no terrain rendered in 26.2 world");

    let mut colors = std::collections::HashSet::new();
    for px in result.pixels.as_chunks::<4>().0 {
        if px[3] != 0 {
            colors.insert((px[0], px[1], px[2]));
        }
    }
    assert!(colors.len() > 1, "expected a colored terrain");
}
