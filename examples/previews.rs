//! Batch preview generator: renders a top-down PNG of every world save found
//! under a directory.
//!
//! Reuses the same rendering pipeline as `examples/render.rs` (open ->
//! `RenderRequest`/`RenderOptions::default` -> `image::save_buffer`), but
//! picks the view area per world: it starts at the world spawn, and if the
//! spawn area is (nearly) empty it scans the region files for the densest
//! chunk area and re-centers there. For small islands (skyblock/void worlds)
//! the view shrinks so the terrain fills the frame.
//!
//! Usage: `cargo run --release --example previews -- [worlds_root] [out_dir]`
//! Defaults to `../worlds` and `previews/`.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use conic_worldmap::{RenderOptions, RenderRequest, WorldMap};

const DEFAULT_WORLDS_ROOT: &str = "../worlds";
const DEFAULT_OUT_DIR: &str = "previews";

fn main() {
    let worlds_root = std::env::args()
        .nth(1)
        .unwrap_or_else(|| DEFAULT_WORLDS_ROOT.to_string());
    let out_dir = std::env::args()
        .nth(2)
        .unwrap_or_else(|| DEFAULT_OUT_DIR.to_string());
    fs::create_dir_all(&out_dir).expect("failed to create output dir");

    let root = Path::new(&worlds_root);
    let mut entries = match fs::read_dir(root) {
        Ok(iter) => iter
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .collect::<Vec<_>>(),
        Err(e) => {
            eprintln!("cannot read {}: {e}", root.display());
            std::process::exit(1);
        }
    };
    entries.sort_by_key(|e| e.file_name());

    let mut processed = 0;
    let mut warnings = Vec::new();
    let mut skipped = Vec::new();

    for entry in &entries {
        let dir = entry.path();
        let name = entry
            .file_name()
            .into_string()
            .unwrap_or_else(|_| "unnamed".to_string());
        if name.starts_with('.') {
            continue;
        }

        let out_path = PathBuf::from(&out_dir).join(format!("{}.png", sanitize(&name)));
        println!("\n==== {} ====", dir.display());

        match WorldMap::open(&dir) {
            Ok(mut world) => {
                let level = world.level();
                let (sx, sz) = world.spawn();
                println!(
                    "  level:   {}",
                    level.level_name.as_deref().unwrap_or("(unnamed)")
                );
                println!(
                    "  version: {} (DataVersion {})",
                    level.version_name.as_deref().unwrap_or("(unknown)"),
                    level.data_version
                );
                println!("  colors:  {}", format_label(level.data_version));
                println!("  spawn:   ({sx}, {sz})");
                println!("  dims:    {:?}", world.available_dimensions());

                let (cx, cz, size) = choose_view(&mut world, sx, sz);
                let result = world
                    .render(
                        &RenderRequest::new(cx, cz, size, size),
                        &RenderOptions::default(),
                    )
                    .expect("render failed");
                image::save_buffer(
                    &out_path,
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
                    .filter(|p| p[3] != 0)
                    .count();
                let min_x = cx - (size as i32) / 2;
                let min_z = cz - (size as i32) / 2;
                println!(
                    "  render:  center ({cx}, {cz}), {size}x{size}; block x [{min_x}, {}) z [{min_z}, {})",
                    min_x + size as i32,
                    min_z + size as i32
                );
                println!(
                    "  wrote:   {} ({}x{}), {opaque} px ({:.1}% opaque)",
                    out_path.display(),
                    result.width,
                    result.height,
                    100.0 * opaque as f64 / (size as f64 * size as f64)
                );
                if opaque == 0 {
                    warnings.push(format!("{}: preview is completely empty", name));
                } else if (opaque as f64 / (size as f64 * size as f64)) < 0.01 {
                    warnings.push(format!(
                        "{}: preview is mostly empty ({:.1}% opaque)",
                        name,
                        100.0 * opaque as f64 / (size as f64 * size as f64)
                    ));
                }
                processed += 1;
            }
            Err(e) => {
                println!("  SKIPPED: {e}");
                skipped.push(format!("{name}: {e}"));
            }
        }
    }

    println!("\n==== summary ====");
    println!("processed: {processed}, skipped: {}", skipped.len());
    for line in &skipped {
        println!("  skipped {line}");
    }
    if !warnings.is_empty() {
        println!("warnings:");
        for line in &warnings {
            println!("  - {line}");
        }
    }

    // Verify every output image was written and has the expected size.
    let mut verified = 0;
    for entry in &entries {
        let name = entry
            .file_name()
            .into_string()
            .unwrap_or_else(|_| "unnamed".to_string());
        if name.starts_with('.') {
            continue;
        }
        let out_path = PathBuf::from(&out_dir).join(format!("{}.png", sanitize(&name)));
        if !out_path.is_file() {
            eprintln!("MISSING OUTPUT: {}", out_path.display());
            continue;
        }
        match image::image_dimensions(&out_path) {
            Ok((w, h)) => {
                println!(
                    "verified {}: {w}x{h} ({:.1} KiB)",
                    out_path.display(),
                    fs::metadata(&out_path)
                        .map(|m| m.len() as f64 / 1024.0)
                        .unwrap_or(0.0)
                );
                analyze(&out_path);
                verified += 1;
            }
            Err(e) => eprintln!("VERIFY FAILED {}: {e}", out_path.display()),
        }
    }
    println!("verified {verified} images");
}

/// Decodes a PNG and prints pixel statistics used to spot rendering problems
/// (blank images, broken colors, cropped/off-center terrain).
fn analyze(path: &Path) {
    let img = match image::open(path) {
        Ok(img) => img.to_rgba8(),
        Err(e) => {
            eprintln!("  analyze failed: {e}");
            return;
        }
    };
    let (w, h) = (img.width() as usize, img.height() as usize);
    let total = (w * h) as f64;
    let px = img.as_raw();

    let mut opaque = 0usize;
    let mut distinct: std::collections::HashSet<(u8, u8, u8)> = Default::default();
    let mut veg = 0usize;
    let mut water_like = 0usize;
    let mut pure_black = 0usize;
    let mut pure_white = 0usize;
    let mut counts: std::collections::HashMap<(u8, u8, u8), usize> = Default::default();
    let mut min_x = usize::MAX;
    let mut max_x = 0usize;
    let mut min_y = usize::MAX;
    let mut max_y = 0usize;

    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) * 4;
            let a = px[i + 3];
            if a == 0 {
                continue;
            }
            opaque += 1;
            let (r, g, b) = (px[i], px[i + 1], px[i + 2]);
            distinct.insert((r, g, b));
            *counts.entry((r, g, b)).or_insert(0) += 1;
            if g > r && g > b {
                veg += 1;
            }
            if b > g && b > r {
                water_like += 1;
            }
            if r == 0 && g == 0 && b == 0 {
                pure_black += 1;
            }
            if r == 255 && g == 255 && b == 255 {
                pure_white += 1;
            }
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
    }

    let op = opaque as f64 / total;
    println!(
        "    opaque {:.1}%, colors {}, veg {:.1}%, water {:.1}%, black {}, white {}",
        op * 100.0,
        distinct.len(),
        100.0 * veg as f64 / opaque.max(1) as f64,
        100.0 * water_like as f64 / opaque.max(1) as f64,
        pure_black,
        pure_white
    );
    if opaque > 0 {
        let bw = (max_x - min_x + 1) as f64 / w as f64;
        let bh = (max_y - min_y + 1) as f64 / h as f64;
        println!(
            "    terrain bbox: ({min_x},{min_y})-({max_x},{max_y}) = {:.0}%w x {:.0}%h",
            bw * 100.0,
            bh * 100.0
        );
        let mut top: Vec<_> = counts.iter().collect();
        top.sort_by(|a, b| b.1.cmp(a.1));
        let pct = |n: &usize| 100.0 * *n as f64 / opaque.max(1) as f64;
        let top_str = top
            .iter()
            .take(8)
            .map(|((r, g, b), n)| format!("#{r:02x}{g:02x}{b:02x}({:.1}%)", pct(n)))
            .collect::<Vec<_>>()
            .join(", ");
        println!("    top colors: {top_str}");
    } else {
        println!("    terrain bbox: none (fully transparent)");
    }
}

/// Picks the view rectangle for a world. Normal worlds render 1024x1024 at
/// the spawn. When the spawn window is sparse the region files are scanned
/// for denser terrain and the view re-centers on the best candidate. A
/// near-empty world (single-block skyblock/void) gets a small 64x64 focus
/// view so the island is centered and visible.
fn choose_view(world: &mut WorldMap, sx: i32, sz: i32) -> (i32, i32, u32) {
    let opts = &RenderOptions::default();
    let spawn_op = measure(world, sx, sz, 1024, opts);
    let mut best = (sx, sz, 1024u32, spawn_op);
    let mut selected = "spawn".to_string();

    if spawn_op < 0.35 {
        if let Some(region_dir) = region_dir(world) {
            let mut centers = dense_centers(&region_dir);
            centers.dedup();
            let mut best_candidate: Option<(i32, i32, f64)> = None;
            for (cx, cz) in centers {
                let op = measure(world, cx, cz, 1024, opts);
                if best_candidate.is_none_or(|(_, _, b)| op > b) {
                    best_candidate = Some((cx, cz, op));
                }
            }
            if let Some((cx, cz, op)) = best_candidate {
                // Redirect only when the best candidate is clearly denser than
                // the spawn view, so we do not abandon a usable spawn view.
                let needed = if spawn_op < 0.05 { 0.0 } else { 0.15 };
                if op > spawn_op + needed {
                    best = (cx, cz, 1024, op);
                    selected = format!("dense area ({cx}, {cz})");
                }
            }
        }
    }

    if best.3 < 0.0005 {
        // A few blocks at most (single-block skyblock/void world): focus on
        // the island so it is centered in the frame.
        best.2 = 64;
        selected = format!("{selected}; island focus view");
    } else if best.3 < 0.05 {
        selected = format!("{selected}; sparse skyblock world, 1024x1024 overview");
    }

    println!(
        "  note:    {selected} (spawn {:.1}% opaque at 1024x1024)",
        spawn_op * 100.0
    );
    (best.0, best.1, best.2)
}

fn measure(world: &mut WorldMap, cx: i32, cz: i32, size: u32, opts: &RenderOptions) -> f64 {
    match world.render(&RenderRequest::new(cx, cz, size, size), opts) {
        Ok(res) => {
            let total = (res.width * res.height) as f64;
            let opaque = res
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[3] != 0)
                .count() as f64;
            opaque / total
        }
        Err(e) => {
            eprintln!("  warning: render at ({cx}, {cz}) {size}x{size} failed: {e}");
            0.0
        }
    }
}

/// The region directory for the world's overworld, in either world layout.
fn region_dir(world: &WorldMap) -> Option<PathBuf> {
    let wd = world.world_dir();
    let legacy = wd.join("region");
    if legacy.is_dir() {
        return Some(legacy);
    }
    let dim = world.dimension().replace(':', "/");
    let dir = wd.join("dimensions").join(dim).join("region");
    if dir.is_dir() {
        Some(dir)
    } else {
        None
    }
}

/// Deterministic candidate render centers from the region files: the centroid
/// of all present chunks plus the centers of the three densest 256-block
/// cells (ties broken by position).
fn dense_centers(region_dir: &Path) -> Vec<(i32, i32)> {
    let mut chunks: Vec<(i64, i64)> = Vec::new();
    let Ok(entries) = fs::read_dir(region_dir) else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some((rx, rz)) = parse_region_name(&name) else {
            continue;
        };
        let mut f = match fs::File::open(entry.path()) {
            Ok(f) => f,
            Err(_) => continue,
        };
        let mut header = [0u8; 4096];
        if f.read_exact(&mut header).is_err() {
            continue;
        }
        for i in 0..1024 {
            let off = (header[i * 4] as u32) << 16
                | (header[i * 4 + 1] as u32) << 8
                | header[i * 4 + 2] as u32;
            if off == 0 {
                continue;
            }
            let x_local = (i % 32) as i64;
            let z_local = (i / 32) as i64;
            chunks.push((
                rx as i64 * 512 + x_local * 16 + 8,
                rz as i64 * 512 + z_local * 16 + 8,
            ));
        }
    }
    if chunks.is_empty() {
        return Vec::new();
    }

    let mut centers = Vec::new();
    let n = chunks.len() as f64;
    let sx: i64 = chunks.iter().map(|&(x, _)| x).sum();
    let sz: i64 = chunks.iter().map(|&(_, z)| z).sum();
    centers.push(((sx as f64 / n) as i32, (sz as f64 / n) as i32));

    let mut cells: HashMap<(i32, i32), usize> = HashMap::new();
    for &(x, z) in &chunks {
        *cells.entry(((x >> 8) as i32, (z >> 8) as i32)).or_insert(0) += 1;
    }
    // Score each occupied cell by the number of chunks within a 5x5-cell
    // window (1280 blocks), which approximates what a 1024x1024 render
    // centered on that cell would capture. This finds dense clusters spread
    // across neighboring cells that a plain per-cell count would miss.
    let mut ranked: Vec<((i32, i32), usize)> = cells
        .keys()
        .map(|&(cx, cz)| {
            let score = cells
                .iter()
                .filter(|&(&(ox, oz), _)| (ox - cx).abs() <= 2 && (oz - cz).abs() <= 2)
                .map(|(_, &count)| count)
                .sum();
            ((cx, cz), score)
        })
        .collect();
    ranked.sort_by_key(|&((cx, cz), score)| (std::cmp::Reverse(score), cx, cz));
    if std::env::var("PREVIEWS_DEBUG").is_ok() {
        for ((cx, cz), score) in ranked.iter().take(8) {
            eprintln!(
                "  candidate cell ({cx},{cz}) score {score} -> center ({},{})",
                cx * 256 + 128,
                cz * 256 + 128
            );
        }
    }
    for ((cx, cz), _) in ranked.into_iter().take(8) {
        centers.push((cx * 256 + 128, cz * 256 + 128));
    }
    centers
}

fn parse_region_name(name: &str) -> Option<(i32, i32)> {
    let rest = name.strip_prefix("r.")?.strip_suffix(".mca")?;
    let (x, z) = rest.split_once('.')?;
    Some((x.parse().ok()?, z.parse().ok()?))
}

fn format_label(dv: i32) -> &'static str {
    if dv < 1451 {
        "pre-flattening CSV (1.9-1.12 Blocks/Data)"
    } else if dv < 2834 {
        "legacy palette JSON (1.13-1.17 Level.Sections)"
    } else {
        "modern JSON (1.18+ root sections)"
    }
}

fn sanitize(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '_' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push_str("world");
    }
    out
}
