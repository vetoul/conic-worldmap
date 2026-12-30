//! Parsed chunk representation and palette-index decoding.
//!
//! Mirrors MCA Selector's chunk renderers for three eras:
//! - `ChunkRenderer_21w37a`/`21w43a` for Minecraft 1.18+ (`block_states` and
//!   `biomes` palettes, initially under `Level.Sections`, then root `sections`),
//! - `ChunkRenderer_20w17a`/`21w15a` for 1.13-1.17 (`Level.Sections` with
//!   `Palette`/`BlockStates` plus chunk-level `Level.Biomes` integer ids),
//! - `ChunkRenderer_15w32a` for 1.9-1.12 (`Level.Sections` with `Blocks`/
//!   `Data` byte arrays and optional `Add` nibbles for numeric block ids).
//!
//! Palette entries are decoded by shape rather than by DataVersion, so every
//! encoding Minecraft has shipped since 1.13 is accepted by one code path:
//! `{Name, Properties}` (1.13-26.2), `{id, properties}` and the default-state
//! shorthands `"id"` / `{"": id}` (26.3+, see [`BlockState::from_nbt`]).

use crate::error::WorldError;
use crate::nbt::Nbt;

/// Which chunk format a chunk was stored in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkFormat {
    /// Minecraft 1.18+ (from `21w37a`): per-section block and biome palettes.
    Modern,
    /// Minecraft 1.13-1.17: `Level.Sections` with `Palette`/`BlockStates`,
    /// chunk-level `Level.Biomes` numeric ids.
    Palette,
    /// Minecraft 1.9-1.12: `Level.Sections` with `Blocks`/`Data` byte arrays
    /// (pre-flattening numeric block ids).
    Legacy,
}

/// Chunk-level biome storage for the 1.9-1.17 formats.
#[derive(Debug, Clone)]
pub enum LegacyBiomes {
    /// 1.13/1.14 (and 1.9-1.12): one biome per column, index `z*16 + x`
    /// (256 entries).
    Columns(Vec<u8>),
    /// 1.15-1.17: one biome per 4x4x4 cell over the chunk, index
    /// `(y>>2)*16 + (z>>2)*4 + (x>>2)` relative to the dimension bottom.
    Grid(Vec<i32>),
}

impl LegacyBiomes {
    /// Biome id for a block at local `(x, z)` and height above the dimension bottom.
    pub fn biome_id(&self, x: usize, z: usize, y_abs: i32) -> u8 {
        match self {
            LegacyBiomes::Columns(cols) => cols.get(z * 16 + x).copied().unwrap_or(0),
            LegacyBiomes::Grid(grid) => {
                let y = (y_abs.max(0) as usize >> 2).min((grid.len() / 16).saturating_sub(1));
                let idx = y * 16 + ((z >> 2) & 0x3) * 4 + ((x >> 2) & 0x3);
                // As with integer columns, out-of-range IDs use tint slot zero.
                // Clamping a large modded ID to 255 selects an unrelated slot.
                grid.get(idx)
                    .and_then(|&v| u8::try_from(v).ok())
                    .unwrap_or(0)
            }
        }
    }
}

/// A single block state: block id + its properties.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BlockState {
    pub name: String,
    pub properties: Vec<(String, String)>,
}

/// Key aliases for the block id inside a palette entry. 1.13-26.2 used
/// `Name`; 26.3 renamed it to `id`, and a default-state block that shares a
/// mixed list is wrapped as `{"": id}` (NBT lists are homogeneous).
const PALETTE_NAME_KEYS: &[&str] = &["Name", "id", ""];
/// Key aliases for the block properties compound (`Properties` -> `properties`
/// in 26.3).
const PALETTE_PROPERTY_KEYS: &[&str] = &["Properties", "properties"];

impl BlockState {
    /// Decodes one `block_states.palette` / `Palette` entry.
    ///
    /// Accepted encodings:
    /// - `{"Name": id, "Properties": {...}}` (1.13-26.2),
    /// - `{"id": id, "properties": {...}}` (26.3, blocks with stored state),
    /// - `{"": id}` (26.3, default-state block in a mixed-state palette),
    /// - `"id"` (26.3, section where every block is in its default state).
    fn from_nbt(tag: &Nbt) -> BlockState {
        // 26.3 shorthand: a bare block id means "the block's default state".
        if let Some(name) = tag.as_str() {
            return BlockState {
                name: name.to_string(),
                properties: Vec::new(),
            };
        }
        let name = PALETTE_NAME_KEYS
            .iter()
            .find_map(|key| tag.get(key).and_then(|n| n.as_str()))
            .unwrap_or("")
            .to_string();
        let mut properties = Vec::new();
        let fields = PALETTE_PROPERTY_KEYS
            .iter()
            .find_map(|key| tag.get(key).and_then(|p| p.as_compound()));
        if let Some(fields) = fields {
            for (key, value) in fields {
                if let Some(value) = value.as_str() {
                    properties.push((key.to_string(), value.to_string()));
                }
            }
        }
        BlockState { name, properties }
    }
}

/// Reads a section's packed long array, accepting both `LongArray` and
/// `ByteArray` NBT storage (1.13-1.17 used bytes).
fn long_array(tag: Option<&Nbt>) -> Vec<u64> {
    let words = match tag {
        Some(Nbt::LongArray(words)) => words.as_ref(),
        Some(Nbt::ByteArray(bytes)) => bytes.as_chunks::<8>().0,
        _ => return Vec::new(),
    };
    words.iter().copied().map(u64::from_be_bytes).collect()
}

/// Decode a linear YZX index in a 4096-block section. Some saves retain
/// wider indices after the palette shrinks. A compact array occupies exactly
/// 64 words per bit. For padded arrays, each word holds floor(64 / bits)
/// complete indices. Only 11 and 12 bits share a padded length.
#[inline]
pub fn decode_block_index(data: &[u64], palette_len: usize, index: usize) -> Option<usize> {
    if index >= 4096 || !(1..=4096).contains(&palette_len) {
        return None;
    }
    let bits = match data.len() {
        0 => return (palette_len == 1).then_some(0),
        // Four-bit sections fit one X row exactly in each word. This is
        // the common case in air, water, and most surface sections.
        256 => {
            let id = ((data[index / 16] >> ((index % 16) * 4)) & 15) as usize;
            return (palette_len <= 16 && id < palette_len).then_some(id);
        }
        320..=768 if data.len().is_multiple_of(64) => data.len() / 64,
        342 => 5,
        410 => 6,
        456 => 7,
        586 => 9,
        683 => 10,
        // Use the minimum width when it is one of the two candidates.
        820 if palette_len > 2048 => 12,
        820 if palette_len > 1024 => 11,
        _ => return None,
    };
    if palette_len > 1 << bits {
        return None;
    }
    let value = if data.len() == bits * 64 {
        let start = index * bits;
        let word = start / 64;
        let shift = start % 64;
        let low = data[word] >> shift;
        if shift + bits > 64 {
            low | (data[word + 1] << (64 - shift))
        } else {
            low
        }
    } else {
        let per_word = 64 / bits;
        data[index / per_word] >> ((index % per_word) * bits)
    };
    let id = (value & ((1 << bits) - 1)) as usize;
    (id < palette_len).then_some(id)
}

/// One 16x16x16 section (Y index in the chunk).
#[derive(Debug, Clone)]
pub struct Section {
    pub y: i32,
    pub block_palette: Vec<BlockState>,
    pub block_data: Vec<u64>,
    pub biome_palette: Vec<String>,
    pub biome_data: Vec<u64>,
    /// Pre-flattening (1.9-1.12) block ids, 4096 bytes.
    pub blocks: Vec<u8>,
    /// Pre-flattening block data nibbles, 2048 bytes.
    pub data: Vec<u8>,
    /// Optional high four bits of each legacy block ID, packed like Data.
    pub add: Option<Box<[u8; 2048]>>,
}

impl Section {
    fn empty(y: i32) -> Section {
        Section {
            y,
            block_palette: Vec::new(),
            block_data: Vec::new(),
            biome_palette: Vec::new(),
            biome_data: Vec::new(),
            blocks: Vec::new(),
            data: Vec::new(),
            add: None,
        }
    }

    fn from_nbt(compound: &Nbt, pending_biomes: bool) -> Section {
        let y = compound.get("Y").and_then(|n| n.as_i32()).unwrap_or(0);
        // Modern: block_states / biomes compounds; 1.13-1.17: capitalized
        // Palette / BlockStates fields directly on the section.
        let (block_palette, block_data) = match compound.get("block_states") {
            Some(block_states) => (
                block_states
                    .get("palette")
                    .and_then(|p| p.as_list())
                    .map(|palette| palette.iter().map(BlockState::from_nbt).collect())
                    .unwrap_or_default(),
                long_array(block_states.get("data")),
            ),
            None => (
                compound
                    .get("Palette")
                    .and_then(|p| p.as_list())
                    .map(|palette| palette.iter().map(BlockState::from_nbt).collect())
                    .unwrap_or_default(),
                long_array(compound.get("BlockStates")),
            ),
        };
        let biomes = if pending_biomes {
            compound
                .get("noise_biomes")
                .or_else(|| compound.get("biomes"))
        } else {
            compound.get("biomes")
        };
        let (biome_palette, biome_data) = match biomes {
            Some(biomes) => (
                biomes
                    .get("palette")
                    .and_then(|p| p.as_list())
                    .map(|palette| {
                        palette
                            .iter()
                            .filter_map(|p| p.as_str().map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default(),
                long_array(biomes.get("data")),
            ),
            None => (Vec::new(), Vec::new()),
        };
        let blocks = compound
            .get("Blocks")
            .and_then(|n| n.as_byte_array())
            .map(|b| b.to_vec())
            .unwrap_or_default();
        let data = compound
            .get("Data")
            .and_then(|n| n.as_byte_array())
            .map(|b| b.to_vec())
            .unwrap_or_default();
        Section {
            y,
            block_palette,
            block_data,
            biome_palette,
            biome_data,
            blocks,
            data,
            add: None,
        }
    }

    /// Number of bits per biome index (0 = single-entry palette).
    fn biome_bits(&self) -> usize {
        // Java derives the width from the palette size; the packed array then
        // grows with it, so the length alone cannot be read as the width.
        match self.biome_palette.len() {
            0 | 1 => 0,
            len => (len - 1).ilog2() as usize + 1,
        }
    }

    /// Whether this section stores one biome per block rather than one per
    /// 4x4x4 cell. The palette fixes the bit width and the packed length is a
    /// multiple of it, so the number of cells says which grid it is (26.4+
    /// stores per-block biomes).
    fn biomes_per_block(&self, bits: usize) -> bool {
        self.biome_data.len() * (64 / bits) >= 4096
    }

    /// Index into the block palette for a block at local coords.
    #[inline]
    pub fn block_palette_index(&self, x: usize, y: usize, z: usize) -> Option<usize> {
        if x >= 16 || y >= 16 || z >= 16 {
            return None;
        }
        // Preserve the renderer's fallback for palettes with no data array.
        if self.block_data.is_empty() {
            return (!self.block_palette.is_empty()).then_some(0);
        }
        decode_block_index(
            &self.block_data,
            self.block_palette.len(),
            y * 256 + z * 16 + x,
        )
    }

    /// Index into the biome palette for the biome at block coords (x, y, z).
    pub fn biome_palette_index(&self, x: usize, y: usize, z: usize) -> Option<usize> {
        if self.biome_palette.is_empty() {
            return None;
        }
        let bits = self.biome_bits();
        if bits == 0 {
            return Some(0);
        }
        let per_block = self.biomes_per_block(bits);
        let clean = u64::MAX >> (64 - bits);
        let indexes_per_long = 64 / bits;
        let index = if per_block {
            y * 256 + z * 16 + x
        } else {
            ((y >> 2) & 0xF) * 16 + ((z >> 2) & 0xF) * 4 + ((x >> 2) & 0xF)
        };
        let long_index = index / indexes_per_long;
        let start_bit = (index % indexes_per_long) * bits;
        let value = self.biome_data.get(long_index)?;
        let palette_index = (value >> start_bit) & clean;
        if palette_index as usize >= self.biome_palette.len() {
            return None;
        }
        Some(palette_index as usize)
    }

    /// Pre-flattening block key `(block_id << 4) | data` at local coords.
    #[inline]
    pub fn legacy_block_id(&self, x: usize, y: usize, z: usize) -> Option<u16> {
        if self.blocks.is_empty() {
            return None;
        }
        let index = y * 256 + z * 16 + x;
        let block = *self.blocks.get(index)?;
        if index >= 4096 {
            return None;
        }
        let shift = (index & 1) * 4;
        let data = (self.data.get(index >> 1).copied().unwrap_or(0) >> shift) & 15;
        let high = self
            .add
            .as_ref()
            .map_or(0, |a| (a[index >> 1] >> shift) & 15);
        Some((u16::from(high) << 12) | (u16::from(block) << 4) | u16::from(data))
    }
}

/// A block reference independent of the era's section storage.
#[derive(Debug, Clone, Copy)]
pub enum BlockRef<'a> {
    /// 1.13+: palette index and the decoded palette entry.
    Palette(usize, &'a BlockState),
    /// 1.9-1.12: `(block_id << 4) | data`.
    Legacy(u16),
}

/// A biome reference independent of where the chunk stores biomes.
#[derive(Debug, Clone, Copy)]
pub enum BiomeRef<'a> {
    /// 1.18+: namespaced biome palette entry.
    Palette(&'a str),
    /// 1.9-1.17: numeric biome id.
    LegacyId(u8),
}

/// A parsed chunk, ready for rendering.
#[derive(Debug, Clone)]
pub struct Chunk {
    /// Absolute chunk coords.
    pub x: i32,
    pub z: i32,
    /// Y index of the bottom section.
    pub y_min: i32,
    /// Sections ordered by Y, bottom first.
    pub sections: Vec<Section>,
    /// Storage format of this chunk.
    pub format: ChunkFormat,
    /// Chunk-level biomes for the 1.9-1.17 formats.
    pub legacy_biomes: Option<LegacyBiomes>,
}

impl Chunk {
    /// Parses a chunk from its root NBT compound, auto-detecting the format.
    pub fn parse(root: &Nbt) -> Result<Chunk, WorldError> {
        if let Some(sections) = root.get("sections").and_then(|s| s.as_list()) {
            return Self::parse_modern(root, None, sections);
        }
        if let Some(level) = root.get("Level") {
            if let Some(sections) = level.get("Sections").and_then(|s| s.as_list()) {
                return Self::parse_old(root, level, sections);
            }
        }
        Err(WorldError::Nbt("chunk format not recognized".to_string()))
    }

    fn parse_modern(
        root: &Nbt,
        level: Option<&Nbt>,
        sections: &[Nbt],
    ) -> Result<Chunk, WorldError> {
        let (x, z) = chunk_coords(root, level)?;
        let y_min = match level.unwrap_or(root).get("yPos") {
            // Match the 21w37a renderer for snapshots without an explicit origin.
            None if level.is_some() => -4,
            tag => tag
                .and_then(Nbt::as_i32)
                .ok_or_else(|| WorldError::Nbt("missing or invalid yPos".into()))?,
        };

        if !(-2048..=2048).contains(&y_min)
            || sections.iter().any(|s| {
                s.get("Y")
                    .and_then(|n| n.as_i32())
                    .is_some_and(|y| !(-2048..=2048).contains(&y))
            })
        {
            return Err(WorldError::Nbt("section Y outside supported range".into()));
        }
        // During the 26.4 upgrade, biomes may be a plains placeholder.
        // Until upscaling is complete the original 4x4x4 grid is authoritative.
        let pending_biomes = root
            .get("DataVersion")
            .and_then(Nbt::as_i32)
            .is_some_and(|v| v >= 5116)
            && matches!(
                root.get("status").and_then(Nbt::as_str),
                Some("minecraft:noise_biomes" | "noise_biomes")
            );
        let mut raw: Vec<Section> = sections
            .iter()
            .map(|section| Section::from_nbt(section, pending_biomes))
            .filter(|s| s.y >= y_min)
            .collect();
        raw.sort_by_key(|s| s.y);

        Ok(Chunk {
            x,
            z,
            y_min,
            sections: spanned_sections(raw, y_min),
            format: ChunkFormat::Modern,
            legacy_biomes: None,
        })
    }

    /// Sections nested under `Level`, including the first 1.18 snapshots.
    fn parse_old(root: &Nbt, level: &Nbt, sections: &[Nbt]) -> Result<Chunk, WorldError> {
        let has_palette = sections
            .iter()
            .any(|s| s.get("Palette").is_some() || s.get("BlockStates").is_some());
        let has_blocks = sections.iter().any(|s| s.get("Blocks").is_some());

        // 21w37a introduced per-section biomes before 21w43a moved the
        // section list to the root. The old 0..16 range clips both ends.
        if !has_palette
            && !has_blocks
            && level.get("Biomes").is_none()
            && sections
                .iter()
                .any(|s| s.get("block_states").is_some() || s.get("biomes").is_some())
        {
            return Self::parse_modern(root, Some(level), sections);
        }

        let (x, z) = chunk_coords(root, Some(level))?;
        let format = if has_palette {
            ChunkFormat::Palette
        } else if has_blocks {
            ChunkFormat::Legacy
        } else {
            ChunkFormat::Palette
        };

        let version = root.get("DataVersion").and_then(Nbt::as_i32);
        let legacy_biomes = legacy_biomes_from(level, version);
        let mut raw = Vec::with_capacity(sections.len());
        for tag in sections {
            let mut section = Section::from_nbt(tag, false);
            if i8::try_from(section.y).is_err() {
                continue;
            }
            if !section.blocks.is_empty() {
                if let Some(add) = tag.get("Add") {
                    let bytes: &[u8; 2048] = add
                        .as_byte_array()
                        .and_then(|array| array.try_into().ok())
                        .ok_or_else(|| WorldError::Nbt("expected 2048 bytes in Add".into()))?;
                    section.add = Some(Box::new(*bytes));
                }
            }
            raw.push(section);
        }
        raw.sort_by_key(|s| s.y);
        let layers = match &legacy_biomes {
            Some(LegacyBiomes::Grid(grid))
                if grid.len().is_multiple_of(64) && (64..=64 * 256).contains(&grid.len()) =>
            {
                Some(grid.len() / 64)
            }
            // In 1.17 a sparse section list can omit either end of the
            // dimension. Each post-processing row still covers one layer.
            None if matches!(version, Some(2694..=2833)) && level.get("Biomes").is_none() => {
                match level.get("PostProcessing") {
                    None => None,
                    Some(Nbt::List(rows)) if rows.is_empty() => None,
                    Some(Nbt::List(rows))
                        if rows.len() <= 256
                            && rows.iter().all(|row| matches!(row, Nbt::List(_))) =>
                    {
                        Some(rows.len())
                    }
                    _ => return Err(WorldError::Nbt("invalid PostProcessing rows".into())),
                }
            }
            _ => None,
        };
        let (y_min, layers) = match layers {
            Some(layers) => {
                let base = if let Some(y) = level.get("yPos") {
                    y.as_i32()
                        .filter(|&v| (-128..=128 - layers as i32).contains(&v))
                } else {
                    let terrain = raw
                        .iter()
                        .filter(|s| !s.block_palette.is_empty())
                        .map(|s| s.y);
                    match GridOrigin::for_sections(layers, version.unwrap_or_default(), terrain) {
                        GridOrigin::Fixed(y) => Some(y),
                        GridOrigin::FromSurface { fallback } => {
                            custom_grid_base(level, &raw, layers).or(fallback)
                        }
                    }
                };
                let base = base.ok_or_else(|| {
                    WorldError::Nbt("cannot identify custom biome grid origin".into())
                })?;
                (base, layers as i32)
            }
            None => (0, 16),
        };
        raw.retain(|s| (y_min..y_min + layers).contains(&s.y));

        Ok(Chunk {
            x,
            z,
            y_min,
            sections: spanned_sections(raw, y_min),
            format,
            legacy_biomes,
        })
    }

    /// Height (in blocks) of the top of the topmost section.
    pub fn top_y(&self) -> i32 {
        self.y_min * 16 + self.sections.len() as i32 * 16
    }

    /// Whether a section can contribute any blocks. Empty sections are
    /// skipped by the renderer regardless of the storage era.
    pub fn section_has_content(&self, section: &Section) -> bool {
        !section.block_palette.is_empty() || !section.blocks.is_empty()
    }

    /// Resolves a block position to its storage reference. This is the single
    /// place that knows how the era stores blocks; the renderer only matches
    /// on the returned reference.
    #[inline]
    pub fn block_ref<'a>(
        &self,
        section: &'a Section,
        x: usize,
        y: usize,
        z: usize,
    ) -> Option<BlockRef<'a>> {
        if let Some(key) = section.legacy_block_id(x, y, z) {
            return Some(BlockRef::Legacy(key));
        }
        let index = section.block_palette_index(x, y, z)?;
        let state = section.block_palette.get(index)?;
        Some(BlockRef::Palette(index, state))
    }

    /// Resolves the biome at a local block position (`y_abs` is the absolute
    /// block height, needed for the 1.15-1.17 4x4x4 biome grid).
    ///
    /// Modern sections store one biome per 4x4x4 cell up to 26.3 and one per
    /// block from 26.4 on; [`Section::biome_palette_index`] handles both.
    pub fn biome_ref<'a>(
        &self,
        section: &'a Section,
        x: usize,
        y: usize,
        z: usize,
        y_abs: i32,
    ) -> Option<BiomeRef<'a>> {
        if !section.biome_palette.is_empty() {
            let index = section.biome_palette_index(x, y, z)?;
            return section
                .biome_palette
                .get(index)
                .map(|name| BiomeRef::Palette(name.as_str()));
        }
        self.legacy_biomes.as_ref().map(|biomes| {
            BiomeRef::LegacyId(biomes.biome_id(x, z, y_abs.saturating_sub(self.y_min * 16)))
        })
    }
}

/// Resolves chunk coords from the root (1.13+) or the `Level` compound
/// (1.9-1.12).
fn chunk_coords(root: &Nbt, level: Option<&Nbt>) -> Result<(i32, i32), WorldError> {
    let x = root
        .get("xPos")
        .or_else(|| level.and_then(|l| l.get("xPos")))
        .and_then(|n| n.as_i32())
        .ok_or_else(|| WorldError::Nbt("chunk missing xPos".to_string()))?;
    let z = root
        .get("zPos")
        .or_else(|| level.and_then(|l| l.get("zPos")))
        .and_then(|n| n.as_i32())
        .ok_or_else(|| WorldError::Nbt("chunk missing zPos".to_string()))?;
    Ok((x, z))
}

/// How to locate a legacy biome grid when the chunk omits Level.yPos.
pub enum GridOrigin {
    /// The version or the section bounds determine the bottom section.
    Fixed(i32),
    /// Check WORLD_SURFACE. Only use the conventional origin if every
    /// terrain section fits there and the map cannot establish a shift.
    FromSurface { fallback: Option<i32> },
}

impl GridOrigin {
    /// Conventional origin when sparse terrain leaves the bounds open.
    /// A custom origin needs to remain recoverable after removing a layer.
    pub fn standard_base(layers: usize, version: i32) -> Option<i32> {
        match layers {
            16 => Some(0),
            24 if version < 2724 => Some(-4),
            _ => None,
        }
    }

    /// Pass section Y coordinates with block palettes, excluding light-only
    /// neighbors. When the outermost sections span the entire grid there
    /// is exactly one possible origin, even if interior sections are absent.
    pub fn for_sections(layers: usize, version: i32, terrain: impl Iterator<Item = i32>) -> Self {
        if layers == 16 && version < 2694 {
            return Self::Fixed(0);
        }
        let (mut low, mut high) = (i32::MAX, i32::MIN);
        for y in terrain {
            low = low.min(y);
            high = high.max(y);
        }
        if i8::try_from(low).is_ok()
            && i8::try_from(high).is_ok()
            && (high - low + 1) as usize == layers
        {
            return Self::Fixed(low);
        }
        let fallback = Self::standard_base(layers, version)
            .filter(|&base| low >= base && high < base + layers as i32);
        Self::FromSurface { fallback }
    }
}

/// Recover the bottom section of a custom 1.17 dimension without yPos.
/// The biome grid fixes the heightmap width. Every stored WORLD_SURFACE
/// column must agree with the absolute Y of its highest non-air block.
/// Empty columns contain zero and cannot, by themselves, pin the origin.
pub fn infer_grid_base(layers: usize, surface: &[i64], tops: &[Option<i32>; 256]) -> Option<i32> {
    if !(1..=256).contains(&layers) {
        return None;
    }
    let height = layers * 16;
    let bits = (usize::BITS - height.leading_zeros()) as usize;
    let per_word = 64 / bits;
    if surface.len() != 256usize.div_ceil(per_word) {
        return None;
    }
    let mut base = None;
    for (i, top) in tops.iter().enumerate() {
        let value =
            ((surface[i / per_word] as u64 >> (bits * (i % per_word))) & ((1 << bits) - 1)) as i32;
        match top {
            None if value == 0 => continue,
            Some(y) if value > 0 && value <= height as i32 => {
                let origin = y.checked_add(1)?.checked_sub(value)?;
                let section = origin >> 4;
                if origin % 16 != 0
                    || section < -128
                    || section + layers as i32 > 128
                    || base.is_some_and(|previous| previous != section)
                {
                    return None;
                }
                base = Some(section);
            }
            _ => return None,
        }
    }
    base
}

fn is_air(state: &BlockState) -> bool {
    matches!(
        state.name.as_str(),
        "minecraft:air" | "minecraft:cave_air" | "minecraft:void_air"
    )
}

// In padded layouts a word contains a whole number of blocks. The sky
// above most columns can be skipped one word at a time. Check every
// other index until its column finds a surface, including invalid IDs.
fn scan_surface_words<const BITS: usize>(
    section: &Section,
    tops: &mut [Option<i32>; 256],
    missing: &mut usize,
) -> Option<()> {
    let per_word = 64 / BITS;
    let mask = (1 << BITS) - 1;
    let mut air = [false; 64];
    let palette = &section.block_palette;
    if palette.len() > 1 << BITS {
        return None;
    }
    let air = &mut air[..palette.len()];
    for (flag, state) in air.iter_mut().zip(palette) {
        *flag = is_air(state);
    }
    let repeated = air.iter().position(|&v| v).map(|id| {
        let ones = (u64::MAX >> (64 % BITS)) / mask;
        ones * id as u64
    });
    for (i, &word) in section.block_data.iter().enumerate().rev() {
        if Some(word) == repeated {
            continue;
        }
        let start = i * per_word;
        for slot in (0..per_word.min(4096 - start)).rev() {
            let index = start + slot;
            let top = &mut tops[index % 256];
            if top.is_some() {
                continue;
            }
            let id = (word >> (slot * BITS)) & mask;
            if !*air.get(id as usize)? {
                *top = Some(section.y * 16 + (index / 256) as i32);
                *missing -= 1;
                if *missing == 0 {
                    return Some(());
                }
            }
        }
    }
    Some(())
}

fn surface_tops(sections: &[Section]) -> Option<[Option<i32>; 256]> {
    let mut tops = [None; 256];
    let mut missing = 256;
    for s in sections.iter().rev() {
        if missing == 0 {
            break;
        }
        if s.block_palette.is_empty() {
            continue;
        }
        match s.block_data.len() {
            0 => {
                // A section without indices repeats its first entry.
                if !is_air(&s.block_palette[0]) {
                    for top in &mut tops {
                        top.get_or_insert(s.y * 16 + 15);
                    }
                    break;
                }
            }
            256 => scan_surface_words::<4>(s, &mut tops, &mut missing)?,
            342 => scan_surface_words::<5>(s, &mut tops, &mut missing)?,
            410 => scan_surface_words::<6>(s, &mut tops, &mut missing)?,
            _ => {
                for (i, top) in tops.iter_mut().enumerate() {
                    if top.is_some() {
                        continue;
                    }
                    for row in (0..16).rev() {
                        let id = s.block_palette_index(i % 16, row, i / 16)?;
                        if !is_air(s.block_palette.get(id)?) {
                            *top = Some(s.y * 16 + row as i32);
                            missing -= 1;
                            break;
                        }
                    }
                }
            }
        }
    }
    Some(tops)
}

// Keep the surface scan and its column buffers out of the ordinary
// overworld parser, where both section boundaries already match.
#[inline(never)]
fn custom_grid_base(level: &Nbt, sections: &[Section], layers: usize) -> Option<i32> {
    let surface = level
        .get("Heightmaps")?
        .get("WORLD_SURFACE")?
        .as_long_array()?;
    let tops = surface_tops(sections)?;
    let heights: Vec<_> = surface.iter().copied().map(i64::from_be_bytes).collect();
    let base = infer_grid_base(layers, &heights, &tops)?;
    sections
        .iter()
        .all(|s| s.block_palette.is_empty() || (base..base + layers as i32).contains(&s.y))
        .then_some(base)
}

/// Reads the chunk-level biome storage, translating 1.15+ byte-encoded ints.
fn legacy_biomes_from(level: &Nbt, version: Option<i32>) -> Option<LegacyBiomes> {
    // 1.13 and 1.14 use one integer per X/Z column. Only the later
    // 4x4x4 biome grids have a vertical component.
    fn integers(ids: impl ExactSizeIterator<Item = i32>, version: Option<i32>) -> LegacyBiomes {
        if ids.len() == 256 && version.is_none_or(|v| v < 2203) {
            LegacyBiomes::Columns(ids.map(|id| u8::try_from(id).unwrap_or(0)).collect())
        } else {
            LegacyBiomes::Grid(ids.collect())
        }
    }
    match level.get("Biomes") {
        Some(Nbt::IntArray(ints)) if !ints.is_empty() => {
            Some(integers(ints.iter().copied(), version))
        }
        Some(Nbt::ByteArray(bytes)) if bytes.len() >= 1024 => Some(integers(
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .map(i32::from_be_bytes),
            version,
        )),
        Some(Nbt::ByteArray(bytes)) => Some(LegacyBiomes::Columns(bytes.clone())),
        _ => None,
    }
}

/// Builds the dense section list from `y_min` to the topmost parsed section,
/// inserting empty sections for gaps.
fn spanned_sections(raw: Vec<Section>, y_min: i32) -> Vec<Section> {
    let y_max = raw.last().map(|s| s.y).unwrap_or(y_min);
    let count = (y_max - y_min + 1).max(0) as usize;
    let mut out = Vec::with_capacity(count);
    let mut next = y_min;
    for section in raw {
        while next < section.y {
            out.push(Section::empty(next));
            next += 1;
        }
        out.push(section);
        next += 1;
    }
    while (next as i64) <= y_max as i64 {
        out.push(Section::empty(next));
        next += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_block_indices_match_in_both_layouts() {
        for bits in 4..=12 {
            let mut section = Section::empty(0);
            let len = (1 << (bits - 1)) + 1;
            section.block_palette = vec![BlockState::from_nbt(&name("minecraft:stone")); len];
            for padded in [false, true] {
                let per_word = 64 / bits;
                let words = if padded {
                    4096usize.div_ceil(per_word)
                } else {
                    bits * 64
                };
                section.block_data = vec![0; words];
                for i in 0..4096 {
                    let base = if padded {
                        (i / per_word) * 64 + (i % per_word) * bits
                    } else {
                        i * bits
                    };
                    let value = (i * 31 + 17) % len;
                    for bit in 0..bits {
                        let pos = base + bit;
                        section.block_data[pos / 64] |= (((value >> bit) & 1) as u64) << (pos % 64);
                    }
                }
                for i in 0..4096 {
                    assert_eq!(
                        section.block_palette_index(i % 16, i / 256, (i / 16) % 16),
                        Some((i * 31 + 17) % len),
                        "bits={bits}, padded={padded}, i={i}"
                    );
                }
            }
        }
    }

    #[test]
    fn retains_wider_storage_when_the_palette_shrinks() {
        for (bits, len) in [
            (5, 14),
            (5, 15),
            (5, 16),
            (6, 31),
            (6, 32),
            (7, 63),
            (8, 128),
            (9, 255),
            (10, 512),
        ] {
            for padded in [false, true] {
                let per = 64 / bits;
                let words = if padded {
                    4096usize.div_ceil(per)
                } else {
                    bits * 64
                };
                let mut data = vec![0u64; words];
                for i in 0..4096 {
                    let start = if padded {
                        i / per * 64 + i % per * bits
                    } else {
                        i * bits
                    };
                    let value = (i * 17 + 1) % len;
                    for bit in 0..bits {
                        let at = start + bit;
                        data[at / 64] |= (((value >> bit) & 1) as u64) << (at % 64);
                    }
                }
                for i in 0..4096 {
                    assert_eq!(decode_block_index(&data, len, i), Some((i * 17 + 1) % len));
                }
            }
        }
        assert_eq!(decode_block_index(&[0; 342], 33, 0), None);
        assert_eq!(decode_block_index(&[0; 820], 512, 0), None);
        assert_eq!(decode_block_index(&[u64::MAX; 342], 16, 0), None);
        assert_eq!(decode_block_index(&[0; 341], 14, 0), None);
    }

    #[test]
    fn reject_missing_words_and_out_of_range_indices() {
        assert_eq!(decode_block_index(&[], 1, 4095), Some(0));
        assert_eq!(decode_block_index(&[], 1, 4096), None);
        assert_eq!(decode_block_index(&[], 2, 0), None);
        assert_eq!(decode_block_index(&[0; 319], 17, 0), None);
        assert_eq!(decode_block_index(&[u64::MAX; 256], 15, 0), None);
        assert_eq!(decode_block_index(&[0; 256], 17, 0), None);
        assert_eq!(decode_block_index(&[u64::MAX; 256], 16, 4095), Some(15));
    }

    fn long_array_tag(words: &[i64]) -> Nbt<'static> {
        Nbt::LongArray(
            words
                .iter()
                .copied()
                .map(i64::to_be_bytes)
                .collect::<Vec<_>>()
                .into(),
        )
    }

    fn name(n: &str) -> Nbt<'_> {
        Nbt::Compound(vec![("Name".into(), Nbt::String(n.into()))])
    }

    fn palette_section(y: i32, palette: Vec<&str>, states: Vec<u8>) -> Nbt<'_> {
        Nbt::Compound(vec![
            ("Y".into(), Nbt::Int(y)),
            (
                "Palette".into(),
                Nbt::List(palette.into_iter().map(name).collect()),
            ),
            ("BlockStates".into(), Nbt::ByteArray(states)),
        ])
    }

    fn level_root<'a>(x: i32, z: i32, sections: Vec<Nbt<'a>>, biomes: Nbt<'a>) -> Nbt<'a> {
        Nbt::Compound(vec![
            ("xPos".into(), Nbt::Int(x)),
            ("zPos".into(), Nbt::Int(z)),
            (
                "Level".into(),
                Nbt::Compound(vec![
                    ("Sections".into(), Nbt::List(sections)),
                    ("Biomes".into(), biomes),
                ]),
            ),
        ])
    }

    #[test]
    fn packed_surfaces_keep_the_highest_non_air_block_per_column() {
        for bits in [4usize, 5, 6] {
            let per = 64 / bits;
            let mut section = Section::empty(-3);
            section.block_palette = ["stone", "air", "cave_air", "void_air"]
                .map(|id| BlockState::from_nbt(&name(&format!("minecraft:{id}"))))
                .to_vec();
            section.block_data = vec![0; 4096usize.div_ceil(per)];
            let mut expected = [None; 256];
            for i in 0..4096 {
                let column = i % 256;
                // Keep some entire rows clear, with air at a nonzero
                // palette index. Other words straddle Z and Y boundaries.
                let id = if column % 9 != 0 && i / 256 <= column % 16 {
                    expected[column] = Some(-48 + (i / 256) as i32);
                    0
                } else if column < 64 {
                    1
                } else {
                    1 + column % 3
                };
                section.block_data[i / per] |= (id as u64) << ((i % per) * bits);
            }
            // Unused slots in the last word are not block indices.
            if 4096 % per != 0 {
                *section.block_data.last_mut().unwrap() |= u64::MAX << ((4096 % per) * bits);
            }
            let span = std::slice::from_ref(&section);
            assert_eq!(surface_tops(span), Some(expected));
            let mut lower = Section::empty(-5);
            lower
                .block_palette
                .push(BlockState::from_nbt(&name("minecraft:water")));
            assert_eq!(
                surface_tops(&[lower, section.clone()]),
                Some(expected.map(|h| h.or(Some(-65))))
            );
            // The first column is empty. Its invalid bottom index must
            // be seen, while an invalid index below a surface is irrelevant.
            section.block_data[0] |= 15 << bits;
            assert_eq!(surface_tops(std::slice::from_ref(&section)), Some(expected));
            section.block_data[0] |= 15;
            assert!(surface_tops(&[section]).is_none());
        }
    }

    #[test]
    fn processing_rows_preserve_shifted_terrain_without_inventing_biomes() {
        for (base, y, layers, bits) in [(-4, -2, 16, 9), (4, 19, 16, 9), (-8, 25, 40, 10)] {
            let mut bytes = b"\x0a\0\0\x03\0\x0bDataVersion".to_vec();
            bytes.extend(2730_i32.to_be_bytes());
            bytes.extend(b"\x0a\0\x05Level\x03\0\x04xPos\0\0\0\0\x03\0\x04zPos\0\0\0\0");
            bytes.extend(b"\x09\0\x08Sections\x0a\0\0\0\x01\x01\0\x01Y");
            bytes.push(y as u8);
            bytes.extend(b"\x09\0\x07Palette\x0a\0\0\0\x01\x08\0\x04Name\0\x0fminecraft:stone\0\0");
            bytes.extend(b"\x09\0\x0ePostProcessing\x09");
            bytes.extend(i32::to_be_bytes(layers));
            for _ in 0..layers {
                bytes.extend(b"\x02\0\0\0\x01\0\x17");
            }
            let end = bytes.len();
            let per = 64 / bits;
            let mut words = vec![0_i64; 256_usize.div_ceil(per)];
            for i in 0..256 {
                words[i / per] |= (i64::from(y + 1 - base) * 16) << (i % per * bits);
            }
            bytes.extend(b"\x0a\0\x0aHeightmaps\x0c\0\x0dWORLD_SURFACE");
            bytes.extend((words.len() as i32).to_be_bytes());
            for word in words {
                bytes.extend(word.to_be_bytes());
            }
            bytes.extend([0, 0, 0]);
            for root in [
                crate::nbt::read(&bytes).unwrap().1,
                crate::nbt::read_terrain(&bytes).unwrap(),
            ] {
                let chunk = Chunk::parse(&root).unwrap();
                assert_eq!(chunk.y_min, base);
                assert!(chunk.legacy_biomes.is_none());
                assert_eq!(chunk.sections[(y - base) as usize].y, y);
            }

            // A count alone cannot disambiguate these spans. An explicit
            // origin is sufficient even without a surface heightmap.
            bytes.truncate(end);
            bytes.extend([0, 0]);
            assert!(Chunk::parse(&crate::nbt::read_terrain(&bytes).unwrap()).is_err());
            bytes.truncate(end);
            bytes.extend(b"\x01\0\x04yPos");
            bytes.extend([base as u8, 0, 0]);
            let chunk = Chunk::parse(&crate::nbt::read_terrain(&bytes).unwrap()).unwrap();
            assert_eq!(chunk.y_min, base);
        }
    }

    #[test]
    fn complete_grid_bounds_do_not_need_a_surface_scan() {
        for (base, layers) in [(-8, 40), (-4, 16), (4, 16), (-4, 24), (7, 1), (-128, 256)] {
            let last = base + layers as i32 - 1;
            let mut sections = vec![palette_section(last, vec!["minecraft:stone"], vec![])];
            if base != last {
                sections.push(palette_section(base, vec!["minecraft:grass_block"], vec![]));
            }
            // An edge light section must not extend the terrain range.
            if base > -128 {
                sections.push(Nbt::Compound(vec![("Y".into(), Nbt::Int(base - 1))]));
            }
            let mut root = level_root(0, 0, sections, Nbt::IntArray(vec![19; layers * 64]));
            let Nbt::Compound(data) = &mut root else {
                unreachable!()
            };
            data.push(("DataVersion".into(), Nbt::Int(2730)));
            let chunk = Chunk::parse(&root).unwrap();
            assert_eq!(chunk.y_min, base);
            assert_eq!(chunk.top_y(), (last + 1) * 16);
            assert!(matches!(
                GridOrigin::for_sections(layers, 2730, [last, base].into_iter()),
                GridOrigin::Fixed(y) if y == base
            ));
        }
        for ys in [[-8, 30], [-8, 32], [100, 139], [i32::MIN, i32::MAX]] {
            assert!(matches!(
                GridOrigin::for_sections(40, 2730, ys.into_iter()),
                GridOrigin::FromSurface { fallback: None }
            ));
        }
    }

    #[test]
    fn shifted_sixteen_layer_grids_are_not_always_overworlds() {
        // A single populated layer can fit inside both the usual span
        // and a shifted span. Only WORLD_SURFACE disambiguates the two.
        for (base, y) in [(-8, -8), (-4, 2), (4, 6), (4, 19), (0, 0)] {
            let mut grid = vec![0; 1024];
            grid[((y - base) * 64) as usize] = 19;
            let mut words = vec![0_i64; 37];
            for i in 0..256 {
                words[i / 7] |= (i64::from(y + 1 - base) * 16) << (i % 7 * 9);
            }
            let mut root = level_root(
                0,
                0,
                vec![
                    Nbt::Compound(vec![("Y".into(), Nbt::Int(base - 1))]),
                    palette_section(y, vec!["minecraft:stone"], vec![]),
                ],
                Nbt::IntArray(grid),
            );
            let Nbt::Compound(data) = &mut root else {
                unreachable!()
            };
            data.push(("DataVersion".into(), Nbt::Int(2730)));
            let (_, Nbt::Compound(level)) = &mut data[2] else {
                unreachable!()
            };
            level.push((
                "Heightmaps".into(),
                Nbt::Compound(vec![("WORLD_SURFACE".into(), long_array_tag(&words))]),
            ));
            let chunk = Chunk::parse(&root).unwrap();
            assert_eq!(chunk.y_min, base);
            let section = &chunk.sections[(y - base) as usize];
            assert_eq!(section.y, y);
            assert!(matches!(
                chunk.biome_ref(section, 0, 0, 0, y * 16),
                Some(BiomeRef::LegacyId(19))
            ));
            if !(0..16).contains(&y) {
                // Losing the evidence must not silently clip the terrain.
                let Nbt::Compound(data) = &mut root else {
                    unreachable!()
                };
                let (_, Nbt::Compound(level)) = &mut data[2] else {
                    unreachable!()
                };
                level.pop();
                assert!(Chunk::parse(&root).is_err());
            }
        }
    }

    #[test]
    fn tall_legacy_grid_matches_surface_and_samples_relative_to_its_origin() {
        let mut grid = vec![0; 40 * 64];
        grid[0] = 19;
        grid[39 * 64 + 63] = 4;
        let mut words = vec![0_i64; 43];
        for i in 0..256 {
            words[i / 6] |= 640_i64 << (i % 6 * 10);
        }
        let mut root = level_root(
            0,
            0,
            vec![
                palette_section(-8, vec!["minecraft:stone"], vec![]),
                palette_section(31, vec!["minecraft:grass_block"], vec![]),
            ],
            Nbt::IntArray(grid),
        );
        let Nbt::Compound(ref mut data) = root else {
            unreachable!()
        };
        let (_, Nbt::Compound(level)) = &mut data[2] else {
            unreachable!()
        };
        level.push((
            "Heightmaps".into(),
            Nbt::Compound(vec![("WORLD_SURFACE".into(), long_array_tag(&words))]),
        ));
        let chunk = Chunk::parse(&root).unwrap();
        assert_eq!(chunk.y_min, -8);
        assert_eq!(chunk.top_y(), 512);
        assert!(matches!(
            chunk.biome_ref(&chunk.sections[0], 0, 0, 0, -128),
            Some(BiomeRef::LegacyId(19))
        ));
        assert!(matches!(
            chunk.biome_ref(&chunk.sections[39], 15, 15, 15, 511),
            Some(BiomeRef::LegacyId(4))
        ));
        let mut tops = [Some(511); 256];
        assert_eq!(infer_grid_base(40, &words, &tops), Some(-8));
        tops[16] = Some(495);
        assert_eq!(infer_grid_base(40, &words, &tops), None);
        tops[16] = None;
        assert_eq!(infer_grid_base(40, &words, &tops), None);
        words[2] &= !(1023_i64 << 40);
        assert_eq!(infer_grid_base(40, &words, &tops), Some(-8));
        assert_eq!(infer_grid_base(40, &words[..42], &tops), None);
        assert_eq!(infer_grid_base(40, &[0; 43], &[None; 256]), None);
        assert_eq!(infer_grid_base(40, &words, &[Some(i32::MAX); 256]), None);
    }

    #[test]
    fn parses_palette_format_chunk() {
        // 1.13-1.17: Level.Sections with Palette/BlockStates, Level.Biomes
        // per-column bytes. One real section plus a negative-Y (cave) section
        // that must be dropped, and an air section to test the padding.
        let sections = vec![
            palette_section(0, vec!["minecraft:stone", "minecraft:grass_block"], {
                // block (3,2,1) -> index 531 -> long 33, bit 12 (4 bits per block).
                let mut data = vec![0; 256 * 8];
                data[33 * 8 + 6] = 0x10;
                data
            }),
            palette_section(-1, vec!["minecraft:deepslate"], Vec::new()),
            palette_section(15, vec!["minecraft:air"], Vec::new()),
        ];
        let mut biomes = vec![0u8; 256];
        biomes[4 * 16 + 3] = 2;
        let root = level_root(0, 0, sections, Nbt::ByteArray(biomes));

        let chunk = Chunk::parse(&root).unwrap();
        assert_eq!(chunk.format, ChunkFormat::Palette);
        assert_eq!(chunk.x, 0);
        assert_eq!(chunk.z, 0);
        assert_eq!(chunk.y_min, 0);
        // -1 section dropped, 0..15 padded -> 16 sections.
        assert_eq!(chunk.sections.len(), 16);

        let bottom = &chunk.sections[0];
        assert_eq!(bottom.block_palette.len(), 2);
        assert_eq!(bottom.block_palette[0].name, "minecraft:stone");
        assert_eq!(bottom.block_palette_index(0, 0, 0), Some(0));
        assert_eq!(bottom.block_palette_index(3, 2, 1), Some(1));

        // Biome column (x=3, z=4) -> id 2.
        let biomes = chunk.legacy_biomes.as_ref().unwrap();
        assert_eq!(biomes.biome_id(3, 4, 0), 2);
        assert_eq!(biomes.biome_id(0, 0, 0), 0);
    }

    #[test]
    fn integer_biome_columns_do_not_depend_on_height() {
        let mut columns = vec![0i32; 256];
        columns[4 * 16 + 3] = 19;
        columns[4 * 16 + 2] = 4;
        let bytes: Vec<_> = columns.iter().flat_map(|v| v.to_be_bytes()).collect();
        for biomes in [Nbt::IntArray(columns), Nbt::ByteArray(bytes)] {
            let root = level_root(
                0,
                0,
                vec![palette_section(0, vec!["minecraft:stone"], Vec::new())],
                biomes,
            );
            let chunk = Chunk::parse(&root).unwrap();
            let biomes = chunk.legacy_biomes.as_ref().unwrap();
            for y in [0, 63, 255] {
                assert_eq!(biomes.biome_id(3, 4, y), 19);
                assert_eq!(biomes.biome_id(2, 4, y), 4);
            }
        }
    }

    #[test]
    fn numeric_biome_tints_use_zero_for_out_of_range_ids() {
        for id in [i32::MIN, -1, 0, 1, 127, 128, 254, 255, 256, 65537, i32::MAX] {
            let expected = if (0..=255).contains(&id) { id as u8 } else { 0 };
            for (version, count) in [(1976, 256), (2730, 1024)] {
                let bytes = id.to_be_bytes().repeat(count);
                for array in [Nbt::IntArray(vec![id; count]), Nbt::ByteArray(bytes)] {
                    let level = Nbt::Compound(vec![("Biomes".into(), array)]);
                    let biomes = legacy_biomes_from(&level, Some(version)).unwrap();
                    assert_eq!(biomes.biome_id(15, 15, 255), expected, "{id}");
                }
            }
        }
    }

    #[test]
    fn parses_grid_biomes() {
        // 1.15-1.17 store biomes as 1024 ints (or byte-encoded ints).
        let mut grid = vec![0i32; 1024];
        grid[(64 >> 2) * 16 + (9 >> 2) * 4 + (5 >> 2)] = 12;
        let root = level_root(
            0,
            0,
            vec![palette_section(0, vec!["minecraft:stone"], Vec::new())],
            Nbt::IntArray(grid),
        );
        let chunk = Chunk::parse(&root).unwrap();
        let biomes = chunk.legacy_biomes.as_ref().unwrap();
        // biome_id(x, z, y_abs): x=5, z=9, y=64 -> cell 16*16 + 2*4 + 1.
        assert_eq!(biomes.biome_id(5, 9, 64), 12);
        assert_eq!(biomes.biome_id(0, 0, 0), 0);

        let mut bytes = vec![0u8; 4096];
        bytes[2 * 4] = 0x00;
        bytes[2 * 4 + 3] = 7;
        let root = level_root(
            0,
            0,
            vec![palette_section(0, vec!["minecraft:stone"], Vec::new())],
            Nbt::ByteArray(bytes),
        );
        let chunk = Chunk::parse(&root).unwrap();
        let biomes = chunk.legacy_biomes.as_ref().unwrap();
        // Byte-encoded int at grid index 2 (x=8, z=0, y=0) = 0x00000007 = 7.
        assert_eq!(biomes.biome_id(8, 0, 0), 7);
    }

    fn legacy_with_add(add: Nbt<'_>) -> Nbt<'_> {
        let mut blocks = vec![0u8; 4096];
        blocks[0] = 1;
        blocks[1] = 255;
        let mut data = vec![0u8; 2048];
        data[0] = 0xf3;
        let section = Nbt::Compound(vec![
            ("Y".into(), Nbt::Int(0)),
            ("Blocks".into(), Nbt::ByteArray(blocks)),
            ("Data".into(), Nbt::ByteArray(data)),
            ("Add".into(), add),
        ]);
        level_root(0, 0, vec![section], Nbt::ByteArray(vec![0; 256]))
    }

    #[test]
    fn legacy_add_combines_high_id_and_metadata_nibbles() {
        let mut add = vec![0; 2048];
        add[0] = 0xf1;
        add[2047] = 0x20;
        let root = legacy_with_add(Nbt::ByteArray(add));
        let chunk = Chunk::parse(&root).unwrap();
        let section = &chunk.sections[0];
        assert_eq!(section.legacy_block_id(0, 0, 0), Some(0x1013));
        assert_eq!(section.legacy_block_id(1, 0, 0), Some(0xffff));
        assert_eq!(section.legacy_block_id(2, 0, 0), Some(0));
        assert_eq!(section.legacy_block_id(15, 15, 15), Some(0x2000));
    }

    #[test]
    fn legacy_add_rejects_malformed_arrays() {
        for add in [
            Nbt::ByteArray(vec![0; 2047]),
            Nbt::ByteArray(vec![0; 2049]),
            Nbt::Int(1),
        ] {
            assert!(Chunk::parse(&legacy_with_add(add)).is_err());
        }
    }

    #[test]
    fn parses_legacy_pre_flattening_chunk() {
        // 1.9-1.12: Level.Sections with Blocks/Data byte arrays.
        let mut blocks = vec![0u8; 4096];
        let mut data = vec![0u8; 2048];
        blocks[0] = 1; // block (0,0,0): id 1, index 0
        blocks[257] = 5; // block (1,1,0): id 5, index 1*256 + 0*16 + 1
        data[0] = 0x03; // index 0 (even): low nibble = 3
        data[128] = 0x50; // index 257 (odd): high nibble = 5

        let section = Nbt::Compound(vec![
            ("Y".into(), Nbt::Int(0)),
            ("Blocks".into(), Nbt::ByteArray(blocks)),
            ("Data".into(), Nbt::ByteArray(data)),
        ]);
        let mut biomes = vec![0u8; 256];
        biomes[3 * 16 + 7] = 9;
        let root = level_root(0, 0, vec![section], Nbt::ByteArray(biomes));

        let chunk = Chunk::parse(&root).unwrap();
        assert_eq!(chunk.format, ChunkFormat::Legacy);

        let bottom = &chunk.sections[0];
        assert_eq!(bottom.legacy_block_id(0, 0, 0), Some(0x13)); // (1<<4)|3
        assert_eq!(bottom.legacy_block_id(1, 1, 0), Some(0x55)); // (5<<4)|5
        assert_eq!(bottom.legacy_block_id(2, 0, 0), Some(0x00));

        let biomes = chunk.legacy_biomes.as_ref().unwrap();
        assert_eq!(biomes.biome_id(7, 3, 0), 9);
    }

    #[test]
    fn wrapped_section_palettes_span_the_whole_dimension() {
        let section = |y| {
            Nbt::Compound(vec![
                ("Y".into(), Nbt::Byte(y)),
                (
                    "block_states".into(),
                    Nbt::Compound(vec![(
                        "palette".into(),
                        Nbt::List(vec![name("minecraft:grass_block")]),
                    )]),
                ),
                (
                    "biomes".into(),
                    Nbt::Compound(vec![(
                        "palette".into(),
                        Nbt::List(vec![Nbt::String("minecraft:swamp".into())]),
                    )]),
                ),
            ])
        };
        for (version, origin) in [(2834, None), (2838, Some(-8)), (2841, Some(0))] {
            let bottom = origin.unwrap_or(-4);
            let mut level = vec![
                ("xPos".into(), Nbt::Int(-23)),
                ("zPos".into(), Nbt::Int(5)),
                (
                    "Sections".into(),
                    Nbt::List(vec![section(19), section(bottom), section(bottom - 1)]),
                ),
            ];
            if let Some(y) = origin {
                level.push(("yPos".into(), Nbt::Int(i32::from(y))));
            }
            let root = Nbt::Compound(vec![
                ("DataVersion".into(), Nbt::Int(version)),
                ("Level".into(), Nbt::Compound(level)),
            ]);
            let chunk = Chunk::parse(&root).unwrap();
            assert_eq!(chunk.format, ChunkFormat::Modern);
            assert_eq!((chunk.x, chunk.z), (-23, 5));
            assert_eq!(chunk.y_min, i32::from(bottom));
            assert_eq!(chunk.top_y(), 320);
            assert_eq!(chunk.sections.len(), (20 - bottom) as usize);
            assert!(!chunk.section_has_content(&chunk.sections[1]));
            for index in [0, chunk.sections.len() - 1] {
                let row = &chunk.sections[index];
                assert_eq!(row.y, chunk.y_min + index as i32);
                assert_eq!(row.block_palette[0].name, "minecraft:grass_block");
                assert_eq!(row.biome_palette, ["minecraft:swamp"]);
            }
        }
    }

    #[test]
    fn parses_modern_chunk() {
        // 1.18+: root-level lowercase sections.
        let root = Nbt::Compound(vec![
            ("xPos".into(), Nbt::Int(0)),
            ("zPos".into(), Nbt::Int(0)),
            ("yPos".into(), Nbt::Int(-4)),
            (
                "sections".into(),
                Nbt::List(vec![Nbt::Compound(vec![
                    ("Y".into(), Nbt::Int(-4)),
                    (
                        "block_states".into(),
                        Nbt::Compound(vec![(
                            "palette".into(),
                            Nbt::List(vec![name("minecraft:air")]),
                        )]),
                    ),
                ])]),
            ),
        ]);
        let chunk = Chunk::parse(&root).unwrap();
        assert_eq!(chunk.format, ChunkFormat::Modern);
        assert_eq!(chunk.y_min, -4);
        assert_eq!(chunk.sections.len(), 1);
    }

    fn modern_chunk(palette: Nbt<'_>) -> Nbt<'_> {
        Nbt::Compound(vec![
            ("xPos".into(), Nbt::Int(0)),
            ("zPos".into(), Nbt::Int(0)),
            ("yPos".into(), Nbt::Int(0)),
            (
                "sections".into(),
                Nbt::List(vec![Nbt::Compound(vec![
                    ("Y".into(), Nbt::Int(0)),
                    (
                        "block_states".into(),
                        Nbt::Compound(vec![("palette".into(), palette)]),
                    ),
                ])]),
            ),
        ])
    }

    #[test]
    fn parses_26_3_string_palette() {
        // 26.3: every block in the section is in its default state, so the
        // palette is a plain list of block ids.
        let root = modern_chunk(Nbt::List(vec![
            Nbt::String("minecraft:air".into()),
            Nbt::String("minecraft:stone".into()),
        ]));
        let chunk = Chunk::parse(&root).unwrap();
        let palette = &chunk.sections[0].block_palette;
        assert_eq!(palette[0].name, "minecraft:air");
        assert_eq!(palette[1].name, "minecraft:stone");
        assert!(palette[1].properties.is_empty());
    }

    #[test]
    fn parses_26_3_wrapped_default_state() {
        // 26.3: default-state block in a mixed palette is wrapped as
        // `{"": id}` because NBT lists are homogeneous.
        let root = modern_chunk(Nbt::List(vec![Nbt::Compound(vec![(
            "".into(),
            Nbt::String("minecraft:oak_stairs".into()),
        )])]));
        let chunk = Chunk::parse(&root).unwrap();
        let entry = &chunk.sections[0].block_palette[0];
        assert_eq!(entry.name, "minecraft:oak_stairs");
        assert!(entry.properties.is_empty());
    }

    #[test]
    fn parses_26_3_id_and_properties() {
        // 26.3: blocks with a stored state use `id`/`properties`.
        let root = modern_chunk(Nbt::List(vec![Nbt::Compound(vec![
            ("id".into(), Nbt::String("minecraft:oak_log".into())),
            (
                "properties".into(),
                Nbt::Compound(vec![("axis".into(), Nbt::String("x".into()))]),
            ),
        ])]));
        let chunk = Chunk::parse(&root).unwrap();
        let entry = &chunk.sections[0].block_palette[0];
        assert_eq!(entry.name, "minecraft:oak_log");
        assert_eq!(
            entry.properties,
            vec![("axis".to_string(), "x".to_string())]
        );
    }

    /// Packs palette indices per long, LSB-first and without crossing a long
    /// boundary, which is the layout section containers use.
    fn pack_indices(values: &[(usize, u64)], bits: usize, longs: usize) -> Nbt<'static> {
        let per_long = 64 / bits;
        let mut data = vec![0i64; longs];
        for (index, value) in values {
            let long = index / per_long;
            let offset = (index % per_long) * bits;
            data[long] |= (*value << offset) as i64;
        }
        long_array_tag(&data)
    }

    fn modern_with_biomes<'a>(biome_palette: Vec<&'a str>, biome_data: Nbt<'a>) -> Nbt<'a> {
        Nbt::Compound(vec![
            ("xPos".into(), Nbt::Int(0)),
            ("zPos".into(), Nbt::Int(0)),
            ("yPos".into(), Nbt::Int(0)),
            (
                "sections".into(),
                Nbt::List(vec![Nbt::Compound(vec![
                    ("Y".into(), Nbt::Int(0)),
                    (
                        "block_states".into(),
                        Nbt::Compound(vec![(
                            "palette".into(),
                            Nbt::List(vec![name("minecraft:stone")]),
                        )]),
                    ),
                    (
                        "biomes".into(),
                        Nbt::Compound(vec![
                            (
                                "palette".into(),
                                Nbt::List(
                                    biome_palette
                                        .into_iter()
                                        .map(|biome| Nbt::String(biome.into()))
                                        .collect(),
                                ),
                            ),
                            ("data".into(), biome_data),
                        ]),
                    ),
                ])]),
            ),
        ])
    }

    #[test]
    fn pending_biomes_use_the_saved_noise_grid_only_until_upscaling() {
        for (version, status, expected) in [
            (5115_i32, "noise_biomes", "plains"),
            (5116, "noise_biomes", "desert"),
            (5136, "minecraft:noise_biomes", "desert"),
            (5141, "minecraft:full", "plains"),
        ] {
            let mut bytes = b"\x0a\0\0\x03\0\x0bDataVersion".to_vec();
            bytes.extend(version.to_be_bytes());
            bytes.extend(b"\x08\0\x06status");
            bytes.extend((status.len() as u16).to_be_bytes());
            bytes.extend(status.as_bytes());
            for name in ["xPos", "yPos", "zPos"] {
                bytes.extend(b"\x03\0\x04");
                bytes.extend(name.as_bytes());
                bytes.extend([0; 4]);
            }
            bytes.extend(b"\x09\0\x08sections\x0a\0\0\0\x01\x01\0\x01Y\0");
            for (field, value) in [("biomes", "plains"), ("noise_biomes", "desert")] {
                bytes.extend([10, 0, field.len() as u8]);
                bytes.extend(field.as_bytes());
                bytes.extend(b"\x09\0\x07palette\x08\0\0\0\x01\0\x06");
                bytes.extend(value.as_bytes());
                bytes.push(0);
            }
            bytes.extend([0, 0]);
            let root = crate::nbt::read_terrain(&bytes).unwrap();
            let chunk = Chunk::parse(&root).unwrap();
            assert_eq!(chunk.sections[0].biome_palette, [expected]);
        }
    }

    #[test]
    fn maps_4x4x4_biome_cells() {
        // 1.18-26.3: 64 cells per section, so a 3-entry palette (2 bits) is
        // packed into 2 longs.
        let root = modern_with_biomes(
            vec![
                "minecraft:plains",
                "minecraft:dripstone_caves",
                "minecraft:snowy_taiga",
            ],
            pack_indices(&[(0, 2), (21, 1)], 2, 2),
        );
        let section = &Chunk::parse(&root).unwrap().sections[0];
        assert_eq!(section.biome_palette_index(0, 0, 0), Some(2));
        // Cell 21 at 4-block resolution: (x=1, y=1, z=1).
        assert_eq!(section.biome_palette_index(5, 6, 7), Some(1));
        assert_eq!(section.biome_palette_index(3, 2, 1), Some(2));
    }

    #[test]
    fn maps_per_block_biomes() {
        // 26.4: one biome per block, 4096 entries, so the same 2-bit width is
        // packed into 128 longs rather than 2.
        let root = modern_with_biomes(
            vec![
                "minecraft:plains",
                "minecraft:dripstone_caves",
                "minecraft:snowy_taiga",
            ],
            pack_indices(&[(0, 1), (3 * 256 + 2 * 16 + 1, 2)], 2, 128),
        );
        let section = &Chunk::parse(&root).unwrap().sections[0];
        assert_eq!(section.biome_palette_index(0, 0, 0), Some(1));
        // (1, 3, 2) now has its own entry instead of sharing cell (0, 0, 0).
        assert_eq!(section.biome_palette_index(1, 3, 2), Some(2));
        assert_eq!(section.biome_palette_index(2, 3, 2), Some(0));
    }
}
