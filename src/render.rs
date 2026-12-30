//! Top-down world rendering.
//!
//! Ports MCA Selector's chunk renderer (`ChunkRenderer_21w43a`) plus the
//! water blending and slope shading from `TileImage.shade`. For every block
//! column [`crate::column::scan`] walks down from the top section, finds the
//! block that colors it and tracks the water surface; this module turns those
//! scans into RGBA pixels and applies slope shading at each output resolution.

use std::borrow::Borrow;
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

fn chunk_coordinates(request: &RenderRequest) -> impl Iterator<Item = (i32, i32)> {
    let x = request.center_x - request.width as i32 / 2;
    let z = request.center_z - request.height as i32 / 2;
    let columns = (x >> 4)..=((x + request.width as i32 - 1) >> 4);
    let rows = (z >> 4)..=((z + request.height as i32 - 1) >> 4);
    rows.flat_map(move |cz| columns.clone().map(move |cx| (cx, cz)))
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
    Ok(render_with(
        request,
        options,
        VerticalView::Surface,
        &[1],
        chunk_coordinates(request).map(|(x, z)| (x, z, ())),
        |x, z, ()| {
            Ok(cache
                .chunk_resolved(x, z, table)
                .map(|(chunk, defs)| (chunk, defs, table)))
        },
        |_, _, _| {},
    )?
    .remove(0))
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
/// Each chunk uses its own DataVersion when present. The provided version
/// supplies a fallback for chunks without one.
/// Fill the reused buffer with named NBT and return true for each present chunk.
pub fn render_streamed(
    data_version: i32,
    request: &RenderRequest,
    options: &RenderOptions,
    view: VerticalView,
    read: impl FnMut(i32, i32, &mut Vec<u8>) -> Result<bool, WorldError>,
) -> Result<RenderResult, WorldError> {
    Ok(render_streamed_levels(data_version, request, options, view, &[1], read)?.remove(0))
}

/// Sample each requested block column and blend its water once. Derive
/// coarser grids from the resulting colors and visible heights, then apply
/// slope shading using each level's own neighbors.
/// Levels are ascending powers of two (blocks per output pixel). Column data
/// is available only for a single level at native resolution.
pub fn render_streamed_levels(
    data_version: i32,
    request: &RenderRequest,
    options: &RenderOptions,
    view: VerticalView,
    levels: &[usize],
    read: impl FnMut(i32, i32, &mut Vec<u8>) -> Result<bool, WorldError>,
) -> Result<Vec<RenderResult>, WorldError> {
    render_streamed_in_order(
        data_version,
        request,
        options,
        view,
        levels,
        chunk_coordinates(request),
        read,
    )
}

/// Render the specified chunk coordinates in storage order. Each present
/// coordinate should occur once. Omitted chunks remain transparent. Slope
/// shading runs after all visible heights are available.
pub fn render_streamed_in_order(
    data_version: i32,
    request: &RenderRequest,
    options: &RenderOptions,
    view: VerticalView,
    levels: &[usize],
    coordinates: impl IntoIterator<Item = (i32, i32)>,
    read: impl FnMut(i32, i32, &mut Vec<u8>) -> Result<bool, WorldError>,
) -> Result<Vec<RenderResult>, WorldError> {
    render_streamed_with_errors(
        data_version,
        request,
        options,
        view,
        levels,
        coordinates,
        read,
        |_, _, error| Err(error),
    )
}

/// Like [`render_streamed_in_order`], with a policy for individual unreadable chunks.
/// Called once per failed read or parse, `on_error` can report the coordinates
/// and return `Ok(())` to leave that chunk transparent, or propagate the error.
/// Mapping, request and coordinate errors always abort the render. Missing
/// chunks returned as `Ok(false)` by the reader are not errors.
#[allow(clippy::too_many_arguments)]
pub fn render_streamed_with_errors(
    data_version: i32,
    request: &RenderRequest,
    options: &RenderOptions,
    view: VerticalView,
    levels: &[usize],
    coordinates: impl IntoIterator<Item = (i32, i32)>,
    read: impl FnMut(i32, i32, &mut Vec<u8>) -> Result<bool, WorldError>,
    on_error: impl FnMut(i32, i32, WorldError) -> Result<(), WorldError>,
) -> Result<Vec<RenderResult>, WorldError> {
    render_streamed_recording(
        data_version,
        request,
        options,
        view,
        levels,
        coordinates,
        read,
        on_error,
        |_| {},
    )
}

/// Terrain and resolved block colors for another view of the same chunk.
/// Does not contain entities, lighting, or the original NBT. For drawing only.
pub struct PreparedChunk {
    chunk: Chunk,
    defs: Vec<Vec<BlockDef>>,
    table: &'static ColorTable,
}

impl PreparedChunk {
    /// Heap capacity owned by this chunk, excluding the inline value, allocator
    /// bookkeeping and shared static color tables. Add the backing capacity of
    /// your collection separately when bounding a cache.
    pub fn heap_bytes(&self) -> usize {
        use crate::chunk::LegacyBiomes;
        fn bytes<T>(v: &Vec<T>) -> usize {
            v.capacity() * std::mem::size_of::<T>()
        }
        let mut n = bytes(&self.chunk.sections)
            + bytes(&self.defs)
            + self.defs.iter().map(bytes).sum::<usize>();
        n += match &self.chunk.legacy_biomes {
            Some(LegacyBiomes::Columns(v)) => bytes(v),
            Some(LegacyBiomes::Grid(v)) => bytes(v),
            None => 0,
        };
        for s in &self.chunk.sections {
            n += bytes(&s.block_palette)
                + bytes(&s.block_data)
                + bytes(&s.biome_palette)
                + bytes(&s.biome_data)
                + bytes(&s.blocks)
                + bytes(&s.data)
                + s.add.as_deref().map_or(0, std::mem::size_of_val)
                + s.biome_palette.iter().map(String::capacity).sum::<usize>();
            for state in &s.block_palette {
                n += state.name.capacity() + bytes(&state.properties);
                for (k, v) in &state.properties {
                    n += k.capacity() + v.capacity();
                }
            }
        }
        n
    }
}

/// Render a stream and hand each drawn chunk to the caller by value, without
/// cloning it. The caller controls retention and must discard incomplete or
/// stale batches. As with streamed reads, omitted chunks remain transparent.
#[allow(clippy::too_many_arguments)]
pub fn render_streamed_recording(
    data_version: i32,
    request: &RenderRequest,
    options: &RenderOptions,
    view: VerticalView,
    levels: &[usize],
    coordinates: impl IntoIterator<Item = (i32, i32)>,
    mut read: impl FnMut(i32, i32, &mut Vec<u8>) -> Result<bool, WorldError>,
    mut on_error: impl FnMut(i32, i32, WorldError) -> Result<(), WorldError>,
    mut retain: impl FnMut(PreparedChunk),
) -> Result<Vec<RenderResult>, WorldError> {
    validate_levels(request, options, levels)?;
    let mut raw = Vec::new();
    render_with(
        request,
        options,
        view,
        levels,
        coordinates.into_iter().map(|(x, z)| (x, z, ())),
        |x, z, ()| {
            resolve_streamed(data_version, x, z, &mut raw, &mut read).or_else(|err| {
                if matches!(err, WorldError::Color(_)) {
                    return Err(err);
                }
                on_error(x, z, err)?;
                Ok(None)
            })
        },
        |chunk, defs, table| retain(PreparedChunk { chunk, defs, table }),
    )
}

/// Draw a different view of previously prepared terrain. No I/O, decompression
/// or palette resolution is performed. Supply each visible chunk at most once.
pub fn render_prepared<'a>(
    request: &RenderRequest,
    options: &RenderOptions,
    view: VerticalView,
    levels: &[usize],
    chunks: impl IntoIterator<Item = &'a PreparedChunk>,
) -> Result<Vec<RenderResult>, WorldError> {
    validate_levels(request, options, levels)?;
    render_with(
        request,
        options,
        view,
        levels,
        chunks.into_iter().map(|c| (c.chunk.x, c.chunk.z, c)),
        |_, _, c| Ok(Some((&c.chunk, &c.defs, c.table))),
        |_, _, _| {},
    )
}

fn validate_levels(
    request: &RenderRequest,
    options: &RenderOptions,
    levels: &[usize],
) -> Result<(), WorldError> {
    if levels.is_empty()
        || levels.iter().any(|&level| {
            !level.is_power_of_two()
                || level > 32
                || !(request.width as usize).is_multiple_of(level)
                || !(request.height as usize).is_multiple_of(level)
        })
        || levels.windows(2).any(|w| w[0] >= w[1])
        || options.columns && levels != [1]
    {
        return Err(WorldError::InvalidArgument(
            "invalid render levels or column settings".into(),
        ));
    }
    Ok(())
}

type Resolved = (Chunk, Vec<Vec<BlockDef>>, &'static ColorTable);

fn resolve_streamed(
    data_version: i32,
    x: i32,
    z: i32,
    raw: &mut Vec<u8>,
    read: &mut impl FnMut(i32, i32, &mut Vec<u8>) -> Result<bool, WorldError>,
) -> Result<Option<Resolved>, WorldError> {
    raw.clear();
    if !read(x, z, raw)? {
        return Ok(None);
    }
    let root = crate::nbt::read_terrain(raw).map_err(WorldError::Nbt)?;
    let level = root.get("Level").unwrap_or(&root);
    if level.get("sections").is_none() && level.get("Sections").is_none() {
        return Ok(None);
    }
    let version = match root.get("DataVersion") {
        Some(value) => value
            .as_i32()
            .ok_or_else(|| WorldError::Nbt("invalid DataVersion".into()))?,
        None => data_version,
    };
    let table = crate::mapping::embedded::table(version)?;
    let mut chunk = Chunk::parse(&root)?;
    chunk.x = x;
    chunk.z = z;
    let defs = crate::cache::resolve_sections(&chunk, table);
    Ok(Some((chunk, defs, table)))
}

// A cached render borrows through Arc. A streamed render owns its chunk
// and palette directly, avoiding two reference-counted allocations per read.
fn render_with<'a, I, C: Borrow<Chunk>, D: Borrow<Vec<Vec<BlockDef>>>>(
    request: &RenderRequest,
    options: &RenderOptions,
    view: VerticalView,
    levels: &[usize],
    coordinates: impl IntoIterator<Item = (i32, i32, I)>,
    mut resolve: impl FnMut(i32, i32, I) -> Result<Option<(C, D, &'a ColorTable)>, WorldError>,
    mut retain: impl FnMut(C, D, &'a ColorTable),
) -> Result<Vec<RenderResult>, WorldError> {
    let stride = levels[0];
    let w = request.width as usize / stride;
    let h = request.height as usize / stride;

    let min_x = request.center_x - (request.width as i32) / 2;
    let min_z = request.center_z - (request.height as i32) / 2;
    let max_x = min_x + request.width as i32;
    let max_z = min_z + request.height as i32;

    // A single layer has no depth. Caves use the selected block's own
    // altitude directly, without sampling neighbors or the water floor.
    let options = &match view {
        VerticalView::Layer(_) | VerticalView::Caves(_) => RenderOptions {
            water: false,
            shading: false,
            ..*options
        },
        _ => *options,
    };
    let mut buffers = Buffers::new(w, h, min_x, min_z, options);
    let mut unknown_blocks = BTreeSet::new();

    let min_cx = min_x >> 4;
    let min_cz = min_z >> 4;
    let max_cx = (max_x - 1) >> 4;
    let max_cz = (max_z - 1) >> 4;

    for (chunk_x, chunk_z, input) in coordinates {
        if !(min_cx..=max_cx).contains(&chunk_x) || !(min_cz..=max_cz).contains(&chunk_z) {
            return Err(WorldError::InvalidArgument(
                "chunk outside render request".into(),
            ));
        }
        let Some((source, defs, table)) = resolve(chunk_x, chunk_z, input)? else {
            continue;
        };
        let chunk = source.borrow();
        if chunk.sections.is_empty() {
            continue;
        }
        note_unknown_blocks(chunk, table, &mut unknown_blocks);
        draw_chunk(
            chunk,
            defs.borrow(),
            table,
            options,
            view,
            min_x,
            min_z,
            w,
            h,
            stride,
            &mut buffers,
        );
        retain(source, defs, table);
    }

    let unknown_blocks = unknown_blocks.into_iter().collect::<Vec<_>>();
    let mut images = Vec::with_capacity(levels.len());
    for &level in levels[1..].iter().rev() {
        let factor = level / stride;
        let small = buffers.sample(w, h, factor, options);
        images.push(finish(
            small,
            w / factor,
            h / factor,
            options,
            unknown_blocks.clone(),
        ));
    }
    images.push(finish(buffers, w, h, options, unknown_blocks));
    images.reverse();
    Ok(images)
}

fn finish(
    mut buffers: Buffers,
    w: usize,
    h: usize,
    options: &RenderOptions,
    unknown_blocks: Vec<String>,
) -> RenderResult {
    buffers.shade(w, h, options);
    RenderResult {
        pixels: buffers.pixels.into_flattened(),
        width: w,
        height: h,
        unknown_blocks,
        columns: buffers.columns,
    }
}

// The final image uses only transparent and opaque alpha. A third value
// marks dry pixels that still need neighboring heights before publication.
const PENDING_SHADE: u8 = 1;
const OPAQUE: u8 = u8::MAX;

fn rgba(color: u32, alpha: u8) -> [u8; 4] {
    let [_, r, g, b] = color.to_be_bytes();
    [r, g, b, alpha]
}

struct Buffers {
    pixels: Vec<[u8; 4]>,
    /// Visible heights for the slope pass, including the water surface.
    heights: Vec<i32>,
    columns: Option<ColumnData>,
}

impl Buffers {
    fn new(w: usize, h: usize, min_x: i32, min_z: i32, options: &RenderOptions) -> Buffers {
        Buffers {
            pixels: vec![[0; 4]; w * h],
            heights: vec![0; if options.shading { w * h } else { 0 }],
            columns: options.columns.then(|| ColumnData::new(min_x, min_z, w, h)),
        }
    }

    #[inline(always)]
    fn record(
        &mut self,
        index: usize,
        scanned: &column::ScannedColumn<'_>,
        options: &RenderOptions,
        view: VerticalView,
    ) {
        if let Some(columns) = self.columns.as_mut() {
            columns.set(index, scanned);
        }
        let Some(y) = scanned.surface_y else {
            return;
        };

        // Keep the visible height for neighboring slopes even if this
        // pixel is underwater and does not receive slope shading itself.
        if options.shading {
            self.heights[index] = if options.water { scanned.water_y } else { y };
        }
        let color = if options.water {
            // Depth blending depends on this column alone. Blend once
            // before sampling levels, with no full-image floor buffers.
            if scanned.terrain_y != scanned.water_y {
                let depth = (scanned.water_y - scanned.terrain_y).max(1) as f32;
                let ratio = 0.5 - 0.5 / 40.0 * depth;
                let color = blend(scanned.surface_color, scanned.floor_color, ratio);
                self.pixels[index] = rgba(color, OPAQUE);
                return;
            }
            scanned.surface_color
        } else if matches!(view, VerticalView::Caves(_)) {
            shade_color(scanned.block_color, (y / 4).clamp(-50, 50) * 4)
        } else {
            scanned.block_color
        };
        let alpha = if options.shading {
            PENDING_SHADE
        } else {
            OPAQUE
        };
        self.pixels[index] = rgba(color, alpha);
    }

    fn sample(&self, w: usize, h: usize, step: usize, options: &RenderOptions) -> Self {
        let mut next = Self::new(
            w / step,
            h / step,
            0,
            0,
            &RenderOptions {
                columns: false,
                ..*options
            },
        );
        let mut j = 0;
        for z in (0..h).step_by(step) {
            for x in (0..w).step_by(step) {
                let i = z * w + x;
                next.pixels[j] = self.pixels[i];
                if options.shading {
                    next.heights[j] = self.heights[i];
                }
                j += 1;
            }
        }
        next
    }

    fn shade(&mut self, w: usize, h: usize, options: &RenderOptions) {
        if options.shading {
            shade_pass(&mut self.pixels, &self.heights, w, h, options);
        }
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
    stride: usize,
    buffers: &mut Buffers,
) {
    let mut scanner = column::Scanner::new(chunk, defs, table, view, options);
    if scanner.is_empty() {
        return;
    }
    if stride <= 2 {
        scanner.prepare_pixels();
    }
    let px0 = chunk.x * 16 - min_x;
    let pz0 = chunk.z * 16 - min_z;

    let top = (-pz0).rem_euclid(stride as i32);
    let left = (-px0).rem_euclid(stride as i32);
    let start_z = (pz0 + top) / stride as i32;
    let start_x = (px0 + left) / stride as i32;
    for (pz, bz) in (start_z..).zip((top..16).step_by(stride)) {
        if pz < 0 || pz >= h as i32 {
            continue;
        }
        let z = pz as usize;
        for (px, bx) in (start_x..).zip((left..16).step_by(stride)) {
            if px < 0 || px >= w as i32 {
                continue;
            }
            let index = z * w + px as usize;
            let scanned = scanner.at(bx as usize, bz as usize);

            buffers.record(index, &scanned, options, view);
        }
    }
}

/// Apply slope and altitude shading at the target resolution.
fn shade_pass(
    pixels: &mut [[u8; 4]],
    heights: &[i32],
    w: usize,
    h: usize,
    options: &RenderOptions,
) {
    if w == 0 || h == 0 {
        return;
    }
    let row = |z: usize| &heights[z * w..(z + 1) * w];
    for (z, scanline) in pixels.chunks_exact_mut(w).enumerate() {
        // A missing neighbor uses the current height. Edges take a
        // one-sided difference, interiors twice the two-sided difference.
        let north = row(z.saturating_sub(1));
        let center = row(z);
        let south = row((z + 1).min(h - 1));
        let z_scale = if z == 0 || z + 1 == h { 1 } else { 2 };
        let shade = |x: usize, pixel: &mut [u8; 4], dx: i32| {
            if pixel[3] != PENDING_SHADE {
                return;
            }
            let dz = (south[x] - north[x]) * z_scale;
            let slope = (dx + dz).clamp(-8, 8);
            // The altitude contribution is 3/8 of a color step per block.
            // Keep eighths until after adding the slope so that negative
            // and positive fractions truncate together toward zero.
            let amount = if options.altitude_shading {
                let altitude = ((center[x] - 64) * 3).clamp(-256, 768);
                (slope * 64 + altitude) / 8
            } else {
                slope * 8
            };
            let adjust = |c: u8| (i16::from(c) + amount as i16).clamp(0, 255) as u8;
            *pixel = [adjust(pixel[0]), adjust(pixel[1]), adjust(pixel[2]), OPAQUE];
        };
        if w == 1 {
            shade(0, &mut scanline[0], 0);
            continue;
        }
        shade(0, &mut scanline[0], center[1] - center[0]);
        for x in 1..w - 1 {
            shade(x, &mut scanline[x], (center[x + 1] - center[x - 1]) * 2);
        }
        shade(w - 1, &mut scanline[w - 1], center[w - 1] - center[w - 2]);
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
    fn black_pixels_stay_opaque_beside_empty_columns() {
        let options = RenderOptions::default();
        let mut buffers = Buffers::new(2, 2, 0, 0, &options);
        // A shadow clamped to black, an empty column, a blend rounded down
        // to black, and a black surface at sea level on flat terrain.
        for (index, surface, floor, color) in
            [(0, 72, 72, 0x010101), (2, 64, 63, 0x010101), (3, 64, 64, 0)]
        {
            let scanned = column::ScannedColumn {
                surface_y: Some(surface),
                water_y: surface,
                terrain_y: floor,
                surface_color: color,
                ..Default::default()
            };
            buffers.record(index, &scanned, &options, VerticalView::Surface);
        }
        // Hold the transparent neighbor at sea level to isolate the
        // alpha behavior from the slope of the lower-right pixel.
        buffers.heights[1] = 64;
        buffers.shade(2, 2, &options);
        let black = [0, 0, 0, OPAQUE];
        assert_eq!(buffers.pixels, [black, [0; 4], black, black]);
    }

    #[test]
    fn water_blends_before_sampling_and_contributes_height_to_neighbor_shading() {
        for shading in [false, true] {
            let options = RenderOptions {
                shading,
                altitude_shading: false,
                ..RenderOptions::default()
            };
            let mut grid = Buffers::new(4, 2, 0, 0, &options);
            let dry = column::ScannedColumn {
                surface_y: Some(63),
                water_y: 63,
                terrain_y: 63,
                surface_color: 0x404040,
                ..Default::default()
            };
            let water = column::ScannedColumn {
                surface_y: Some(65),
                water_y: 65,
                terrain_y: 45,
                surface_color: 0x4080C0,
                floor_color: 0xC08040,
                ..Default::default()
            };
            grid.record(0, &dry, &options, VerticalView::Surface);
            grid.record(2, &water, &options, VerticalView::Surface);
            assert_eq!(grid.heights.len(), if shading { 8 } else { 0 });
            let small = grid.sample(4, 2, 2, &options);
            let result = finish(small, 2, 1, &options, Vec::new());
            let land = if shading { 80 } else { 64 };
            assert_eq!(result.pixels, [land, land, land, 255, 96, 128, 160, 255]);
        }
    }

    #[test]
    fn finished_tile_reuses_the_same_pixel_allocation() {
        let options = RenderOptions::default();
        let grid = Buffers::new(512, 512, 0, 0, &options);
        let start = grid.pixels.as_ptr().cast::<u8>();
        let bytes = std::mem::size_of_val(grid.pixels.as_slice())
            + std::mem::size_of_val(grid.heights.as_slice());
        assert_eq!(bytes, 2 * 1024 * 1024);
        let image = finish(grid, 512, 512, &options, Vec::new());
        assert_eq!(image.pixels.as_ptr(), start);
        assert!(image.pixels.iter().all(|v| *v == 0));
    }

    #[test]
    fn streamed_mapping_follows_chunk_version_in_any_order() {
        let options = RenderOptions {
            shading: false,
            water: false,
            ..RenderOptions::default()
        };
        for order in [[0, 1, 2], [2, 1, 0]] {
            let mut chunks = Vec::new();
            let images = render_streamed_recording(
                5141,
                &RenderRequest::new(24, 8, 48, 16),
                &options,
                VerticalView::Surface,
                &[1, 16],
                order.map(|x| (x, 0)),
                |x, _, raw| {
                    raw.extend([10, 0, 0]);
                    if x != 2 {
                        raw.extend(b"\x03\0\x0bDataVersion");
                        raw.extend(if x == 0 { 5023_i32 } else { 5141_i32 }.to_be_bytes());
                    }
                    for key in ["xPos", "yPos", "zPos"] {
                        raw.extend(b"\x03\0\x04");
                        raw.extend(key.as_bytes());
                        raw.extend([0; 4]);
                    }
                    raw.extend(b"\x09\0\x08sections\x0a\0\0\0\x01\x01\0\x01Y\0");
                    raw.extend(b"\x0a\0\x0cblock_states\x09\0\x07palette\x08\0\0\0\x01");
                    let block = b"minecraft:chiseled_soulshale";
                    raw.extend((block.len() as u16).to_be_bytes());
                    raw.extend(block);
                    raw.extend([0, 0, 0]);
                    Ok(true)
                },
                |_, _, e| Err(e),
                |c| chunks.push(c),
            )
            .unwrap();
            assert_eq!(chunks.len(), 3);
            assert!(chunks.iter().all(|c| c.heap_bytes() > 0));
            let request = RenderRequest::new(24, 8, 48, 16);
            let again = render_prepared(
                &request,
                &options,
                VerticalView::Layer(0),
                &[1, 16],
                &chunks,
            )
            .unwrap();
            for (first, second) in images.iter().zip(again) {
                assert_eq!(first.unknown_blocks, second.unknown_blocks);
                assert_eq!(first.pixels, second.pixels);
            }
            assert!(
                render_prepared(&request, &options, VerticalView::Surface, &[3], &chunks).is_err()
            );
            assert!(render_prepared(
                &RenderRequest::new(8, 8, 16, 16),
                &options,
                VerticalView::Surface,
                &[1],
                &chunks
            )
            .is_err());
            // Unknown to 26.3, present in 26.4.1, fallback when absent.
            let colors = [[255u8; 4], [33, 78, 78, 255], [33, 78, 78, 255]];
            assert_eq!(images[1].pixels, colors.concat());
            for (x, pixel) in colors.into_iter().enumerate() {
                assert_eq!(&images[0].pixels[x * 64..x * 64 + 4], &pixel);
            }
            assert_eq!(images[0].unknown_blocks, ["minecraft:chiseled_soulshale"]);
        }
    }

    #[test]
    fn streamed_coordinates_follow_storage_order_and_reject_unrelated_chunks() {
        let request = RenderRequest::new(0, 0, 32, 32);
        let options = RenderOptions::default();
        let order = [(0, 0), (-1, -1), (0, -1)];
        let mut visited = vec![];
        let images = render_streamed_in_order(
            3337,
            &request,
            &options,
            VerticalView::Surface,
            &[1, 16],
            order,
            |x, z, _| {
                visited.push((x, z));
                Ok(false)
            },
        )
        .unwrap();
        assert_eq!(visited, order);
        assert_eq!(images[1].pixels, vec![0; 16]);
        assert!(render_streamed_in_order(
            3337,
            &request,
            &options,
            VerticalView::Surface,
            &[1],
            [(1, 0)],
            |_, _, _| unreachable!()
        )
        .is_err());
        assert_eq!(
            chunk_coordinates(&request).collect::<Vec<_>>(),
            [(-1, -1), (0, -1), (-1, 0), (0, 0)]
        );
    }

    #[test]
    fn chunk_errors_can_be_reported_without_hiding_adjacent_chunks() {
        let request = RenderRequest::new(0, 0, 32, 32);
        let order = [(0, -1), (-1, 0), (0, 0), (-1, -1)];
        let mut visited = Vec::new();
        let mut errors = Vec::new();
        let images = render_streamed_with_errors(
            3337,
            &request,
            &RenderOptions::default(),
            VerticalView::Surface,
            &[1, 16],
            order,
            |x, z, raw| {
                visited.push((x, z));
                match (x, z) {
                    (0, -1) => Err(WorldError::Region("bad compression".into())),
                    (-1, 0) => {
                        raw.push(10);
                        Ok(true)
                    }
                    (0, 0) => Ok(false),
                    _ => {
                        raw.extend([10, 0, 0, 0]);
                        Ok(true)
                    }
                }
            },
            |x, z, err| {
                errors.push((x, z, err));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(visited, order);
        assert!(matches!(
            errors.as_slice(),
            [(0, -1, WorldError::Region(_)), (-1, 0, WorldError::Nbt(_))]
        ));
        assert_eq!(images[1].pixels, vec![0; 16]);
        let strict = render_streamed_in_order(
            3337,
            &request,
            &RenderOptions::default(),
            VerticalView::Surface,
            &[1],
            order,
            |_, _, raw| {
                raw.push(10);
                Ok(true)
            },
        );
        assert!(matches!(strict, Err(WorldError::Nbt(_))));
        let outside = render_streamed_with_errors(
            3337,
            &request,
            &RenderOptions::default(),
            VerticalView::Surface,
            &[1],
            [(1, 0)],
            |_, _, _| unreachable!(),
            |_, _, _| unreachable!(),
        );
        assert!(matches!(outside, Err(WorldError::InvalidArgument(_))));
    }

    #[test]
    fn streamed_levels_validate_and_sample_before_shading() {
        let request = RenderRequest::new(1, -1, 64, 32);
        let options = RenderOptions::default();
        let render = |levels: &[usize]| {
            render_streamed_levels(
                3337,
                &request,
                &options,
                VerticalView::Surface,
                levels,
                |_, _, _| Ok(false),
            )
        };
        for bad in [&[][..], &[0], &[1, 3], &[2, 1], &[2, 2], &[64]] {
            assert!(render(bad).is_err());
        }
        let levels = render(&[2, 4, 16, 32]).unwrap();
        assert_eq!(
            levels
                .iter()
                .map(|l| (l.width, l.height))
                .collect::<Vec<_>>(),
            [(32, 16), (16, 8), (4, 2), (2, 1)]
        );
        let mut fine = Buffers::new(4, 2, 0, 0, &options);
        fine.pixels.fill(rgba(0x404040, PENDING_SHADE));
        fine.heights = vec![64, 50, 65, 50, 64, 50, 65, 50];
        let image = finish(fine.sample(4, 2, 2, &options), 2, 1, &options, Vec::new());
        assert_eq!(image.pixels, [72, 72, 72, 255, 72, 72, 72, 255]);
    }

    #[test]
    fn opaque_water_keeps_slope_shading_without_allocating_floor_data() {
        for shading in [true, false] {
            let options = RenderOptions {
                water: false,
                shading,
                altitude_shading: false,
                columns: false,
            };
            let mut grid = Buffers::new(4, 2, 0, 0, &options);
            grid.pixels
                .fill(rgba(0x404040, if shading { PENDING_SHADE } else { OPAQUE }));
            if shading {
                grid.heights[2] = 1;
            } else {
                assert!(grid.heights.is_empty());
            }
            let mut small = grid.sample(4, 2, 2, &options);
            small.shade(2, 1, &options);
            let expected = if shading { 0x484848 } else { 0x404040 };
            assert_eq!(small.pixels, [rgba(expected, OPAQUE); 2]);
        }
    }

    #[test]
    fn light_offsets_match_the_float_rule_across_the_altitude_range() {
        let options = RenderOptions {
            altitude_shading: true,
            ..RenderOptions::default()
        };
        // Exercise every fractional step and both clamps, including the
        // extreme section indices accepted by Chunk::parse_modern.
        for y in (-32..=330).chain([-32768, 32783]) {
            for dx in -9..=9 {
                let other = (y + dx).clamp(-32768, 32783);
                let heights = [y, other];
                let slope = ((other - y) as f32).clamp(-8.0, 8.0);
                let altitude = ((y - 64) as f32 * 12.0 / 256.0).clamp(-4.0, 12.0);
                let offset = ((slope + altitude) * 8.0) as i32;
                let wet = [16, 24, 64, OPAQUE];
                let mut pixels = [[1, 103, 249, PENDING_SHADE], wet];
                shade_pass(&mut pixels, &heights, 2, 1, &options);
                assert_eq!(
                    pixels,
                    [rgba(shade_color(0x0167f9, offset), OPAQUE), wet],
                    "y={y} dx={dx}"
                );
            }
        }
    }

    #[test]
    fn slope_combines_both_axes_before_clamping() {
        let options = RenderOptions {
            altitude_shading: false,
            ..RenderOptions::default()
        };
        let heights = [64, 32783, 65, -32768, 64, 32783, 64, -32767, 65];
        let mut pixels = [rgba(0x404040, PENDING_SHADE); 9];
        pixels[1] = [0; 4];
        shade_pass(&mut pixels, &heights, 3, 3, &options);
        assert_eq!(pixels[1], [0; 4]);
        // Two steep slopes of opposite sign leave a difference of one
        // block. Interior pixels double it before applying eight steps.
        assert_eq!(pixels[4], rgba(0x505050, OPAQUE));
        assert_eq!(pixels[0], rgba(0, OPAQUE));
        assert_eq!(pixels[8], rgba(0x808080, OPAQUE));
    }

    #[test]
    fn shade_single_axis_uses_only_available_neighbors() {
        let options = RenderOptions {
            altitude_shading: false,
            ..RenderOptions::default()
        };
        for (width, height) in [(3, 1), (1, 3), (1, 1)] {
            let count = width * height;
            let heights = &[64, 65, 66][..count];
            let mut surface = vec![rgba(0x404040, PENDING_SHADE); count];
            shade_pass(&mut surface, heights, width, height, &options);
            if count == 1 {
                assert_eq!(surface, [rgba(0x404040, OPAQUE)]);
            } else {
                assert_eq!(
                    surface,
                    [
                        rgba(0x484848, OPAQUE),
                        rgba(0x606060, OPAQUE),
                        rgba(0x484848, OPAQUE)
                    ]
                );
            }
        }
    }
}
