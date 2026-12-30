//! Decoder for the per-version color mapping JSON.
//!
//! This is an adapter: it knows the MCA Selector JSON layout (base64 Java
//! `BitSet` state keys, property tint bitmasks, numeric or namespaced biome
//! tints) and turns it into the dependency-free [`ColorTable`] model.
//!
//! The `ColorTable::load*` constructors live here as well, so the inner color
//! model stays free of `serde_json` and base64 decoding.

mod base64;

use std::collections::{BTreeSet, HashMap};

use serde_json::Value;

use crate::color::{prepare_blocks, BiomeDef, BlockDef, ColorTable, StateColors, TintKind};
use crate::error::WorldError;

// BlockColor.properties bits (from the JSON).
const PROP_GRASS_TINT: u64 = 0x02;
const PROP_FOLIAGE_TINT: u64 = 0x04;
const PROP_WATER: u64 = 0x08;
const PROP_DRY_FOLIAGE_TINT: u64 = 0x80;

impl ColorTable {
    /// Loads the color table from the raw JSON contents (1.18+, namespaced
    /// biome tints).
    pub fn load(colors_json: &str, properties_json: &str) -> Result<ColorTable, WorldError> {
        Self::load_json(colors_json, properties_json, false)
    }

    /// Loads a color table with numeric biome IDs (Minecraft 1.13-1.17).
    /// Unassigned slots in this format give tinted blocks an opaque black color.
    pub fn load_legacy(colors_json: &str, properties_json: &str) -> Result<ColorTable, WorldError> {
        Self::load_json(colors_json, properties_json, true)
    }

    fn load_json(
        colors_json: &str,
        properties_json: &str,
        legacy_tints: bool,
    ) -> Result<ColorTable, WorldError> {
        let colors: Value = serde_json::from_str(colors_json)
            .map_err(|e| WorldError::Color(format!("failed to parse colors json: {e}")))?;
        let properties: Value = serde_json::from_str(properties_json).map_err(|e| {
            WorldError::Color(format!("failed to parse color properties json: {e}"))
        })?;

        let state_bits = parse_state_bits(colors.get("states"))?;
        let blocks = parse_block_states(colors.get("colors"), &state_bits)?;
        let (biomes, legacy_biomes) = if legacy_tints {
            (Vec::new(), Some(parse_legacy_biomes(colors.get("tints"))?))
        } else {
            let mut biomes = parse_biomes(colors.get("tints"))?;
            // Sort by name so indices are deterministic.
            biomes.sort_by(|a, b| a.0.cmp(&b.0));
            (biomes, None)
        };

        if !legacy_tints && !biomes.iter().any(|(n, _)| n == "minecraft:plains") {
            return Err(WorldError::Color(
                "missing minecraft:plains biome tint".to_string(),
            ));
        }

        let transparent = parse_string_list(properties.get("transparent"));
        let water = parse_string_list(properties.get("water"));
        let foliage = parse_string_list(properties.get("foliage"));

        Ok(ColorTable {
            blocks: prepare_blocks(blocks, &transparent, &water, &foliage),
            biomes,
            legacy_biomes,
            legacy_blocks: None,
            id: ColorTable::next_id(),
        })
    }
}

fn parse_state_bits(value: Option<&Value>) -> Result<HashMap<u16, (String, String)>, WorldError> {
    let mut out = HashMap::new();
    let value =
        value.ok_or_else(|| WorldError::Color("colors json missing 'states'".to_string()))?;
    let obj = value
        .as_object()
        .ok_or_else(|| WorldError::Color("'states' is not an object".to_string()))?;
    for (property, values) in obj {
        let values = values
            .as_object()
            .ok_or_else(|| WorldError::Color(format!("state '{property}' is not an object")))?;
        for (value, bit) in values {
            let bit = bit
                .as_u64()
                .ok_or_else(|| WorldError::Color("state bit is not an integer".to_string()))?;
            out.insert(bit as u16, (property.clone(), value.clone()));
        }
    }
    Ok(out)
}

fn parse_block_states(
    value: Option<&Value>,
    state_bits: &HashMap<u16, (String, String)>,
) -> Result<HashMap<String, StateColors>, WorldError> {
    let mut out = HashMap::new();
    let value =
        value.ok_or_else(|| WorldError::Color("colors json missing 'colors'".to_string()))?;
    let obj = value
        .as_object()
        .ok_or_else(|| WorldError::Color("'colors' is not an object".to_string()))?;
    for (name, entry) in obj {
        let def = if entry.is_string() {
            StateColors::Single(parse_block_def(entry)?)
        } else {
            let obj = entry
                .as_object()
                .ok_or_else(|| WorldError::Color(format!("block color '{name}' is invalid")))?;
            if let Some(states) = obj.get("states") {
                // Per-state colors: keys are base64-encoded Java BitSets over
                // the global property-bit table. Normalize them to canonical
                // `a=1,b=2` keys so state matching is semantic rather than
                // positional.
                let states_obj = states.as_object().ok_or_else(|| {
                    WorldError::Color(format!("block color states '{name}' is invalid"))
                })?;
                let mut state_colors = HashMap::new();
                let mut keys: BTreeSet<String> = BTreeSet::new();
                for (encoded, color) in states_obj {
                    let bits = base64::decode_bit_set(encoded)?;
                    let mut props: Vec<(String, String)> = Vec::with_capacity(bits.len());
                    for bit in bits {
                        let (property, value) = state_bits.get(&bit).ok_or_else(|| {
                            WorldError::Color(format!(
                                "block '{name}' references unknown state bit {bit}"
                            ))
                        })?;
                        props.push((property.clone(), value.clone()));
                    }
                    props.sort();
                    for (property, _) in &props {
                        keys.insert(property.clone());
                    }
                    let when = props
                        .iter()
                        .map(|(property, value)| format!("{property}={value}"))
                        .collect::<Vec<_>>()
                        .join(",");
                    state_colors.insert(when, parse_block_def(color)?);
                }
                let default =
                    match obj.get("default") {
                        Some(d) => parse_block_def(d)?,
                        None => state_colors.values().next().copied().ok_or_else(|| {
                            WorldError::Color(format!("no color for block '{name}'"))
                        })?,
                    };
                StateColors::Multi {
                    keys: keys.into_iter().collect(),
                    states: state_colors,
                    default,
                }
            } else {
                StateColors::Single(parse_block_def(entry)?)
            }
        };
        out.insert(name.clone(), def);
    }
    Ok(out)
}

fn parse_block_def(value: &Value) -> Result<BlockDef, WorldError> {
    if value.is_string() {
        let color = parse_hex(value)?;
        Ok(BlockDef {
            color,
            tint: TintKind::None,
            transparent: false,
            water: false,
            foliage: false,
        })
    } else {
        let obj = value
            .as_object()
            .ok_or_else(|| WorldError::Color("invalid block color".to_string()))?;
        let color = match obj.get("color") {
            Some(c) => parse_hex(c)?,
            None => 0xFFFFFF,
        };
        let props = obj.get("properties").and_then(|p| p.as_u64()).unwrap_or(0);
        let tint = if props & PROP_GRASS_TINT != 0 {
            TintKind::Grass
        } else if props & PROP_FOLIAGE_TINT != 0 {
            TintKind::Foliage
        } else if props & PROP_WATER != 0 {
            TintKind::Water
        } else if props & PROP_DRY_FOLIAGE_TINT != 0 {
            TintKind::DryFoliage
        } else {
            TintKind::None
        };
        Ok(BlockDef {
            color,
            tint,
            transparent: false,
            water: false,
            foliage: false,
        })
    }
}

fn parse_biomes(value: Option<&Value>) -> Result<Vec<(String, BiomeDef)>, WorldError> {
    let mut out = Vec::new();
    let value =
        value.ok_or_else(|| WorldError::Color("colors json missing 'tints'".to_string()))?;
    let obj = value
        .as_object()
        .ok_or_else(|| WorldError::Color("'tints' is not an object".to_string()))?;
    for (name, tints) in obj {
        out.push((name.clone(), parse_biome_def(tints)?));
    }
    Ok(out)
}

/// Parses tints keyed by numeric biome id (1.13-1.17 color tables).
fn parse_legacy_biomes(value: Option<&Value>) -> Result<Vec<BiomeDef>, WorldError> {
    let mut out = vec![BiomeDef::BLACK; 256];
    let value =
        value.ok_or_else(|| WorldError::Color("colors json missing 'tints'".to_string()))?;
    let obj = value
        .as_object()
        .ok_or_else(|| WorldError::Color("'tints' is not an object".to_string()))?;
    for (id, tints) in obj {
        let id = id
            .parse::<usize>()
            .map_err(|_| WorldError::Color(format!("invalid biome id '{id}'")))?;
        if let Some(slot) = out.get_mut(id) {
            *slot = parse_biome_def(tints)?;
        }
    }
    Ok(out)
}

fn parse_biome_def(tints: &Value) -> Result<BiomeDef, WorldError> {
    let arr = tints
        .as_array()
        .ok_or_else(|| WorldError::Color("biome tints is not an array".to_string()))?;
    let mut def = BiomeDef::default();
    if let Some(v) = arr.first() {
        def.grass = parse_hex(v)?;
    }
    if let Some(v) = arr.get(1) {
        def.foliage = parse_hex(v)?;
    }
    if let Some(v) = arr.get(2) {
        def.water = parse_hex(v)?;
    }
    if let Some(v) = arr.get(3) {
        def.dry_foliage = parse_hex(v)?;
    }
    Ok(def)
}

fn parse_string_list(value: Option<&Value>) -> Vec<String> {
    match value.and_then(|v| v.as_array()) {
        Some(arr) => arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect(),
        None => Vec::new(),
    }
}

fn parse_hex(value: &Value) -> Result<u32, WorldError> {
    let s = value
        .as_str()
        .ok_or_else(|| WorldError::Color("color is not a hex string".to_string()))?;
    u32::from_str_radix(s, 16).map_err(|_| WorldError::Color(format!("invalid hex color '{s}'")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_bit_set_basic() {
        // Java BitSet with bits {0, 8} -> bytes [0x01, 0x01] -> base64 "AQE="
        let bits = base64::decode_bit_set("AQE=").unwrap();
        assert_eq!(bits, vec![0, 8]);
    }

    #[test]
    fn decode_bit_set_leaf_states() {
        // BitSet with bits {0, 16, 48} -> bytes 01 00 01 00 00 00 01 -> base64 "AQABAAAAAQ=="
        let bits = base64::decode_bit_set("AQABAAAAAQ==").unwrap();
        assert_eq!(bits, vec![0, 16, 48]);
    }

    #[test]
    fn decode_bit_set_from_real_mapping() {
        // A real per-state key from colors_21w37a.json.
        let bits = base64::decode_bit_set("AgAAAAACAAAAAAAQ").unwrap();
        assert!(!bits.is_empty());
        assert!(bits.windows(2).all(|w| w[0] < w[1]), "sorted set bits");
    }

    const PROPERTIES: &str = r#"{"transparent":["minecraft:air"]}"#;

    fn inline_table(colors: &str) -> ColorTable {
        ColorTable::load(colors, PROPERTIES).unwrap()
    }

    #[test]
    fn absent_numeric_slots_differ_from_unset_channels() {
        let data = r#"{"states": {}, "colors": {}, "tints": {"255": ["123456"]}}"#;
        let table = ColorTable::load_legacy(data, "{}").unwrap();
        let registered = table.legacy_biome(255);
        assert_eq!(registered.tint(TintKind::Grass), 0x123456);
        assert_eq!(
            registered.tint(TintKind::Water),
            BiomeDef::default().tint(TintKind::Water)
        );
        for kind in [TintKind::Grass, TintKind::Foliage, TintKind::Water] {
            assert_eq!(table.legacy_biome(254).tint(kind), 0);
        }
    }

    #[test]
    fn runtime_flags_cover_states_defaults_and_names_without_colors() {
        let colors = r#"{
            "states": {"age": {"young": 0}},
            "colors": {
                "example:plant": {"default": "127788", "states": {"AQ==": "aabbcc"}},
                "example:stone": "111111"
            },
            "tints": {"minecraft:plains": ["91bd59", "77ab2f", "3f76e4"]}
        }"#;
        let properties = r#"{
            "transparent": ["example:plant", "example:air", "example:plant"],
            "water": ["example:air", "example:stone"],
            "foliage": ["example:plant"]
        }"#;
        let table = ColorTable::load(colors, properties).unwrap();
        let state = table.resolve_block("example:plant", &[("age", "young")]);
        let fallback = table.resolve_block("example:plant", &[]);
        assert_eq!(state.color, 0xaabbcc);
        assert_eq!(fallback.color, 0x127788);
        for def in [state, fallback] {
            assert!(def.transparent && def.foliage && !def.water);
        }
        assert!(table.is_known("example:air"));
        let air = table.resolve_block("example:air", &[]);
        assert!(air.water && air.transparent && !air.foliage);
        assert_eq!(air.color, 0xffffff);
        let stone = table.resolve_block("example:stone", &[]);
        assert_eq!(stone.color, 0x111111);
        assert!(stone.water && !stone.transparent && !stone.foliage);
        let unknown = table.resolve_block("example:unknown", &[]);
        assert!(!table.is_known("example:unknown"));
        assert_eq!(unknown.color, 0xffffff);
        assert!(!unknown.water && !unknown.transparent && !unknown.foliage);
    }

    #[test]
    fn canonical_state_keys_ignore_irrelevant_properties() {
        // `occupied` has a bit in the global table but the bed's color
        // entries only depend on `facing` and `part`. The canonical matcher
        // must filter it out instead of requiring it in the key.
        //
        // bits {facing=north(0), part=foot(2)} -> byte 0b101 -> base64 "BQ=="
        let colors = r#"{
            "states": {
                "facing": {"north": 0, "south": 1},
                "part": {"foot": 2, "head": 3},
                "occupied": {"false": 4, "true": 5}
            },
            "colors": {
                "minecraft:red_bed": {
                    "default": "b8807e",
                    "states": {"BQ==": "b22f28"}
                }
            },
            "tints": {
                "minecraft:plains": ["91bd59", "77ab2f", "3f76e4"]
            }
        }"#;
        let table = inline_table(colors);

        let foot = table.resolve_block(
            "minecraft:red_bed",
            &[("facing", "north"), ("part", "foot"), ("occupied", "false")],
        );
        assert_eq!(foot.color, 0xb22f28);

        let head = table.resolve_block(
            "minecraft:red_bed",
            &[("facing", "north"), ("part", "head"), ("occupied", "false")],
        );
        assert_eq!(head.color, 0xb8807e);

        // Missing a relevant property falls back to the default.
        let no_part = table.resolve_block(
            "minecraft:red_bed",
            &[("facing", "north"), ("occupied", "false")],
        );
        assert_eq!(no_part.color, 0xb8807e);
    }

    #[test]
    fn loads_simple_blocks_and_biomes() {
        let colors = r#"{
            "states": {},
            "colors": {
                "minecraft:stone": "7d7d7d",
                "minecraft:grass_block": {"color": "939393", "properties": 2},
                "minecraft:air": "000000"
            },
            "tints": {"minecraft:plains": ["91bd59", "77ab2f", "3f76e4"]}
        }"#;
        let table = inline_table(colors);

        assert_eq!(table.resolve_block("minecraft:stone", &[]).color, 0x7d7d7d);
        assert_eq!(
            table.resolve_block("minecraft:grass_block", &[]).tint,
            TintKind::Grass
        );
        assert!(table.resolve_block("minecraft:air", &[]).transparent);
        assert!(table.is_known("minecraft:air"));
        assert!(!table.is_known("minecraft:not_a_real_block"));

        let plains = table.resolve_biome("minecraft:plains");
        assert_ne!(plains, crate::color::UNKNOWN_BIOME);
        assert_eq!(table.biome(plains).grass, 0x91bd59);
    }
}
