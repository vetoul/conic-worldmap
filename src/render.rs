//! Top-down world rendering.
//!
//! Ports MCA Selector's chunk renderer (`ChunkRenderer_21w43a`) plus the
//! post-processing shading/water pass from `TileImage.shade`. For every block
//! column [`crate::column::scan`] walks down from the top section, finds the
//! block that colors it and tracks the water surface; this module turns those
//! scans into pixels and finally blends/shades the whole buffer.

use std::collections::BTreeSet;

use crate::chunk::Chunk;
use crate::color::{BlockDef, ColorTable};
use crate::column::{self, ColumnData};
use crate::error::WorldError;
use crate::RegionCache;

/// A render request: an axis-aligned rectangle of world blocks (1 block = 1
/// pixel), centered on `(center_x, center_z)`.
#[derive(Debug, Clone, Copy)]
pub struct RenderRequest {
    pub center_x: i32,
    pub center_z: i32,
    pub width: u32,
    pub height: u32,
}

impl RenderRequest {
    pub fn new(center_x: i32, center_z: i32, width: u32, height: u32) -> RenderRequest {
        RenderRequest {
            center_x,
            center_z,
            width: width.max(1),
            height: height.max(1),
        }
    }
}

/// Toggles for the renderer, mirroring MCA Selector's world settings.
#[derive(Debug, Clone, Copy)]
pub struct RenderOptions {
    /// Render water with its surface color (else blocks under water are
    /// hidden behind opaque blocks).
    pub water: bool,
    /// Slope + altitude shading of terrain.
    pub shading: bool,
    /// Part of shading: lighten terrain by altitude (0 at sea level).
    pub altitude_shading: bool,
    /// Also collect per-column data into [`RenderResult::columns`].
    ///
    /// Off by default: the data costs 24 bytes per pixel (24 MB for a
    /// 1024x1024 render), and a caller that only wants the bitmap should not
    /// pay for it.
    pub columns: bool,
}

impl Default for RenderOptions {
    fn default() -> RenderOptions {
        RenderOptions {
            water: true,
            shading: true,
            altitude_shading: true,
            columns: false,
        }
    }
}

/// Rendering result: a RGBA pixel buffer, top-left = `(center - size/2)`.
pub struct RenderResult {
    pub pixels: Vec<u8>,
    pub width: usize,
    pub height: usize,
    /// Block names in the rendered area that the active color table cannot
    /// resolve, sorted and deduplicated. They render as white; an empty name
    /// is reported as `"<unparsed palette entry>"` and means the chunk palette
    /// used an encoding this build does not understand.
    pub unknown_blocks: Vec<String>,
    /// Per-column data for the same rectangle and in the same row-major order
    /// as `pixels`: heights, water, biome and surface block per block column.
    ///
    /// `None` unless [`RenderOptions::columns`] is set.
    pub columns: Option<ColumnData>,
}

/// Marker used in [`RenderResult::unknown_blocks`] for palette entries whose
/// block id could not be decoded at all.
pub const UNPARSED_PALETTE_ENTRY: &str = "<unparsed palette entry>";

/// Renders the world into an RGBA buffer.
///
/// Takes a shared cache reference so multiple render calls (e.g. tiles of one
/// world) can run concurrently; chunk access is serialized internally but the
/// per-pixel work runs outside the lock.
pub fn render(
    cache: &RegionCache,
    table: &ColorTable,
    request: &RenderRequest,
    options: &RenderOptions,
) -> Result<RenderResult, WorldError> {
    render_with(table, request, options, VerticalView::Surface, |x, z| {
        Ok(cache.chunk_resolved(x, z, table))
    })
}

/// Vertical sampling for streamed renders.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VerticalView {
    #[default]
    Surface,
    Below(i32),
    Layer(i32),
    Caves(i32),
}

/// Render directly from an open region without inserting chunks in another LRU.
/// Fill the reused buffer with named NBT and return true for each present chunk.
pub fn render_streamed(
    data_version: i32,
    request: &RenderRequest,
    options: &RenderOptions,
    view: VerticalView,
    mut read: impl FnMut(i32, i32, &mut Vec<u8>) -> Result<bool, WorldError>,
) -> Result<RenderResult, WorldError> {
    let mapping = crate::mapping::embedded::load(data_version)?;
    let table = mapping.table.as_ref();
    let mut raw = Vec::new();
    render_with(table, request, options, view, |x, z| {
        raw.clear();
        if !read(x, z, &mut raw)? {
            return Ok(None);
        }
        let (_, root) = crate::nbt::read(&raw).map_err(WorldError::Nbt)?;
        let level = root.get("Level").unwrap_or(&root);
        if level.get("sections").is_none() && level.get("Sections").is_none() {
            return Ok(None);
        }
        let mut chunk = Chunk::parse(&root)?;
        chunk.x = x;
        chunk.z = z;
        let defs = crate::cache::resolve_sections(&chunk, table);
        Ok(Some((
            std::sync::Arc::new(chunk),
            std::sync::Arc::new(defs),
        )))
    })
}

type Resolved = (std::sync::Arc<Chunk>, std::sync::Arc<Vec<Vec<BlockDef>>>);
fn render_with(
    table: &ColorTable,
    request: &RenderRequest,
    options: &RenderOptions,
    view: VerticalView,
    mut resolve: impl FnMut(i32, i32) -> Result<Option<Resolved>, WorldError>,
) -> Result<RenderResult, WorldError> {
    let w = request.width as usize;
    let h = request.height as usize;

    let min_x = request.center_x - (request.width as i32) / 2;
    let min_z = request.center_z - (request.height as i32) / 2;
    let max_x = min_x + request.width as i32;
    let max_z = min_z + request.height as i32;

    let mut buffers = Buffers::new(w, h, min_x, min_z, options.columns);
    let mut unknown_blocks = BTreeSet::new();

    let min_cx = min_x >> 4;
    let min_cz = min_z >> 4;
    let max_cx = (max_x - 1) >> 4;
    let max_cz = (max_z - 1) >> 4;

    for chunk_z in min_cz..=max_cz {
        for chunk_x in min_cx..=max_cx {
            let Some((chunk, defs)) = resolve(chunk_x, chunk_z)? else {
                continue;
            };
            if chunk.sections.is_empty() {
                continue;
            }
            note_unknown_blocks(&chunk, table, &mut unknown_blocks);
            draw_chunk(
                &chunk,
                &defs,
                table,
                options,
                view,
                min_x,
                min_z,
                w,
                h,
                &mut buffers,
            );
        }
    }

    buffers.shade(w, h, options);

    let mut pixels = Vec::with_capacity(w * h * 4);
    for color in buffers.surface {
        if color == 0 {
            pixels.extend_from_slice(&[0, 0, 0, 0]);
        } else {
            pixels.push(((color >> 16) & 0xFF) as u8);
            pixels.push(((color >> 8) & 0xFF) as u8);
            pixels.push((color & 0xFF) as u8);
            pixels.push(0xFF);
        }
    }

    Ok(RenderResult {
        pixels,
        width: w,
        height: h,
        unknown_blocks: unknown_blocks.into_iter().collect(),
        columns: buffers.columns,
    })
}

/// The buffers a render accumulates into: one entry per pixel, row-major.
struct Buffers {
    /// Color of the block that colors each column.
    surface: Vec<u32>,
    /// Color of the terrain under any water.
    floor: Vec<u32>,
    /// Terrain height per column, used by the water/shade pass.
    terrain_y: Vec<i32>,
    /// Water surface height per column, used by the water/shade pass.
    water_y: Vec<i32>,
    /// Per-column data of the same grid, only when requested.
    columns: Option<ColumnData>,
}

impl Buffers {
    fn new(w: usize, h: usize, min_x: i32, min_z: i32, columns: bool) -> Buffers {
        Buffers {
            surface: vec![0u32; w * h],
            floor: vec![0u32; w * h],
            terrain_y: vec![0i32; w * h],
            water_y: vec![0i32; w * h],
            columns: columns.then(|| ColumnData::new(min_x, min_z, w, h)),
        }
    }

    fn shade(&mut self, w: usize, h: usize, options: &RenderOptions) {
        shade_pass(
            &mut self.surface,
            &self.floor,
            &self.terrain_y,
            &self.water_y,
            w,
            h,
            options,
        );
    }
}

/// Collects the palette names of a chunk that the color table cannot resolve.
/// Palette entries are tiny (one per distinct block state in the chunk), so
/// this is a cheap pass compared to the per-pixel work.
fn note_unknown_blocks(chunk: &Chunk, table: &ColorTable, out: &mut BTreeSet<String>) {
    for section in &chunk.sections {
        for state in &section.block_palette {
            if state.name.is_empty() {
                out.insert(UNPARSED_PALETTE_ENTRY.to_string());
            } else if !table.is_known(&state.name) {
                out.insert(state.name.clone());
            }
        }
    }
}

/// Draws the part of a chunk that falls inside the requested rectangle.
#[allow(clippy::too_many_arguments)]
fn draw_chunk(
    chunk: &Chunk,
    defs: &[Vec<BlockDef>],
    table: &ColorTable,
    options: &RenderOptions,
    view: VerticalView,
    min_x: i32,
    min_z: i32,
    w: usize,
    h: usize,
    buffers: &mut Buffers,
) {
    let px0 = chunk.x * 16 - min_x;
    let pz0 = chunk.z * 16 - min_z;

    for bz in 0..16u32 {
        let pz = pz0 + bz as i32;
        if pz < 0 || pz >= h as i32 {
            continue;
        }
        let z = pz as usize;
        for bx in 0..16u32 {
            let px = px0 + bx as i32;
            if px < 0 || px >= w as i32 {
                continue;
            }
            let index = z * w + px as usize;
            let scanned = column::scan_view(chunk, defs, table, bx as usize, bz as usize, view);

            // Without water rendering the map shows the surface block's own
            // color (water blocks are not transparent, so they keep theirs).
            buffers.surface[index] = if options.water {
                scanned.surface_color
            } else {
                scanned.block_color
            };
            if options.water {
                buffers.floor[index] = scanned.floor_color;
                buffers.water_y[index] = scanned.water_y;
                buffers.terrain_y[index] = scanned.terrain_y;
            }
            if let Some(columns) = buffers.columns.as_mut() {
                columns.set(index, &scanned);
            }
        }
    }
}

/// Blends water surface with the block below and applies slope/altitude
/// shading (port of `TileImage.shade`).
fn shade_pass(
    surface: &mut [u32],
    floor: &[u32],
    terrain_h: &[i32],
    water_h: &[i32],
    w: usize,
    h: usize,
    options: &RenderOptions,
) {
    if !options.water {
        return;
    }
    for z in 0..h {
        for x in 0..w {
            let index = z * w + x;
            if surface[index] == 0 {
                continue;
            }
            let th = terrain_h[index];
            let wh = water_h[index];

            if th != wh {
                // Underwater: blend surface water color toward the sea floor.
                let depth = (wh - th).max(1) as f32;
                let ratio = 0.5 - 0.5 / 40.0 * depth;
                surface[index] = blend(surface[index], floor[index], ratio);
            } else if options.shading {
                let z_shade = if h == 1 {
                    0.0
                } else if z == 0 {
                    (water_h[index + w] - wh) as f32
                } else if z == h - 1 {
                    (wh - water_h[index - w]) as f32
                } else {
                    ((water_h[index + w] - water_h[index - w]) * 2) as f32
                };
                let x_shade = if w == 1 {
                    0.0
                } else if x == 0 {
                    (water_h[index + 1] - wh) as f32
                } else if x == w - 1 {
                    (wh - water_h[index - 1]) as f32
                } else {
                    ((water_h[index + 1] - water_h[index - 1]) * 2) as f32
                };

                let mut shade = (x_shade + z_shade).clamp(-8.0, 8.0);
                if options.altitude_shading {
                    let altitude = ((wh - 64) as f32 * 12.0 / 256.0).clamp(-4.0, 12.0);
                    shade += altitude;
                }
                surface[index] = shade_color(surface[index], (shade * 8.0) as i32);
            }
        }
    }
}

/// Adds `amount` to each color channel (MCA Selector's `Color.shade`).
fn shade_color(color: u32, amount: i32) -> u32 {
    let r = ((color >> 16) & 0xFF) as i32 + amount;
    let g = ((color >> 8) & 0xFF) as i32 + amount;
    let b = (color & 0xFF) as i32 + amount;
    let clamp = |v: i32| v.clamp(0, 255) as u32;
    (clamp(r) << 16) | (clamp(g) << 8) | clamp(b)
}

/// Linear interpolation between two colors (`Color.blend`).
fn blend(a: u32, b: u32, ratio: f32) -> u32 {
    let ratio = ratio.clamp(0.0, 1.0);
    let i_ratio = 1.0 - ratio;
    let ar = ((a >> 16) & 0xFF) as f32;
    let ag = ((a >> 8) & 0xFF) as f32;
    let ab = (a & 0xFF) as f32;
    let br = ((b >> 16) & 0xFF) as f32;
    let bg = ((b >> 8) & 0xFF) as f32;
    let bb = (b & 0xFF) as f32;
    (((ar * i_ratio + br * ratio) as u32) << 16)
        | (((ag * i_ratio + bg * ratio) as u32) << 8)
        | ((ab * i_ratio + bb * ratio) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shade_single_axis_uses_only_available_neighbors() {
        let options = RenderOptions {
            altitude_shading: false,
            ..RenderOptions::default()
        };
        for (width, height) in [(3, 1), (1, 3), (1, 1)] {
            let count = width * height;
            let heights = &[64, 65, 66][..count];
            let mut surface = vec![0x404040; count];
            shade_pass(
                &mut surface,
                &[0; 3][..count],
                heights,
                heights,
                width,
                height,
                &options,
            );
            if count == 1 {
                assert_eq!(surface, [0x404040]);
            } else {
                assert_eq!(surface, [0x484848, 0x606060, 0x484848]);
            }
        }
    }
}
