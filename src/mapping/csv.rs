//! Pre-flattening (1.9-1.12) block and biome CSV parser.
//!
//! This adapter understands MCA Selector's two CSVs: `colors.csv` keyed by
//! `(block id; data; hex color)` and `biome_colors.csv` keyed by numeric biome
//! id with grass/foliage/water tints. It produces the same [`ColorTable`]
//! model as the JSON adapter.

use std::collections::{HashMap, HashSet};

use crate::color::{BiomeDef, BlockDef, ColorTable, TintKind, UNKNOWN_LEGACY_BLOCK};
use crate::error::WorldError;

// Pre-flattening block ids that receive a biome tint, from MCA Selector's
// ColorMapping_15w32a.
const LEGACY_GRASS_IDS: &[u16] = &[2, 31, 104, 105, 175];
const LEGACY_FOLIAGE_IDS: &[u16] = &[18, 106, 161];
const LEGACY_WATER_IDS: &[u16] = &[8, 9];
const LEGACY_TRANSPARENT_IDS: &[u16] = &[0, 166, 217];

impl ColorTable {
    /// Loads the pre-flattening block/biome CSVs (Minecraft 1.9-1.12).
    pub fn load_pre_flattening(
        colors_csv: &str,
        biome_csv: &str,
    ) -> Result<ColorTable, WorldError> {
        // Allocate only as many metadata entries as each ID needs. For
        // sparse 12-bit IDs the intervening empty rows own no storage.
        let mut rows: Vec<Vec<BlockDef>> = Vec::new();
        for (line_no, line) in colors_csv.lines().enumerate() {
            let mut fields = line.split(';');
            let id = parse_csv_u16(fields.next(), "block id", line_no)?;
            let data = parse_csv_u16(fields.next(), "block data", line_no)?;
            let hex = fields.next().ok_or_else(|| {
                WorldError::Color(format!("colors.csv line {} missing color", line_no))
            })?;
            let color = u32::from_str_radix(hex, 16).map_err(|_| {
                WorldError::Color(format!("colors.csv line {} invalid hex '{hex}'", line_no))
            })?;
            let tint = if LEGACY_GRASS_IDS.contains(&id) {
                TintKind::Grass
            } else if LEGACY_FOLIAGE_IDS.contains(&id) {
                TintKind::Foliage
            } else if LEGACY_WATER_IDS.contains(&id) {
                TintKind::Water
            } else {
                TintKind::None
            };
            let def = BlockDef {
                color,
                tint,
                transparent: LEGACY_TRANSPARENT_IDS.contains(&id),
                water: LEGACY_WATER_IDS.contains(&id),
                foliage: LEGACY_FOLIAGE_IDS.contains(&id),
            };
            let key = (id << 4) | data;
            let id = usize::from(key >> 4);
            let meta = usize::from(key & 15);
            if id >= rows.len() {
                rows.resize_with(id + 1, Vec::new);
            }
            let row = &mut rows[id];
            if meta >= row.len() {
                row.resize(meta + 1, UNKNOWN_LEGACY_BLOCK);
            }
            row[meta] = def;
        }

        let mut legacy_biomes: Vec<Option<BiomeDef>> = (0..256).map(|_| None).collect();
        for (line_no, line) in biome_csv.lines().enumerate() {
            let mut fields = line.split(';');
            let id = parse_csv_u16(fields.next(), "biome id", line_no)? as usize;
            let def = parse_biome_fields(&mut fields, line_no)?;
            if let Some(slot) = legacy_biomes.get_mut(id) {
                *slot = Some(def);
            }
        }

        Ok(ColorTable {
            blocks: HashMap::new(),
            transparent: Vec::new(),
            water: Vec::new(),
            foliage: Vec::new(),
            biomes: Vec::new(),
            known: HashSet::new(),
            legacy_biomes: Some(legacy_biomes),
            legacy_blocks: Some(rows.into_iter().map(Vec::into_boxed_slice).collect()),
            id: ColorTable::next_id(),
        })
    }
}

/// Parses a `u16` CSV field with an error message.
fn parse_csv_u16(field: Option<&str>, what: &str, line: usize) -> Result<u16, WorldError> {
    field
        .ok_or_else(|| WorldError::Color(format!("csv line {} missing {what}", line)))?
        .trim()
        .parse()
        .map_err(|_| WorldError::Color(format!("csv line {} invalid {what}", line)))
}

/// Parses the 3-4 tint colors that follow a biome id in `biome_colors.csv`.
fn parse_biome_fields(
    fields: &mut dyn Iterator<Item = &str>,
    line: usize,
) -> Result<BiomeDef, WorldError> {
    let mut parse = |what: &str| -> Result<u32, WorldError> {
        let hex = fields
            .next()
            .ok_or_else(|| {
                WorldError::Color(format!("biome_colors.csv line {line} missing {what}"))
            })?
            .trim();
        u32::from_str_radix(hex, 16).map_err(|_| {
            WorldError::Color(format!(
                "biome_colors.csv line {line} invalid {what} color '{hex}'"
            ))
        })
    };
    Ok(BiomeDef {
        grass: parse("grass")?,
        foliage: parse("foliage")?,
        water: parse("water")?,
        dry_foliage: 0,
    })
}
