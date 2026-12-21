//! Diagnostic: renders a specific world rectangle and prints pixel
//! statistics. Usage: `cargo run --release --example probe -- <world_dir> <cx> <cz> <size>`

use conic_worldmap::{RenderOptions, RenderRequest, WorldMap};

fn main() {
    let world_dir = std::env::args().nth(1).unwrap();
    let cx: i32 = std::env::args().nth(2).unwrap().parse().unwrap();
    let cz: i32 = std::env::args().nth(3).unwrap().parse().unwrap();
    let size: u32 = std::env::args().nth(4).unwrap().parse().unwrap();

    let world = WorldMap::open(&world_dir).unwrap();
    let result = world
        .render(
            &RenderRequest::new(cx, cz, size, size),
            &RenderOptions::default(),
        )
        .unwrap();
    let px = &result.pixels;
    let total = (result.width * result.height) as f64;
    let mut opaque = 0usize;
    let mut veg = 0usize;
    let mut water_like = 0usize;
    let mut blueish = 0usize;
    let mut white = 0usize;
    let mut counts: std::collections::HashMap<(u8, u8, u8), usize> = Default::default();
    for c in px.as_chunks::<4>().0 {
        if c[3] == 0 {
            continue;
        }
        opaque += 1;
        let (r, g, b) = (c[0], c[1], c[2]);
        *counts.entry((r, g, b)).or_insert(0) += 1;
        if g > r && g > b {
            veg += 1;
        }
        if b > g && b > r {
            water_like += 1;
        }
        if b > g && b > r && b > 100 {
            blueish += 1;
        }
        if r == 255 && g == 255 && b == 255 {
            white += 1;
        }
    }
    println!(
        "center ({cx},{cz}) {size}x{size}: opaque {:.1}%, veg {:.1}%, water-like {:.1}%, blueish {:.1}%, white {white}",
        100.0 * opaque as f64 / total,
        100.0 * veg as f64 / opaque.max(1) as f64,
        100.0 * water_like as f64 / opaque.max(1) as f64,
        100.0 * blueish as f64 / opaque.max(1) as f64,
    );
    let mut top: Vec<_> = counts.iter().collect();
    top.sort_by(|a, b| b.1.cmp(a.1));
    let top_str = top
        .iter()
        .take(8)
        .map(|((r, g, b), n)| {
            format!(
                "#{r:02x}{g:02x}{b:02x}({:.1}%)",
                100.0 * **n as f64 / opaque.max(1) as f64
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    println!("  top colors: {top_str}");
}
