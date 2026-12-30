//! Per-column world data: what each block column contains, independent of how
//! it ends up colored.
//!
//! Rendering already has to walk every column top-down to find the block that
//! colors it. [`scan`] is that walk, and it reports more than a color: the
//! surface/floor heights, the height map value (transparent blocks included),
//! the water column depth and the biome. The renderer takes the colors from it,
//! and [`ColumnData`] / [`crate::WorldMap::column`] expose the rest.

use std::collections::HashMap;

use crate::chunk::{BiomeRef, BlockRef, BlockState, Chunk};
use crate::color::{apply_tint, BiomeDef, BlockDef, ColorTable, TintKind, UNKNOWN_BIOME};
use crate::VerticalView;

/// Block ids that hold nothing. Pre-flattening worlds store the numeric block
/// id 0 instead, which [`scan`] checks separately.
const AIR_BLOCKS: &[&str] = &["minecraft:air", "minecraft:cave_air", "minecraft:void_air"];

/// Sentinel for "no block at this height" inside a [`ColumnRecord`].
const NO_HEIGHT: i32 = i32::MIN;
/// Sentinel column-palette index for "no biome / no block".
const NO_INDEX: u16 = u16::MAX;
/// Sentinel numeric biome id for "no biome" (1.9-1.17 worlds).
const NO_LEGACY_BIOME: u8 = u8::MAX;

/// The facts of one block column, from one top-down scan.
///
/// This is the single place that decides which block colors a column, where
/// the water surface is and which height it has; [`crate::render`] turns the
/// colors into pixels and [`ColumnData`] keeps the rest.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScannedColumn<'a> {
    /// Highest y holding any non-air block, transparent blocks included.
    pub top_y: Option<i32>,
    /// y of the block that colors the column (the water surface for a column
    /// rendered as water).
    pub surface_y: Option<i32>,
    /// y of the solid block under any water; equal to `surface_y` on dry land.
    pub floor_y: Option<i32>,
    /// Water blocks above the floor (`0` on dry land).
    pub water_depth: u16,
    /// Whether the surface pixel is water.
    pub water: bool,
    /// Surface color, `0` when the column renders as empty air. Water columns
    /// are reported with their water color.
    pub surface_color: u32,
    /// Color of the surface block itself, before any water handling. This is
    /// what the renderer draws when water rendering is turned off (a water
    /// block is not transparent, so it still shows its own color).
    pub block_color: u32,
    /// Color of the terrain under any water, `0` when there is no floor in
    /// range (all water down to the bottom section).
    pub floor_color: u32,
    /// Water height used by the shading pass (equals `surface_y` when water).
    pub water_y: i32,
    /// Terrain height used by the shading pass.
    pub terrain_y: i32,
    /// Surface palette entry (1.13+ worlds).
    pub block: Option<&'a BlockState>,
    /// Surface biome name (1.18+ worlds).
    pub biome: Option<&'a str>,
    /// Surface biome numeric id (1.9-1.17 worlds).
    pub legacy_biome: Option<u8>,
    /// Surface `(block_id << 4) | data` (1.9-1.12 worlds).
    pub legacy_block: Option<u16>,
}

/// Scans the column at chunk-local `(bx, bz)` top-down.
///
/// `defs` holds the resolved palette colors of the chunk's sections (see
/// [`crate::RegionCache::chunk_resolved`]); the scan matches the renderer's
/// water handling exactly, including how it measures water depth for the
/// shading pass.
pub(crate) fn scan<'a>(
    chunk: &'a Chunk,
    defs: &[Vec<BlockDef>],
    table: &ColorTable,
    bx: usize,
    bz: usize,
) -> ScannedColumn<'a> {
    Scanner::new(
        chunk,
        defs,
        table,
        VerticalView::Surface,
        &crate::RenderOptions {
            columns: true,
            ..Default::default()
        },
    )
    .at(bx, bz)
}

// Four bits per block allow one bit per palette entry in each mask.
// A column only needs the next visible block, the next dry block under
// water, or (for caves) an opening below a roof. An invalid index is
// absent from all masks and cannot open a cave.
#[derive(Clone, Copy, Default)]
struct Candidates {
    visible: u16,
    dry: u16,
    opening: u16,
}

impl Candidates {
    fn new(palette: &[BlockDef], caves: bool) -> Self {
        let mut masks = Self::default();
        for (id, def) in palette.iter().enumerate() {
            let bit = 1 << id;
            if def.transparent || (caves && def.foliage) {
                masks.opening |= bit;
            } else {
                masks.visible |= bit;
                if !def.water {
                    masks.dry |= bit;
                }
            }
        }
        masks
    }

    #[inline]
    fn next(
        self,
        data: &[u64],
        x: usize,
        z: usize,
        end: &mut usize,
        opening: bool,
        underwater: bool,
    ) -> Option<(usize, usize)> {
        let mask = if opening {
            self.opening
        } else if underwater {
            self.dry
        } else {
            self.visible
        };
        if mask == 0 {
            return None;
        }
        let shift = x * 4;
        while *end > 0 {
            *end -= 1;
            let id = ((data[*end * 16 + z] >> shift) & 15) as usize;
            if mask & (1 << id) != 0 {
                return Some((*end, id));
            }
        }
        None
    }
}

/// Shared bounds and rendering settings for every column in one chunk.
pub(crate) struct Scanner<'a, 'b> {
    chunk: &'a Chunk,
    defs: &'b [Vec<BlockDef>],
    table: &'b ColorTable,
    view: VerticalView,
    end: usize,
    row_top: [u8; 16],
    candidates: [Option<Candidates>; 24],
    packed: bool,
    columns: bool,
    floor: bool,
    last_biome: Option<(&'a str, BiomeDef)>,
}

impl<'a, 'b> Scanner<'a, 'b> {
    pub(crate) fn new(
        chunk: &'a Chunk,
        defs: &'b [Vec<BlockDef>],
        table: &'b ColorTable,
        view: VerticalView,
        options: &crate::RenderOptions,
    ) -> Self {
        // A transparent roof can still contribute to top_y in the column API.
        // For pixels, discard only leading empty space. Interior gaps matter
        // for caves and blocks below water can still affect the floor color.
        let end = if options.columns {
            chunk.sections.len()
        } else {
            chunk
                .sections
                .iter()
                .enumerate()
                .rfind(|(i, section)| {
                    let base = section.y * 16;
                    let in_view = match view {
                        VerticalView::Surface => true,
                        VerticalView::Below(y) | VerticalView::Caves(y) => base <= y,
                        VerticalView::Layer(y) => (base..=base + 15).contains(&y),
                    };
                    in_view
                        && (!section.blocks.is_empty()
                            || defs
                                .get(*i)
                                .is_some_and(|palette| palette.iter().any(|b| !b.transparent)))
                })
                .map_or(0, |(i, _)| i + 1)
        };
        Self {
            chunk,
            defs,
            table,
            view,
            end,
            row_top: [15; 16],
            candidates: [None; 24],
            packed: false,
            columns: options.columns,
            floor: options.columns || options.water,
            last_biome: None,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.end == 0
    }

    /// Only prepare palette masks for dense pixel scans. Keep the stack
    /// bounded to a standard 384-block dimension. Deeper sections of
    /// custom worlds continue through the general decoder.
    pub(crate) fn prepare_pixels(&mut self) {
        if self.columns || matches!(self.view, VerticalView::Layer(_)) {
            return;
        }
        self.skip_clear_rows();
        let caves = matches!(self.view, VerticalView::Caves(_));
        for (slot, i) in self.candidates.iter_mut().zip((0..self.end).rev()) {
            let section = &self.chunk.sections[i];
            let Some(palette) = self.defs.get(i) else {
                continue;
            };
            if section.blocks.is_empty()
                && section.block_data.len() == 256
                && (1..=16).contains(&palette.len())
                && palette.len() == section.block_palette.len()
            {
                self.packed = true;
                *slot = Some(Candidates::new(palette, caves));
            }
        }
    }

    // With four-bit palette indices each u64 covers an entire X row.
    // Bound all sixteen vertical scans with one comparison per layer of
    // clear sky. A single different nibble keeps that row for normal
    // scanning, including water, malformed indices and transparent roofs.
    fn skip_clear_rows(&mut self) {
        if !matches!(self.view, VerticalView::Surface | VerticalView::Below(_)) {
            return;
        }
        let Some(i) = self.end.checked_sub(1) else {
            return;
        };
        let section = &self.chunk.sections[i];
        if !section.blocks.is_empty() || section.block_data.len() != 256 {
            return;
        }
        let Some(palette) = self.defs.get(i) else {
            return;
        };
        let Some(clear) = palette.iter().take(16).position(|d| d.transparent) else {
            return;
        };
        let repeated = clear as u64 * 0x1111_1111_1111_1111;
        for (z, top) in self.row_top.iter_mut().enumerate() {
            while *top > 0 && section.block_data[usize::from(*top) * 16 + z] == repeated {
                *top -= 1;
            }
        }
    }

    // Adjacent columns usually share a biome. Reuse its tint without
    // searching the version-specific name table again for each pixel.
    fn biome_def(&mut self, biome: Option<BiomeRef<'a>>) -> BiomeDef {
        match biome {
            Some(BiomeRef::Palette(name)) => match self.last_biome {
                Some((last, def)) if last == name => def,
                _ => {
                    let def = self.table.biome(self.table.resolve_biome(name));
                    self.last_biome = Some((name, def));
                    def
                }
            },
            Some(BiomeRef::LegacyId(id)) => self.table.legacy_biome(id),
            // Java uses slot zero when Level.Biomes is missing. Only
            // supply its tint, leaving the reported biome absent.
            None if self.table.legacy_biomes.is_some() => self.table.legacy_biome(0),
            None => self.table.biome(UNKNOWN_BIOME),
        }
    }

    // Specialize the pixel loop so sparse samples, old chunks and layer
    // views never look up a mask. Inlining lets the renderer elide unused
    // metadata in the returned column when rendering pixels alone.
    #[inline(always)]
    pub(crate) fn at(&mut self, bx: usize, bz: usize) -> ScannedColumn<'a> {
        if self.columns {
            self.scan::<true, false>(bx, bz)
        } else if self.packed {
            self.scan::<false, true>(bx, bz)
        } else {
            self.scan::<false, false>(bx, bz)
        }
    }

    #[inline(always)]
    fn scan<const COLUMNS: bool, const PACKED: bool>(
        &mut self,
        bx: usize,
        bz: usize,
    ) -> ScannedColumn<'a> {
        let Self {
            chunk,
            defs,
            table,
            view,
            ..
        } = *self;
        let mut roof = false;
        let mut gap = false;
        let mut out = ScannedColumn::default();
        // Mirrors the renderer's `water_depth` flag: set once a water block has
        // been seen, so the surface color is taken from the first water block.
        let mut under_water = false;

        'sections: for (section_index, section) in
            chunk.sections[..self.end].iter().enumerate().rev()
        {
            if !chunk.section_has_content(section) {
                continue;
            }
            let section_defs = defs.get(section_index).map(Vec::as_slice).unwrap_or(&[]);

            let base = section.y * 16;
            let top = match view {
                VerticalView::Surface => 15,
                VerticalView::Below(max) | VerticalView::Caves(max) if max >= base => {
                    max.min(base + 15) - base
                }
                VerticalView::Layer(y) if (base..=base + 15).contains(&y) => y - base,
                _ => continue,
            } as usize;
            let top = if !COLUMNS && section_index + 1 == self.end {
                top.min(usize::from(self.row_top[bz]))
            } else {
                top
            };
            // A section without indices repeats palette entry zero. One visit
            // records the highest visible block, a cave gap or the water surface.
            let uniform = section.blocks.is_empty() && section.block_data.is_empty();
            let bottom = if uniform || matches!(view, VerticalView::Layer(_)) {
                top
            } else {
                0
            };
            let candidates = if PACKED {
                self.candidates
                    .get(self.end - 1 - section_index)
                    .copied()
                    .flatten()
            } else {
                None
            };
            let mut end = top + 1;
            while end > bottom {
                let (cy, reference, def) = if let Some(masks) = candidates {
                    let Some((cy, id)) = masks.next(
                        &section.block_data,
                        bx,
                        bz,
                        &mut end,
                        roof && !gap,
                        under_water,
                    ) else {
                        break;
                    };
                    (
                        cy,
                        BlockRef::Palette(id, &section.block_palette[id]),
                        section_defs[id],
                    )
                } else {
                    end -= 1;
                    let cy = end;
                    let Some(reference) = chunk.block_ref(section, bx, cy, bz) else {
                        continue;
                    };
                    let def = match reference {
                        BlockRef::Palette(index, _) => match section_defs.get(index) {
                            Some(def) => *def,
                            None => continue,
                        },
                        BlockRef::Legacy(key) => table.resolve_legacy_block(key),
                    };
                    (cy, reference, def)
                };
                let y = section.y * 16 + cy as i32;

                if COLUMNS && out.top_y.is_none() && !is_air(reference) {
                    out.top_y = Some(y);
                }
                if matches!(view, VerticalView::Caves(_)) {
                    if def.transparent || def.foliage {
                        gap |= roof;
                        continue;
                    }
                    roof = true;
                    if !gap {
                        continue;
                    }
                }
                // Only the first water block contributes biome and color.
                if def.transparent || (def.water && under_water) {
                    continue;
                }

                let waterlogged = self.floor && is_waterlogged(reference);
                let need_tint = def.tint != TintKind::None || waterlogged;
                let biome = if COLUMNS || need_tint {
                    chunk.biome_ref(section, bx, cy, bz, y)
                } else {
                    None
                };
                let biome_def = if need_tint {
                    self.biome_def(biome)
                } else {
                    BiomeDef::default()
                };
                let color = resolve_color(&def, biome_def);

                if out.surface_y.is_none() {
                    out.surface_y = Some(y);
                    out.surface_color = color;
                    out.block_color = color;
                    out.water_y = y;
                    if !self.floor {
                        break 'sections;
                    }
                    if COLUMNS {
                        out.water = def.water || waterlogged;
                        match reference {
                            BlockRef::Palette(_, state) => out.block = Some(state),
                            BlockRef::Legacy(key) => out.legacy_block = Some(key),
                        }
                        match biome {
                            Some(BiomeRef::Palette(name)) => out.biome = Some(name),
                            Some(BiomeRef::LegacyId(id)) => out.legacy_biome = Some(id),
                            None => {}
                        }
                    }
                }

                if def.water {
                    under_water = true;
                    continue;
                }
                if waterlogged {
                    out.surface_color = water_color(table, biome_def);
                    out.water = true;
                    out.floor_color = color;
                    out.floor_y = Some(y);
                    out.water_y = y;
                    out.terrain_y = y - 1;
                    out.water_depth = out.surface_y.map_or(0, |surface| depth(surface - y));
                    break 'sections;
                }
                out.floor_color = color;
                out.floor_y = Some(y);
                out.terrain_y = y;
                out.water_depth = match out.surface_y {
                    Some(surface) if under_water => depth(surface - y),
                    _ => 0,
                };
                break 'sections;
            }
        }

        out
    }
}

/// Blocks of water between two heights, saturating at `u16::MAX`.
fn depth(blocks: i32) -> u16 {
    blocks.clamp(0, u16::MAX as i32) as u16
}

/// Whether a block reference holds nothing.
fn is_air(reference: BlockRef<'_>) -> bool {
    match reference {
        BlockRef::Palette(_, state) => AIR_BLOCKS.contains(&state.name.as_str()),
        // Pre-flattening: block id 0 is air, the data nibble is irrelevant.
        BlockRef::Legacy(key) => key >> 4 == 0,
    }
}

/// Whether a block state is waterlogged (`waterlogged=true` property).
fn is_waterlogged(reference: BlockRef<'_>) -> bool {
    match reference {
        BlockRef::Palette(_, state) => state
            .properties
            .iter()
            .any(|(key, value)| key == "waterlogged" && value == "true"),
        BlockRef::Legacy(_) => false,
    }
}

/// Final color of a block after biome tinting.
fn resolve_color(block: &BlockDef, biome: BiomeDef) -> u32 {
    if block.tint == TintKind::None {
        block.color
    } else {
        apply_tint(block.color, biome.tint(block.tint))
    }
}

/// Color of a water surface for a given biome.
fn water_color(table: &ColorTable, biome: BiomeDef) -> u32 {
    resolve_color(&table.resolve_block("minecraft:water", &[]), biome)
}

/// The stored form of one column, interned into the palettes of a
/// [`ColumnData`] grid.
#[derive(Debug, Clone, Copy)]
struct ColumnRecord {
    top_y: i32,
    surface_y: i32,
    floor_y: i32,
    water_depth: u16,
    water: bool,
    biome: u16,
    legacy_biome: u8,
    block: u16,
    // ID 4095 with data 15 occupies 0xffff, so NO_INDEX is a valid legacy key.
    legacy_block: Option<u16>,
}

impl Default for ColumnRecord {
    fn default() -> ColumnRecord {
        ColumnRecord {
            top_y: NO_HEIGHT,
            surface_y: NO_HEIGHT,
            floor_y: NO_HEIGHT,
            water_depth: 0,
            water: false,
            biome: NO_INDEX,
            legacy_biome: NO_LEGACY_BIOME,
            block: NO_INDEX,
            legacy_block: None,
        }
    }
}

/// Per-column data for a rendered rectangle.
///
/// One entry per pixel of the rectangle the data was produced for: row-major,
/// the same rectangle and the same order as [`crate::RenderResult::pixels`],
/// with ([`ColumnData::origin_x`], [`ColumnData::origin_z`]) as its top-left
/// corner.
///
/// Column data is only collected when [`crate::RenderOptions::columns`] is set,
/// because it is not free: 24 bytes per column (24 MB for a 1024x1024 render).
/// Biome names and block states are interned into small per-render palettes, so
/// repeated biomes/blocks cost 2 bytes per column.
#[derive(Debug, Clone)]
pub struct ColumnData {
    origin_x: i32,
    origin_z: i32,
    width: usize,
    height: usize,
    records: Vec<ColumnRecord>,
    /// Distinct biome names in the rectangle, in the order first encountered.
    biomes: Vec<String>,
    biome_index: HashMap<String, u16>,
    /// Distinct surface block states, in the order first encountered.
    blocks: Vec<BlockState>,
    block_index: HashMap<BlockState, u16>,
}

impl ColumnData {
    /// Creates an all-empty grid covering `width` x `height` columns from
    /// `(origin_x, origin_z)`.
    pub(crate) fn new(origin_x: i32, origin_z: i32, width: usize, height: usize) -> ColumnData {
        ColumnData {
            origin_x,
            origin_z,
            width,
            height,
            records: vec![ColumnRecord::default(); width * height],
            biomes: Vec::new(),
            biome_index: HashMap::new(),
            blocks: Vec::new(),
            block_index: HashMap::new(),
        }
    }

    /// World-x of the leftmost column.
    pub fn origin_x(&self) -> i32 {
        self.origin_x
    }

    /// World-z of the topmost column.
    pub fn origin_z(&self) -> i32 {
        self.origin_z
    }

    /// Number of columns per row.
    pub fn width(&self) -> usize {
        self.width
    }

    /// Number of rows.
    pub fn height(&self) -> usize {
        self.height
    }

    /// The column at world position `(x, z)`, or `None` when it lies outside
    /// this grid. A column that is empty air is still returned (with
    /// [`Column::top_y`] `None`).
    pub fn column(&self, x: i32, z: i32) -> Option<Column<'_>> {
        let dx = i64::from(x) - i64::from(self.origin_x);
        let dz = i64::from(z) - i64::from(self.origin_z);
        if dx < 0 || dz < 0 || dx >= self.width as i64 || dz >= self.height as i64 {
            return None;
        }
        let index = dz as usize * self.width + dx as usize;
        Some(self.view(x, z, &self.records[index]))
    }

    /// Iterates every column row by row.
    pub fn columns(&self) -> impl Iterator<Item = Column<'_>> + '_ {
        let width = self.width;
        let origin_x = i64::from(self.origin_x);
        let origin_z = i64::from(self.origin_z);
        self.records.iter().enumerate().map(move |(index, record)| {
            let x = (origin_x + (index % width) as i64) as i32;
            let z = (origin_z + (index / width) as i64) as i32;
            self.view(x, z, record)
        })
    }

    /// The distinct biome names in the rectangle (1.18+ worlds), in the order
    /// they were first encountered. Pre-1.18 worlds store numeric biome ids
    /// instead, see [`Column::legacy_biome`].
    pub fn biomes(&self) -> &[String] {
        &self.biomes
    }

    /// The distinct surface block states in the rectangle (1.13+ worlds), in
    /// the order they were first encountered.
    pub fn blocks(&self) -> &[BlockState] {
        &self.blocks
    }

    /// Records the scan of the column at `index` (row-major, as in
    /// [`crate::RenderResult::pixels`]).
    pub(crate) fn set(&mut self, index: usize, scanned: &ScannedColumn<'_>) {
        let biome = match scanned.biome {
            Some(name) => self.intern_biome(name),
            None => NO_INDEX,
        };
        let block = match scanned.block {
            Some(state) => self.intern_block(state),
            None => NO_INDEX,
        };
        self.records[index] = ColumnRecord {
            top_y: scanned.top_y.unwrap_or(NO_HEIGHT),
            surface_y: scanned.surface_y.unwrap_or(NO_HEIGHT),
            floor_y: scanned.floor_y.unwrap_or(NO_HEIGHT),
            water_depth: scanned.water_depth,
            water: scanned.water,
            biome,
            legacy_biome: scanned.legacy_biome.unwrap_or(NO_LEGACY_BIOME),
            block,
            legacy_block: scanned.legacy_block,
        };
    }

    fn view(&self, x: i32, z: i32, record: &ColumnRecord) -> Column<'_> {
        Column {
            x,
            z,
            top_y: height(record.top_y),
            surface_y: height(record.surface_y),
            floor_y: height(record.floor_y),
            water_depth: record.water_depth,
            water: record.water,
            biome: self.biomes.get(record.biome as usize).map(String::as_str),
            legacy_biome: legacy_biome(record.legacy_biome),
            block: self.blocks.get(record.block as usize),
            legacy_block: record.legacy_block,
        }
    }

    fn intern_biome(&mut self, name: &str) -> u16 {
        if let Some(&index) = self.biome_index.get(name) {
            return index;
        }
        if self.biomes.len() >= NO_INDEX as usize {
            return NO_INDEX;
        }
        let index = self.biomes.len() as u16;
        self.biomes.push(name.to_string());
        self.biome_index.insert(name.to_string(), index);
        index
    }

    fn intern_block(&mut self, state: &BlockState) -> u16 {
        if let Some(&index) = self.block_index.get(state) {
            return index;
        }
        if self.blocks.len() >= NO_INDEX as usize {
            return NO_INDEX;
        }
        let index = self.blocks.len() as u16;
        self.blocks.push(state.clone());
        self.block_index.insert(state.clone(), index);
        index
    }
}

fn height(value: i32) -> Option<i32> {
    if value == NO_HEIGHT {
        None
    } else {
        Some(value)
    }
}

fn legacy_biome(value: u8) -> Option<u8> {
    if value == NO_LEGACY_BIOME {
        None
    } else {
        Some(value)
    }
}

/// One column of a [`ColumnData`] grid, or of a single-position query.
///
/// All heights are world block coordinates. `top_y` is the height map value
/// (highest non-air block, transparent blocks like glass and leaves included);
/// `surface_y` is the block whose color the map shows, so on water it is the
/// water surface; `floor_y` is the terrain under the water.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Column<'a> {
    /// World x of this column.
    pub x: i32,
    /// World z of this column.
    pub z: i32,
    /// Highest y holding any non-air block, transparent blocks included.
    /// `None` when the column is empty air.
    pub top_y: Option<i32>,
    /// y of the block that colors the column (water surface for water
    /// columns). `None` when the column renders as empty air.
    pub surface_y: Option<i32>,
    /// y of the terrain top under any water; equal to `surface_y` on dry land.
    pub floor_y: Option<i32>,
    /// Water blocks above the floor, `0` on dry land.
    pub water_depth: u16,
    /// Whether the surface is water (a water block or a waterlogged block).
    pub water: bool,
    /// Biome name at the surface, e.g. `"minecraft:plains"` (1.18+ worlds).
    pub biome: Option<&'a str>,
    /// Numeric biome id at the surface (1.9-1.17 worlds, which store ids
    /// instead of names).
    pub legacy_biome: Option<u8>,
    /// Surface block state, e.g. `minecraft:oak_stairs[facing=north]`
    /// (1.13+ worlds).
    pub block: Option<&'a BlockState>,
    /// Surface block as a pre-flattening key `(block_id << 4) | data`
    /// (1.9-1.12 worlds, which store ids instead of names).
    pub legacy_block: Option<u16>,
}

/// A single column, owned: what [`crate::WorldMap::column`] returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnInfo {
    /// World x of this column.
    pub x: i32,
    /// World z of this column.
    pub z: i32,
    /// Highest y holding any non-air block, transparent blocks included.
    pub top_y: Option<i32>,
    /// y of the block that colors the column (water surface for water
    /// columns).
    pub surface_y: Option<i32>,
    /// y of the terrain top under any water; equal to `surface_y` on dry land.
    pub floor_y: Option<i32>,
    /// Water blocks above the floor, `0` on dry land.
    pub water_depth: u16,
    /// Whether the surface is water (a water block or a waterlogged block).
    pub water: bool,
    /// Biome name at the surface (1.18+ worlds).
    pub biome: Option<String>,
    /// Numeric biome id at the surface (1.9-1.17 worlds).
    pub legacy_biome: Option<u8>,
    /// Surface block state (1.13+ worlds).
    pub block: Option<BlockState>,
    /// Surface block as a pre-flattening key `(block_id << 4) | data`
    /// (1.9-1.12 worlds).
    pub legacy_block: Option<u16>,
}

impl ColumnInfo {
    /// Builds the owned form of a scan at world position `(x, z)`.
    pub(crate) fn from_scan(x: i32, z: i32, scanned: &ScannedColumn<'_>) -> ColumnInfo {
        ColumnInfo {
            x,
            z,
            top_y: scanned.top_y,
            surface_y: scanned.surface_y,
            floor_y: scanned.floor_y,
            water_depth: scanned.water_depth,
            water: scanned.water,
            biome: scanned.biome.map(str::to_string),
            legacy_biome: scanned.legacy_biome,
            block: scanned.block.cloned(),
            legacy_block: scanned.legacy_block,
        }
    }
}

impl From<Column<'_>> for ColumnInfo {
    fn from(column: Column<'_>) -> ColumnInfo {
        ColumnInfo {
            x: column.x,
            z: column.z,
            top_y: column.top_y,
            surface_y: column.surface_y,
            floor_y: column.floor_y,
            water_depth: column.water_depth,
            water: column.water,
            biome: column.biome.map(str::to_string),
            legacy_biome: column.legacy_biome,
            block: column.block.cloned(),
            legacy_block: column.legacy_block,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::{Chunk, ChunkFormat, LegacyBiomes, Section};
    use crate::color::StateColors;

    fn state(name: &str) -> BlockState {
        BlockState {
            name: name.to_string(),
            properties: Vec::new(),
        }
    }

    fn def(color: u32, tint: TintKind, transparent: bool, water: bool) -> BlockDef {
        BlockDef {
            color,
            tint,
            transparent,
            water,
            foliage: false,
        }
    }

    /// A small table with the handful of blocks and one biome the tests use.
    fn table() -> ColorTable {
        let mut blocks = HashMap::new();
        for (name, block) in [
            ("minecraft:air", def(0, TintKind::None, true, false)),
            (
                "minecraft:grass_block",
                def(0x939393, TintKind::Grass, false, false),
            ),
            (
                "minecraft:stone",
                def(0x7f7f7f, TintKind::None, false, false),
            ),
            (
                "minecraft:sand",
                def(0xdbd3a0, TintKind::None, false, false),
            ),
            (
                "minecraft:water",
                def(0xffffff, TintKind::Water, false, true),
            ),
            (
                "minecraft:glass",
                def(0xffffff, TintKind::None, true, false),
            ),
            (
                "minecraft:oak_stairs",
                def(0x9c7f4f, TintKind::None, false, false),
            ),
        ] {
            blocks.insert(name.to_string(), StateColors::Single(block));
        }
        ColorTable {
            blocks: blocks.into(),
            biomes: vec![(
                "minecraft:plains".to_string(),
                BiomeDef {
                    grass: 0x91bd59,
                    foliage: 0x77ab2f,
                    water: 0x3f76e4,
                    dry_foliage: 0,
                },
            )],
            legacy_biomes: None,
            legacy_blocks: None,
            id: ColorTable::next_id(),
        }
    }

    /// A pre-flattening table: numeric ids for blocks and biomes.
    fn legacy_table() -> ColorTable {
        ColorTable::load_pre_flattening("0;0;000000\n1;0;7f7f7f", "2;bfb755;aea42a;3f76e4").unwrap()
    }

    /// Builds a 1.18+ section with a small palette (4 bits per index) and
    /// fills it from `block_at(x, y, z)`.
    fn section(
        y: i32,
        palette: &[BlockState],
        block_at: impl Fn(usize, usize, usize) -> u64,
    ) -> Section {
        let mut data = vec![0u64; 256];
        for by in 0..16 {
            for bz in 0..16 {
                for bx in 0..16 {
                    let index = by * 256 + bz * 16 + bx;
                    data[index / 16] |= block_at(bx, by, bz) << ((index % 16) * 4);
                }
            }
        }
        Section {
            y,
            block_palette: palette.to_vec(),
            block_data: data,
            // A single-entry biome palette needs no packed data.
            biome_palette: vec!["minecraft:plains".to_string()],
            biome_data: Vec::new(),
            blocks: Vec::new(),
            data: Vec::new(),
            add: None,
        }
    }

    fn chunk(sections: Vec<Section>) -> Chunk {
        let y_min = sections.first().map(|s| s.y).unwrap_or(0);
        Chunk {
            x: 0,
            z: 0,
            y_min,
            sections,
            format: ChunkFormat::Modern,
            legacy_biomes: None,
        }
    }

    /// Scans the column at local `(bx, bz)`, resolving palette colors the way
    /// the chunk cache does.
    fn scan_at<'a>(
        chunk: &'a Chunk,
        table: &ColorTable,
        bx: usize,
        bz: usize,
    ) -> ScannedColumn<'a> {
        let defs: Vec<Vec<BlockDef>> = chunk
            .sections
            .iter()
            .map(|section| {
                section
                    .block_palette
                    .iter()
                    .map(|state| {
                        let props: Vec<(&str, &str)> = state
                            .properties
                            .iter()
                            .map(|(k, v)| (k.as_str(), v.as_str()))
                            .collect();
                        table.resolve_block(&state.name, &props)
                    })
                    .collect()
            })
            .collect();
        scan(chunk, &defs, table, bx, bz)
    }

    #[test]
    fn single_state_sections_match_explicit_indices_across_views() {
        use crate::VerticalView::*;
        let table = table();
        let mut sections = Vec::new();
        for (i, name) in ["sand", "water", "water", "air", "stone", "glass", "air"]
            .iter()
            .enumerate()
        {
            sections.push(section(
                i as i32 - 3,
                &[state(&format!("minecraft:{name}"))],
                |_, _, _| 0,
            ));
        }
        let explicit = chunk(sections.clone());
        for section in &mut sections {
            section.block_data.clear();
        }
        let uniform = chunk(sections);
        let defs = crate::cache::resolve_sections(&explicit, &table);
        for y in (-50..=65).chain([i32::MIN, i32::MAX]) {
            for view in [Surface, Below(y), Caves(y), Layer(y)] {
                let options = crate::RenderOptions {
                    columns: true,
                    ..Default::default()
                };
                assert_eq!(
                    Scanner::new(&explicit, &defs, &table, view, &options).at(11, 15),
                    Scanner::new(&uniform, &defs, &table, view, &options).at(11, 15),
                    "{view:?}"
                );
            }
        }
    }

    #[test]
    fn packed_pixels_match_general_scan_across_section_boundaries() {
        use crate::VerticalView::*;
        let table = table();
        let mut stairs = state("minecraft:oak_stairs");
        stairs
            .properties
            .push(("waterlogged".into(), "true".into()));
        let mut palette = vec![
            state("minecraft:stone"),
            state("minecraft:water"),
            state("minecraft:glass"),
            stairs,
            state("minecraft:grass_block"),
        ];
        let mut sections = vec![section(-2, &palette, |_, _, _| 0)];
        // Index 15 is missing here. It must not count as a cave opening.
        sections.push(section(-1, &palette, |x, y, z| match x {
            0 => 15,
            1 => 1,
            2 => 4,
            _ if y > z => 2,
            _ => (x % 5) as u64,
        }));
        palette.resize(16, state("minecraft:air"));
        sections.push(section(0, &palette, |x, y, z| match x {
            0..=2 => 0,
            3 => 1,
            _ if y > z => 15,
            _ => ((x * 7 + y * 3 + z) % 5) as u64,
        }));
        let chunk = chunk(sections);
        let mut defs = crate::cache::resolve_sections(&chunk, &table);
        for palette in &mut defs {
            palette[4].foliage = true;
        }
        for view in [Surface, Below(7), Below(-1), Caves(15), Caves(6), Caves(-3)] {
            for water in [true, false] {
                let options = crate::RenderOptions {
                    columns: false,
                    water,
                    ..Default::default()
                };
                let mut plain = Scanner::new(&chunk, &defs, &table, view, &options);
                let mut packed = Scanner::new(&chunk, &defs, &table, view, &options);
                packed.prepare_pixels();
                assert!(packed.packed);
                for z in 0..16 {
                    for x in 0..16 {
                        assert_eq!(
                            packed.at(x, z),
                            plain.at(x, z),
                            "{view:?} water={water} at {x},{z}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn packed_scan_continues_through_wider_and_deeper_sections() {
        let table = table();
        let mut sections = vec![section(-26, &[state("minecraft:stone")], |_, _, _| 0)];
        for y in -25..0 {
            sections.push(section(y, &[state("minecraft:water")], |_, _, _| 0));
        }
        // Five-bit indices, with the first entry repeated at every position.
        sections[18]
            .block_palette
            .resize(17, state("minecraft:air"));
        sections[18].block_data = vec![0; 342];
        let chunk = chunk(sections);
        let defs = crate::cache::resolve_sections(&chunk, &table);
        let options = crate::RenderOptions {
            columns: false,
            water: true,
            ..Default::default()
        };
        let mut scanner = Scanner::new(&chunk, &defs, &table, VerticalView::Surface, &options);
        let expected = scanner.at(15, 15);
        assert_eq!(expected.floor_y, Some(-401));
        scanner.prepare_pixels();
        assert!(scanner.candidates[7].is_none());
        assert_eq!(scanner.at(15, 15), expected);
    }

    #[test]
    fn clear_rows_only_bound_the_first_section_of_pixel_scans() {
        use crate::VerticalView::*;
        let table = table();
        let ground = section(-1, &[state("minecraft:stone")], |_, _, _| 0);
        let sky = section(
            0,
            &[
                state("minecraft:stone"),
                state("minecraft:glass"),
                state("minecraft:water"),
            ],
            |x, y, z| {
                if x == 15 && y == z && z != 0 {
                    if z % 2 == 0 {
                        2
                    } else {
                        0
                    }
                } else {
                    1
                }
            },
        );
        let chunk = chunk(vec![ground, sky]);
        let defs = crate::cache::resolve_sections(&chunk, &table);
        for view in [Surface, Below(7), Layer(10), Caves(15)] {
            for columns in [false, true] {
                let options = crate::RenderOptions {
                    columns,
                    ..Default::default()
                };
                let mut reference = Scanner::new(&chunk, &defs, &table, view, &options);
                let mut bounded = Scanner::new(&chunk, &defs, &table, view, &options);
                bounded.prepare_pixels();
                let expected = if !columns && matches!(view, Surface | Below(_)) {
                    std::array::from_fn(|z| z as u8)
                } else {
                    [15; 16]
                };
                assert_eq!(bounded.row_top, expected);
                for z in 0..16 {
                    for x in 0..16 {
                        assert_eq!(bounded.at(x, z), reference.at(x, z), "{view:?} at {x},{z}");
                    }
                }
            }
        }
    }

    #[test]
    fn pixels_match_detailed_columns_across_transparent_roofs_gaps_and_water() {
        use crate::VerticalView::*;
        let table = table();
        let mut stairs = state("minecraft:oak_stairs");
        stairs
            .properties
            .push(("waterlogged".into(), "true".into()));
        let chunk = chunk(vec![
            section(-2, &[state("minecraft:grass_block")], |_, _, _| 0),
            section(-1, &[state("minecraft:air")], |_, _, _| 0),
            section(
                0,
                &[
                    state("minecraft:air"),
                    state("minecraft:stone"),
                    state("minecraft:water"),
                    stairs,
                ],
                |x, y, z| {
                    if y > (x + z) % 16 {
                        0
                    } else {
                        (x % 4) as u64
                    }
                },
            ),
            section(1, &[state("minecraft:glass")], |_, _, _| 0),
            section(2, &[state("minecraft:air")], |_, _, _| 0),
        ]);
        let defs = crate::cache::resolve_sections(&chunk, &table);
        let detailed = crate::RenderOptions {
            columns: true,
            ..Default::default()
        };
        let surface = Scanner::new(&chunk, &defs, &table, Surface, &detailed).at(2, 0);
        assert_eq!(surface.top_y, Some(31));
        assert_eq!(surface.surface_y, Some(2));
        assert_eq!(surface.floor_y, Some(-17));
        for view in [
            Surface,
            Below(9),
            Below(-1),
            Layer(31),
            Layer(2),
            Layer(-20),
            Caves(64),
        ] {
            let mut full = Scanner::new(&chunk, &defs, &table, view, &detailed);
            for water in [true, false] {
                let options = crate::RenderOptions {
                    columns: false,
                    water,
                    ..detailed
                };
                let mut pixels = Scanner::new(&chunk, &defs, &table, view, &options);
                if view == Layer(31) {
                    assert!(pixels.is_empty());
                    assert!(!full.is_empty());
                }
                for z in 0..16 {
                    for x in 0..16 {
                        let a = full.at(x, z);
                        let b = pixels.at(x, z);
                        assert_eq!(
                            (a.surface_y, a.block_color),
                            (b.surface_y, b.block_color),
                            "{view:?} at {x},{z}"
                        );
                        if water {
                            assert_eq!(
                                (a.surface_color, a.floor_color, a.water_y, a.terrain_y),
                                (b.surface_color, b.floor_color, b.water_y, b.terrain_y),
                                "{view:?} at {x},{z}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn adjacent_columns_keep_their_own_tint_across_biome_boundaries() {
        let mut table = table();
        table.biomes.push((
            "minecraft:swamp".into(),
            BiomeDef {
                grass: 0x6a7039,
                ..Default::default()
            },
        ));
        let mut grass = section(0, &[state("minecraft:grass_block")], |_, _, _| 0);
        grass.biome_palette.push("minecraft:swamp".into());
        grass.biome_data = vec![0xaaaa_aaaa_aaaa_aaaa];
        let chunk = chunk(vec![grass]);
        let defs = crate::cache::resolve_sections(&chunk, &table);
        let mut scanner = Scanner::new(
            &chunk,
            &defs,
            &table,
            VerticalView::Surface,
            &Default::default(),
        );
        for x in (0..16).chain((0..16).rev()) {
            let tint = table.biomes[(x / 4) % 2].1.grass;
            assert_eq!(scanner.at(x, 0).surface_color, apply_tint(0x939393, tint));
        }
    }

    #[test]
    fn missing_numeric_biomes_color_the_surface_without_inventing_a_biome() {
        let mut table = table();
        let mut grass = section(0, &[state("minecraft:grass_block")], |_, _, _| 0);
        grass.biome_palette.clear();
        let chunk = chunk(vec![grass]);
        let modern = scan_at(&chunk, &table, 0, 0);
        assert_eq!(modern.surface_color, apply_tint(0x939393, 0x91bd59));
        table.legacy_biomes = Some(vec![BiomeDef {
            grass: 0x8eb971,
            ..Default::default()
        }]);
        let numeric = scan_at(&chunk, &table, 0, 0);
        assert_eq!(numeric.surface_color, apply_tint(0x939393, 0x8eb971));
        assert_eq!(numeric.legacy_biome, None);
        assert_eq!(numeric.biome, None);
    }

    #[test]
    fn dry_column_reports_surface_floor_and_biome() {
        let table = table();
        let palette = vec![state("minecraft:air"), state("minecraft:grass_block")];
        let chunk = chunk(vec![section(4, &palette, |bx, by, bz| {
            u64::from(by == 0 && bx == 0 && bz == 0)
        })]);

        let scanned = scan_at(&chunk, &table, 0, 0);
        assert_eq!(scanned.top_y, Some(64));
        assert_eq!(scanned.surface_y, Some(64));
        assert_eq!(scanned.floor_y, Some(64));
        assert_eq!(scanned.water_depth, 0);
        assert!(!scanned.water);
        assert_eq!(scanned.biome, Some("minecraft:plains"));
        assert_eq!(
            scanned.block.map(|s| s.name.as_str()),
            Some("minecraft:grass_block")
        );
        assert_eq!(scanned.surface_color, 0x536c33, "grass tinted by plains");
        assert_eq!(scanned.block_color, scanned.surface_color);
        // Dry land: the shading heights are the surface height.
        assert_eq!(scanned.water_y, 64);
        assert_eq!(scanned.terrain_y, 64);
        // A neighbouring column is empty air.
        let empty = scan_at(&chunk, &table, 1, 0);
        assert_eq!(empty.top_y, None);
        assert_eq!(empty.surface_y, None);
        assert_eq!(empty.surface_color, 0);
    }

    #[test]
    fn water_column_reports_water_surface_and_floor() {
        let table = table();
        let palette = vec![
            state("minecraft:air"),
            state("minecraft:sand"),
            state("minecraft:water"),
        ];
        // Section 3 spans y = 48..63: sand at y=57, water at y=58..60.
        let chunk = chunk(vec![section(3, &palette, |_, by, _| match by {
            9 => 1,
            10..=12 => 2,
            _ => 0,
        })]);

        let scanned = scan_at(&chunk, &table, 0, 0);
        assert_eq!(scanned.top_y, Some(60));
        assert_eq!(scanned.surface_y, Some(60));
        assert_eq!(scanned.floor_y, Some(57));
        assert_eq!(scanned.water_depth, 3);
        assert!(scanned.water);
        assert_eq!(
            scanned.block.map(|s| s.name.as_str()),
            Some("minecraft:water")
        );
        assert_eq!(scanned.water_y, 60);
        assert_eq!(scanned.terrain_y, 57);
    }

    #[test]
    fn transparent_blocks_do_not_hide_the_terrain() {
        let table = table();
        let palette = vec![
            state("minecraft:air"),
            state("minecraft:grass_block"),
            state("minecraft:glass"),
        ];
        let chunk = chunk(vec![section(4, &palette, |_, by, _| match by {
            1 => 2, // glass at y=65
            0 => 1, // grass block at y=64
            _ => 0,
        })]);

        let scanned = scan_at(&chunk, &table, 0, 0);
        // The height map sees the glass, the map color comes from the grass.
        assert_eq!(scanned.top_y, Some(65));
        assert_eq!(scanned.surface_y, Some(64));
        assert_eq!(
            scanned.block.map(|s| s.name.as_str()),
            Some("minecraft:grass_block")
        );
    }

    #[test]
    fn waterlogged_surface_block_is_water() {
        let table = table();
        let palette = vec![
            state("minecraft:air"),
            BlockState {
                name: "minecraft:oak_stairs".to_string(),
                properties: vec![("waterlogged".to_string(), "true".to_string())],
            },
        ];
        let chunk = chunk(vec![section(4, &palette, |_, by, _| u64::from(by == 0))]);

        let scanned = scan_at(&chunk, &table, 0, 0);
        assert!(scanned.water);
        assert_eq!(scanned.surface_y, Some(64));
        assert_eq!(scanned.floor_y, Some(64));
        assert_eq!(scanned.water_depth, 0, "the water is inside the block");
        assert_eq!(scanned.water_y, 64);
        // The water pass measures a one-block puddle above the block.
        assert_eq!(scanned.terrain_y, 63);
        // Water rendering replaces the surface with water; without it, the
        // block keeps its own color.
        assert_ne!(scanned.surface_color, scanned.block_color);
        assert_eq!(
            scanned.block.map(|s| s.name.as_str()),
            Some("minecraft:oak_stairs")
        );
    }

    #[test]
    fn all_water_column_has_no_floor() {
        let table = table();
        let palette = vec![state("minecraft:water")];
        let chunk = chunk(vec![section(4, &palette, |_, _, _| 0)]);

        let scanned = scan_at(&chunk, &table, 0, 0);
        assert_eq!(scanned.surface_y, Some(79));
        assert_eq!(scanned.floor_y, None);
        assert_eq!(scanned.water_depth, 0);
        assert!(scanned.water);
    }

    #[test]
    fn legacy_column_reports_numeric_biome_and_block() {
        let table = legacy_table();
        let mut blocks = vec![0u8; 4096];
        blocks[0] = 1; // stone at (0, 0, 0)
        let chunk = Chunk {
            x: 0,
            z: 0,
            y_min: 0,
            sections: vec![Section {
                y: 0,
                block_palette: Vec::new(),
                block_data: Vec::new(),
                biome_palette: Vec::new(),
                biome_data: Vec::new(),
                blocks,
                data: vec![0u8; 2048],
                add: None,
            }],
            format: ChunkFormat::Legacy,
            legacy_biomes: Some(LegacyBiomes::Columns(vec![2u8; 256])),
        };

        let scanned = scan(&chunk, &[], &table, 0, 0);
        assert_eq!(scanned.surface_y, Some(0));
        assert_eq!(scanned.legacy_biome, Some(2));
        assert_eq!(scanned.biome, None);
        assert_eq!(scanned.block, None);
        assert_eq!(scanned.legacy_block, Some(1 << 4));
        let pixel = Scanner::new(
            &chunk,
            &[],
            &table,
            VerticalView::Surface,
            &Default::default(),
        )
        .at(0, 0);
        assert_eq!(pixel.surface_y, scanned.surface_y);
        assert_eq!(pixel.surface_color, scanned.surface_color);
        assert_eq!(scanned.surface_color, 0x7f7f7f);
    }

    #[test]
    fn legacy_add_max_key_is_distinct_from_an_empty_column() {
        let mut data = ColumnData::new(0, 0, 2, 1);
        let scanned = ScannedColumn {
            legacy_block: Some(0xffff),
            ..ScannedColumn::default()
        };
        data.set(0, &scanned);
        assert_eq!(data.column(0, 0).unwrap().legacy_block, Some(0xffff));
        assert_eq!(data.column(1, 0).unwrap().legacy_block, None);
    }

    #[test]
    fn column_record_stays_small() {
        // `ColumnData`'s documentation promises 24 bytes per column.
        assert_eq!(std::mem::size_of::<ColumnRecord>(), 24);
    }

    #[test]
    fn column_data_maps_world_coordinates() {
        let table = table();
        let palette = vec![state("minecraft:air"), state("minecraft:stone")];
        let chunk = chunk(vec![section(4, &palette, |_, _, _| 1)]);
        let scanned = scan_at(&chunk, &table, 3, 7);

        let mut data = ColumnData::new(-16, 32, 2, 2);
        // Column (-15, 33) is the bottom-right cell of the grid.
        data.set(3, &scanned);
        let column = data.column(-15, 33).unwrap();
        assert_eq!(column.x, -15);
        assert_eq!(column.z, 33);
        // Section 4 is solid stone, so its top block is the surface.
        assert_eq!(column.surface_y, Some(79));
        assert_eq!(column.biome, Some("minecraft:plains"));
        assert_eq!(
            column.block.map(|s| s.name.as_str()),
            Some("minecraft:stone")
        );
        assert_eq!(data.blocks().len(), 1);
        assert_eq!(data.biomes(), ["minecraft:plains".to_string()]);
        assert_eq!(data.width(), 2);
        assert_eq!(data.height(), 2);
        assert_eq!(data.origin_x(), -16);
        assert_eq!(data.origin_z(), 32);
        assert_eq!(data.columns().count(), 4);
        // Outside the grid.
        assert!(data.column(-17, 32).is_none());
        assert!(data.column(-14, 32).is_none());
        assert!(data.column(-15, 34).is_none());
        // Empty columns are reported, not skipped.
        let empty = data.column(-16, 33).unwrap();
        assert_eq!(empty.top_y, None);
        assert!(!empty.water);
    }

    #[test]
    fn column_info_converts_from_a_column_view() {
        let mut data = ColumnData::new(0, 0, 1, 1);
        let table = table();
        let palette = vec![state("minecraft:sand")];
        let chunk = chunk(vec![section(0, &palette, |_, _, _| 0)]);
        let scanned = scan_at(&chunk, &table, 0, 0);
        data.set(0, &scanned);

        let info = ColumnInfo::from(data.column(0, 0).unwrap());
        assert_eq!(info.x, 0);
        // The section is filled with sand, so the surface is its top block.
        assert_eq!(info.surface_y, Some(15));
        assert_eq!(info.biome.as_deref(), Some("minecraft:plains"));
        assert_eq!(
            info.block.map(|s| s.name),
            Some("minecraft:sand".to_string())
        );
    }
}
