//! Renders a top-down map of a world dimension to a PNG.
//!
//! Usage: `cargo run --release --example render -- [world_dir] [dimension] [png_path]`
//! Defaults to `../world`, `minecraft:overworld` and `map.png`.

use conic_worldmap::{RenderOptions, RenderRequest, WorldMap};

fn main() {
    let world_dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "../world".to_string());
    let dimension = std::env::args()
        .nth(2)
        .unwrap_or_else(|| "minecraft:overworld".to_string());
    let png_path = std::env::args()
        .nth(3)
        .unwrap_or_else(|| "map.png".to_string());

    let world = WorldMap::open_dimension(&world_dir, &dimension).expect("failed to open world");
    let level = world.level();
    println!(
        "opened {} [{}]: data version {}, spawn ({}, {}), dimensions: {:?}",
        level.level_name.as_deref().unwrap_or("(unnamed)"),
        world.dimension(),
        level.data_version,
        level.spawn_x,
        level.spawn_z,
        world.available_dimensions()
    );

    let (center_x, center_z) = world.spawn();
    let (width, height) = (1024, 1024);

    let result = world
        .render(
            &RenderRequest::new(center_x, center_z, width, height),
            &RenderOptions::default(),
        )
        .expect("render failed");

    image::save_buffer(
        &png_path,
        &result.pixels,
        result.width as u32,
        result.height as u32,
        image::ExtendedColorType::Rgba8,
    )
    .expect("failed to write png");

    let opaque = result
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[3] != 0)
        .count();
    println!(
        "wrote {png_path} ({}x{}), {opaque}/{:.1}% opaque",
        result.width,
        result.height,
        100.0 * opaque as f64 / (result.width * result.height) as f64
    );
}
