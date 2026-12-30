//! Color mapping model.
//!
//! A [`ColorTable`] is the resolved, in-memory color source used by the
//! renderer: block name + properties -> [`BlockDef`], biome name/id ->
//! [`BiomeDef`]. It contains no serialization or file-system knowledge; the
//! parsers live in [`crate::mapping`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Which biome tint should be multiplied into a block's base color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TintKind {
    None,
    Grass,
    Foliage,
    Water,
    DryFoliage,
}

/// A resolved, render-ready description of a single block state.
#[derive(Clone, Copy, Debug)]
pub struct BlockDef {
    /// Base color, `0xRRGGBB` (alpha applied separately during rendering).
    pub color: u32,
    /// Biome tint to apply on top of the base color.
    pub tint: TintKind,
    pub transparent: bool,
    pub water: bool,
    /// Foliage marker (used by the caves renderer in MCA Selector).
    pub foliage: bool,
}

// Missing numeric block states render opaque black. Use the same value
// both for gaps within a metadata row and for absent rows.
pub(crate) const UNKNOWN_LEGACY_BLOCK: BlockDef = BlockDef {
    color: 0,
    tint: TintKind::None,
    transparent: false,
    water: false,
    foliage: false,
};

/// Tint colors of a single biome.
#[derive(Clone, Copy, Debug, Default)]
pub struct BiomeDef {
    pub grass: u32,
    pub foliage: u32,
    pub water: u32,
    pub dry_foliage: u32,
}

/// Multiplies two colors channel-wise, the way vanilla tinting works:
/// `base * tint / 255` per channel.
pub fn apply_tint(base: u32, tint: u32) -> u32 {
    let r = ((tint >> 16 & 0xFF) * (base >> 16 & 0xFF)) >> 8;
    let g = ((tint >> 8 & 0xFF) * (base >> 8 & 0xFF)) >> 8;
    let b = ((tint & 0xFF) * (base & 0xFF)) >> 8;
    (r << 16) | (g << 8) | b
}

/// Biome index used to signal "unknown biome" in chunk palettes.
pub const UNKNOWN_BIOME: u16 = u16::MAX;

/// Default tints used when a biome is unknown (vanilla plains colors).
const DEFAULT_GRASS_TINT: u32 = 0x91bd59;
const DEFAULT_FOLIAGE_TINT: u32 = 0x77ab2f;
const DEFAULT_WATER_TINT: u32 = 0x3f76e4;

impl BiomeDef {
    // MCA Selector's 1.13–1.17 numeric tint tables start with black
    // entries. An alpha byte distinguishes explicit black from an
    // unset channel (zero), which requests the default plains tint.
    pub(crate) const BLACK: Self = Self {
        grass: 0xff00_0000,
        foliage: 0xff00_0000,
        water: 0xff00_0000,
        dry_foliage: 0xff00_0000,
    };

    /// Resolves the tint color for a tint kind, falling back to the foliage
    /// tint for dry foliage and the plains default when unset.
    pub fn tint(&self, kind: TintKind) -> u32 {
        let color = match kind {
            TintKind::Grass => {
                if self.grass == 0 {
                    DEFAULT_GRASS_TINT
                } else {
                    self.grass
                }
            }
            TintKind::Foliage => {
                if self.foliage == 0 {
                    DEFAULT_FOLIAGE_TINT
                } else {
                    self.foliage
                }
            }
            TintKind::Water => {
                if self.water == 0 {
                    DEFAULT_WATER_TINT
                } else {
                    self.water
                }
            }
            TintKind::DryFoliage => {
                if self.dry_foliage != 0 {
                    self.dry_foliage
                } else {
                    self.tint(TintKind::Foliage)
                }
            }
            TintKind::None => 0xFFFFFF,
        };
        color & 0x00ff_ffff
    }
}

/// A parsed color mapping table for one Minecraft version.
#[derive(Debug)]
pub struct ColorTable {
    /// Versions with only biome changes reuse the same resolved block states.
    pub(crate) blocks: Arc<BlockPalette>,
    /// Biome name -> tints, kept sorted so indices are stable & deterministic.
    pub(crate) biomes: Vec<(String, BiomeDef)>,
    /// Tints keyed by numeric biome id (Minecraft 1.9-1.17 used integer biome
    /// ids instead of namespaced names). Each table includes its own defaults
    /// for unassigned slots.
    pub(crate) legacy_biomes: Option<Vec<BiomeDef>>,
    /// Pre-flattening block colors indexed by numeric ID, then metadata.
    pub(crate) legacy_blocks: Option<Vec<Box<[BlockDef]>>>,
    /// Monotonic identity, used by the chunk cache to invalidate resolved
    /// palette colors when the active table changes.
    pub(crate) id: u64,
}

#[derive(Debug)]
pub(crate) enum StateColors {
    /// A single color for all states of the block.
    Single(BlockDef),
    /// Per-property-state colors plus a fallback default.
    ///
    /// `keys` are the property names that participate in the state colors,
    /// sorted. A chunk's properties are filtered to them before matching, so
    /// properties that do not affect the rendered texture (for example
    /// `occupied` on beds) do not prevent a match.
    Multi {
        keys: Vec<String>,
        states: HashMap<String, BlockDef>,
        default: BlockDef,
    },
}

pub(crate) type BlockPalette = HashMap<String, StateColors>;

const UNKNOWN_BLOCK: BlockDef = BlockDef {
    color: 0xFFFFFF,
    ..UNKNOWN_LEGACY_BLOCK
};

/// Apply the runtime properties once to both fallback and explicit states.
/// Property-only names such as air are known even without a color entry.
pub(crate) fn prepare_blocks(
    mut blocks: BlockPalette,
    transparent: &[String],
    water: &[String],
    foliage: &[String],
) -> Arc<BlockPalette> {
    let mut mark = |names: &[String], set: fn(&mut BlockDef)| {
        for name in names {
            match blocks
                .entry(name.clone())
                .or_insert(StateColors::Single(UNKNOWN_BLOCK))
            {
                StateColors::Single(def) => set(def),
                StateColors::Multi {
                    states, default, ..
                } => {
                    set(default);
                    for def in states.values_mut() {
                        set(def);
                    }
                }
            }
        }
    };
    mark(transparent, |def| def.transparent = true);
    mark(water, |def| def.water = true);
    mark(foliage, |def| def.foliage = true);
    Arc::new(blocks)
}

static NEXT_TABLE_ID: AtomicU64 = AtomicU64::new(1);

impl ColorTable {
    /// Allocates the identity used by caches that resolve palette colors.
    pub(crate) fn next_id() -> u64 {
        NEXT_TABLE_ID.fetch_add(1, Ordering::Relaxed)
    }

    /// Identity of this table instance.
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// Whether the table can color a block without falling back to white.
    ///
    /// Unknown blocks are what [`crate::RenderResult::unknown_blocks`] reports:
    /// blocks added after the embedded table for the world's version, or a
    /// palette encoding this build does not understand (an empty name).
    pub fn is_known(&self, name: &str) -> bool {
        !name.is_empty() && self.blocks.contains_key(name)
    }

    /// Resolves a block (name + optional properties) into a render block.
    pub fn resolve_block(&self, name: &str, properties: &[(&str, &str)]) -> BlockDef {
        match self.blocks.get(name) {
            Some(StateColors::Single(def)) => *def,
            Some(StateColors::Multi {
                keys,
                states,
                default,
            }) => {
                let when = canonical_when(properties, keys);
                *states.get(&when).unwrap_or(default)
            }
            None => UNKNOWN_BLOCK,
        }
    }

    /// Resolves a biome name into an index usable with [`ColorTable::biome`].
    pub fn resolve_biome(&self, name: &str) -> u16 {
        self.biomes
            .binary_search_by(|(n, _)| n.as_str().cmp(name))
            .map(|i| i as u16)
            .unwrap_or(UNKNOWN_BIOME)
    }

    /// Returns the tint definition for a biome index.
    pub fn biome(&self, index: u16) -> BiomeDef {
        self.biomes
            .get(index as usize)
            .map(|(_, b)| *b)
            .unwrap_or_default()
    }

    /// Returns the tint definition for a numeric biome id (1.9-1.17 worlds).
    pub fn legacy_biome(&self, id: u8) -> BiomeDef {
        self.legacy_biomes
            .as_ref()
            .and_then(|biomes| biomes.get(id as usize))
            .copied()
            .unwrap_or_default()
    }

    /// Resolves a pre-flattening block key `(block_id << 4) | data` into a
    /// render block (1.9-1.12 worlds). Unknown keys render opaque black,
    /// matching MCA Selector's fallback.
    pub fn resolve_legacy_block(&self, key: u16) -> BlockDef {
        self.legacy_blocks
            .as_ref()
            .and_then(|rows| rows.get(usize::from(key >> 4)))
            .and_then(|row| row.get(usize::from(key & 15)))
            .copied()
            .unwrap_or(UNKNOWN_LEGACY_BLOCK)
    }

    /// Number of registered biomes.
    pub fn biome_count(&self) -> usize {
        self.biomes.len()
    }
}

/// Canonical key for a block state: only the properties that participate in
/// the color table's state entries, sorted by name and rendered as
/// `a=1,b=2`.
fn canonical_when(properties: &[(&str, &str)], keys: &[String]) -> String {
    if keys.is_empty() {
        return String::new();
    }
    let mut parts: Vec<String> = properties
        .iter()
        .filter(|(key, _)| keys.binary_search_by(|k| k.as_str().cmp(key)).is_ok())
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    parts.sort_unstable();
    parts.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_colors_keep_metadata_gaps_overrides_and_extended_ids() {
        let table = ColorTable::load_pre_flattening(
            "0;0;000000\n2;15;123456\n2;1;111111\n2;1;abcdef\n9;2;445566\n4095;15;778899",
            "",
        )
        .unwrap();
        for key in 0..=u16::MAX {
            let block = table.resolve_legacy_block(key);
            let (color, tint, transparent, water) = match key {
                0 => (0, TintKind::None, true, false),
                0x21 => (0xabcdef, TintKind::Grass, false, false),
                0x2f => (0x123456, TintKind::Grass, false, false),
                0x92 => (0x445566, TintKind::Water, false, true),
                0xffff => (0x778899, TintKind::None, false, false),
                _ => (0, TintKind::None, false, false),
            };
            assert_eq!(
                (
                    block.color,
                    block.tint,
                    block.transparent,
                    block.water,
                    block.foliage
                ),
                (color, tint, transparent, water, false),
                "legacy key {key:#06x}"
            );
        }
    }

    #[test]
    fn apply_tint_matches_vanilla() {
        // vanilla uses (a*b)>>8 per channel: 255*255>>8 = 254
        assert_eq!(apply_tint(0xFFFFFF, 0xFFFFFF), 0xFEFEFE);
        // grass block grey (0x939393) * plains grass (0x91bd59)
        // r: 0x93*0x91>>8 = 0x53, g: 0x93*0xbd>>8 = 0x6c, b: 0x93*0x59>>8 = 0x33
        assert_eq!(apply_tint(0x939393, 0x91bd59), 0x536c33);
    }
}
