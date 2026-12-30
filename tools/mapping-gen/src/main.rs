//! Maintainer tool for the embedded color mapping data.
//!
//! Two jobs:
//!
//! 1. `--import`: read the per-version MCA Selector color JSON files and write
//!    canonical per-version deltas to `data/mapping/versions/`.
//! 2. `--compile` / `--check`: compile those deltas (plus
//!    `data/mapping/color_properties.json` and the pre-flattening CSVs) into
//!    the compressed blob embedded by the crate.
//!
//! The canonical form uses semantic block-state keys (`facing=north,part=foot`)
//! instead of positional Java `BitSet`s, so a block definition only changes
//! when its color actually changes. The compiler interns definitions and
//! collapses each block's history into a version timeline.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;
use std::process::ExitCode;

use flate2::write::ZlibEncoder;
use flate2::Compression;
use serde_json::{json, Map, Value};

const SCHEMA: u32 = 1;
const PRE_FLATTENING_LABEL: &str = "1.9-1.12";

/// Canonical block/biome definitions for one version, keyed by name (or
/// numeric legacy biome id).
type VersionMap = BTreeMap<String, Value>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum BiomeKeys {
    Names,
    Ids,
}

impl BiomeKeys {
    fn as_str(self) -> &'static str {
        match self {
            BiomeKeys::Names => "names",
            BiomeKeys::Ids => "ids",
        }
    }
}

struct VersionSpec {
    label: &'static str,
    min_data_version: i32,
    /// Path under the raw mapping directory used by `--import`.
    /// A native delta has no corresponding raw file.
    raw: Option<&'static str>,
    biome_keys: BiomeKeys,
}

/// Version manifest, in ascending `min_data_version` order.
///
/// Adding a Minecraft version: add its color JSON, add one entry here, run
/// `--import` and `--compile`, then commit the delta and the new blob.
const VERSIONS: &[VersionSpec] = &[
    VersionSpec {
        label: "1.13",
        min_data_version: 1451,
        raw: Some("java_1_13/colors_17w47a.json"),
        biome_keys: BiomeKeys::Ids,
    },
    VersionSpec {
        label: "1.14",
        min_data_version: 1901,
        raw: Some("java_1_14/colors_18w43a.json"),
        biome_keys: BiomeKeys::Ids,
    },
    VersionSpec {
        label: "1.15",
        min_data_version: 2200,
        raw: Some("java_1_15/colors_19w34a.json"),
        biome_keys: BiomeKeys::Ids,
    },
    VersionSpec {
        label: "1.16",
        min_data_version: 2504,
        raw: Some("java_1_16/colors_20w06a.json"),
        biome_keys: BiomeKeys::Ids,
    },
    VersionSpec {
        label: "1.17",
        min_data_version: 2681,
        raw: Some("java_1_17/colors_20w45a.json"),
        biome_keys: BiomeKeys::Ids,
    },
    VersionSpec {
        // The source labeled 21w37a already uses the release biome names.
        // Preserve the two earlier registries as native deltas on import.
        label: "21w37a",
        min_data_version: 2834,
        raw: None,
        biome_keys: BiomeKeys::Names,
    },
    VersionSpec {
        label: "21w40a",
        min_data_version: 2838,
        raw: None,
        biome_keys: BiomeKeys::Names,
    },
    VersionSpec {
        label: "1.18",
        min_data_version: 2843,
        raw: Some("java_1_18/colors_21w37a.json"),
        biome_keys: BiomeKeys::Names,
    },
    VersionSpec {
        label: "1.19",
        min_data_version: 3080,
        raw: Some("java_1_19/colors_22w11a.json"),
        biome_keys: BiomeKeys::Names,
    },
    VersionSpec {
        label: "1.20",
        min_data_version: 3207,
        raw: Some("java_1_20/colors_23w12a.json"),
        biome_keys: BiomeKeys::Names,
    },
    VersionSpec {
        label: "1.21",
        min_data_version: 3940,
        raw: Some("java_1_21/colors_24w18a.json"),
        biome_keys: BiomeKeys::Names,
    },
    VersionSpec {
        label: "1.21.5",
        min_data_version: 4536,
        raw: Some("java_1_21/colors_25w32a.json"),
        biome_keys: BiomeKeys::Names,
    },
    VersionSpec {
        label: "26.1",
        min_data_version: 4764,
        raw: Some("java_26/colors_26.1-snapshot-1.json"),
        biome_keys: BiomeKeys::Names,
    },
    VersionSpec {
        label: "26.2",
        min_data_version: 4883,
        raw: Some("java_26/colors_26.2-snapshot-1.json"),
        biome_keys: BiomeKeys::Names,
    },
    VersionSpec {
        label: "26.3",
        min_data_version: 4998,
        raw: Some("java_26/colors_26.3-snapshot-1.json"),
        biome_keys: BiomeKeys::Names,
    },
    VersionSpec {
        label: "26.4",
        min_data_version: 5122,
        raw: None,
        biome_keys: BiomeKeys::Names,
    },
];

enum Command {
    Import {
        raw: String,
        data: String,
    },
    Compile {
        data: String,
        blob: String,
        check: bool,
    },
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("mapping-gen: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_command(&args)? {
        Command::Import { raw, data } => import(Path::new(&raw), Path::new(&data)),
        Command::Compile { data, blob, check } => {
            let bytes = compile(Path::new(&data))?;
            let blob = Path::new(&blob);
            if check {
                let existing = fs::read(blob).map_err(|e| format!("{}: {e}", blob.display()))?;
                if existing == bytes {
                    println!(
                        "mapping blob is up to date ({} bytes compressed)",
                        bytes.len()
                    );
                    return Ok(());
                }
                return Err(format!(
                    "{} is stale (committed {} bytes, generated {} bytes); \
                     run --compile and commit the result",
                    blob.display(),
                    existing.len(),
                    bytes.len()
                ));
            }
            if let Some(parent) = blob.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            fs::write(blob, &bytes).map_err(|e| format!("{}: {e}", blob.display()))?;
            println!(
                "wrote {} ({} bytes compressed)",
                blob.display(),
                bytes.len()
            );
            Ok(())
        }
    }
}

fn parse_command(args: &[String]) -> Result<Command, String> {
    let Some(mode) = args.first().map(String::as_str) else {
        return Err(usage());
    };
    let value = |name: &str| -> Result<String, String> {
        args.iter()
            .position(|arg| arg == name)
            .and_then(|index| args.get(index + 1))
            .cloned()
            .ok_or_else(|| format!("missing {name}\n{}", usage()))
    };
    match mode {
        "--import" => Ok(Command::Import {
            raw: value("--raw")?,
            data: value("--data")?,
        }),
        "--compile" | "--check" => Ok(Command::Compile {
            data: value("--data")?,
            blob: value("--blob")?,
            check: mode == "--check",
        }),
        other => Err(format!("unknown command '{other}'\n{}", usage())),
    }
}

fn usage() -> String {
    "usage:\n  \
     mapping-gen --import --raw <mca-json-dir> --data <data/mapping>\n  \
     mapping-gen --compile --data <data/mapping> --blob <src/mapping/mapping.bin.zlib>\n  \
     mapping-gen --check --data <data/mapping> --blob <src/mapping/mapping.bin.zlib>"
        .to_string()
}

// --- canonicalization (import) -------------------------------------------

/// Writes one canonical delta file per version, computed against the previous
/// version.
fn import(raw: &Path, data: &Path) -> Result<(), String> {
    let versions_dir = data.join("versions");
    fs::create_dir_all(&versions_dir).map_err(|e| e.to_string())?;

    let mut prev_blocks: BTreeMap<String, Value> = BTreeMap::new();
    let mut prev_biomes: BTreeMap<String, Value> = BTreeMap::new();

    for spec in VERSIONS {
        let Some(relative) = spec.raw else {
            let doc = read_delta(data, spec)?;
            (prev_blocks, prev_biomes) = apply_delta(&prev_blocks, &prev_biomes, &doc)?;
            continue;
        };
        let raw_path = raw.join(relative);
        let text =
            fs::read_to_string(&raw_path).map_err(|e| format!("{}: {e}", raw_path.display()))?;
        let value: Value =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", raw_path.display()))?;
        let (mut blocks, biomes) = canonical_version(&value)?;
        if spec.label == "26.3" {
            // The compact format gets its defaults directly from the
            // registry at compile time. Avoid emitting an entire layout
            // just because the raw export picked a different fallback.
            for (name, def) in &mut blocks {
                if let Some(old) = prev_blocks.get(name) {
                    if def.get("states").is_some() && def.get("states") == old.get("states") {
                        def["default"] = old["default"].clone();
                    }
                }
            }
            // The source table predates the addition of concrete shapes.
            // Each shape uses precisely the same texture as its full block.
            let shapes: Vec<_> = blocks
                .iter()
                .filter(|(name, _)| name.ends_with("_concrete"))
                .flat_map(|(name, def)| {
                    ["stairs", "slab"].map(|shape| (format!("{name}_{shape}"), def.clone()))
                })
                .collect();
            for (name, def) in shapes {
                blocks.entry(name).or_insert(def);
            }
        }

        let doc = json!({
            "label": spec.label,
            "min_data_version": spec.min_data_version,
            "biome_keys": spec.biome_keys.as_str(),
            "blocks": diff(&prev_blocks, &blocks),
            "biomes": diff(&prev_biomes, &biomes),
        });
        let out = versions_dir.join(format!("{}.json", spec.label));
        let mut text = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
        text.push('\n');
        fs::write(&out, text).map_err(|e| format!("{}: {e}", out.display()))?;
        println!(
            "{}: {} blocks, {} biomes",
            spec.label,
            blocks.len(),
            biomes.len()
        );

        prev_blocks = blocks;
        prev_biomes = biomes;
    }
    Ok(())
}

fn diff(prev: &VersionMap, cur: &VersionMap) -> Value {
    let mut added = Map::new();
    let mut changed = Map::new();
    let mut removed = Vec::new();
    for (name, def) in cur {
        match prev.get(name) {
            None => {
                added.insert(name.clone(), def.clone());
            }
            Some(old) if old != def => {
                changed.insert(name.clone(), def.clone());
            }
            Some(_) => {}
        }
    }
    for name in prev.keys() {
        if !cur.contains_key(name) {
            removed.push(name.clone());
        }
    }
    json!({"added": added, "changed": changed, "removed": removed})
}

fn canonical_version(colors: &Value) -> Result<(VersionMap, VersionMap), String> {
    let state_bits = parse_state_bits(colors.get("states"))?;

    let colors_obj = colors
        .get("colors")
        .and_then(Value::as_object)
        .ok_or_else(|| "missing 'colors' object".to_string())?;
    let mut blocks = BTreeMap::new();
    for (name, entry) in colors_obj {
        blocks.insert(name.clone(), canonical_block(entry, &state_bits)?);
    }

    let tints = colors
        .get("tints")
        .and_then(Value::as_object)
        .ok_or_else(|| "missing 'tints' object".to_string())?;
    let mut biomes = BTreeMap::new();
    for (key, tints) in tints {
        biomes.insert(key.clone(), canonical_tints(tints)?);
    }

    Ok((blocks, biomes))
}

fn parse_state_bits(value: Option<&Value>) -> Result<HashMap<u16, (String, String)>, String> {
    let mut out = HashMap::new();
    let obj = value
        .and_then(Value::as_object)
        .ok_or_else(|| "missing 'states' object".to_string())?;
    for (property, values) in obj {
        let values = values
            .as_object()
            .ok_or_else(|| format!("state '{property}' is not an object"))?;
        for (value, bit) in values {
            let bit = bit
                .as_u64()
                .ok_or_else(|| format!("state bit '{property}={value}' is not an integer"))?;
            out.insert(bit as u16, (property.clone(), value.clone()));
        }
    }
    Ok(out)
}

fn canonical_block(
    entry: &Value,
    state_bits: &HashMap<u16, (String, String)>,
) -> Result<Value, String> {
    if entry.is_string() {
        return canonical_leaf(entry);
    }
    let obj = entry
        .as_object()
        .ok_or_else(|| "block entry is neither a string nor an object".to_string())?;
    let Some(states) = obj.get("states") else {
        return canonical_leaf(entry);
    };
    let states = states
        .as_object()
        .ok_or_else(|| "block 'states' is not an object".to_string())?;
    let mut map = BTreeMap::new();
    for (encoded, color) in states {
        let when = decode_when(encoded, state_bits)?;
        map.insert(when, canonical_leaf(color)?);
    }
    let default = match obj.get("default") {
        Some(default) => canonical_leaf(default)?,
        // All shipped tables have an explicit default; fall back to the first
        // canonical state if a hand-written table does not.
        None => map
            .values()
            .next()
            .cloned()
            .ok_or_else(|| "block has states but no default".to_string())?,
    };
    Ok(json!({"default": default, "states": map}))
}

fn canonical_leaf(value: &Value) -> Result<Value, String> {
    let (color, props) = if let Some(color) = value.as_str() {
        (parse_hex(color)?, 0u64)
    } else {
        let obj = value
            .as_object()
            .ok_or_else(|| "block color is not a string or object".to_string())?;
        let color = match obj.get("color") {
            Some(color) => parse_hex(
                color
                    .as_str()
                    .ok_or_else(|| "block color is not a string".to_string())?,
            )?,
            None => 0xFFFFFF,
        };
        let props = obj.get("properties").and_then(Value::as_u64).unwrap_or(0);
        (color, props)
    };
    Ok(json!({"color": format!("{color:06x}"), "tint": tint_name(props)}))
}

fn tint_name(props: u64) -> &'static str {
    if props & 0x02 != 0 {
        "grass"
    } else if props & 0x04 != 0 {
        "foliage"
    } else if props & 0x08 != 0 {
        "water"
    } else if props & 0x80 != 0 {
        "dry_foliage"
    } else {
        "none"
    }
}

fn tint_code(name: &str) -> Result<u8, String> {
    match name {
        "none" => Ok(0),
        "grass" => Ok(1),
        "foliage" => Ok(2),
        "water" => Ok(3),
        "dry_foliage" => Ok(4),
        other => Err(format!("unknown tint '{other}'")),
    }
}

fn canonical_tints(value: &Value) -> Result<Value, String> {
    let arr = value
        .as_array()
        .ok_or_else(|| "biome tints is not an array".to_string())?;
    let mut out = Vec::with_capacity(4);
    for index in 0..4 {
        let color = arr
            .get(index)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        out.push(Value::String(color));
    }
    Ok(Value::Array(out))
}

fn decode_when(
    encoded: &str,
    state_bits: &HashMap<u16, (String, String)>,
) -> Result<String, String> {
    let mut props = Vec::new();
    for bit in base64_bits(encoded)? {
        let (property, value) = state_bits
            .get(&bit)
            .ok_or_else(|| format!("state references unknown bit {bit}"))?;
        props.push(format!("{property}={value}"));
    }
    props.sort();
    Ok(props.join(","))
}

fn parse_hex(value: &str) -> Result<u32, String> {
    u32::from_str_radix(value, 16).map_err(|_| format!("invalid hex color '{value}'"))
}

/// Decodes the base64 Java `BitSet` keys used by the MCA Selector mapping
/// files. Kept local to the tool: the runtime adapter has its own copy.
fn base64_bits(encoded: &str) -> Result<Vec<u16>, String> {
    let mut bytes = Vec::with_capacity(encoded.len() / 4 * 3);
    let mut buf: u32 = 0;
    let mut nbits = 0u32;
    for byte in encoded.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            other => return Err(format!("invalid base64 character '{other}'")),
        };
        buf = (buf << 6) | u32::from(value);
        nbits += 6;
        if nbits >= 8 {
            nbits -= 8;
            bytes.push((buf >> nbits) as u8);
        }
    }
    let mut bits = Vec::new();
    for (index, byte) in bytes.iter().enumerate() {
        for bit in 0..8 {
            if byte & (1 << bit) != 0 {
                bits.push((index * 8 + bit) as u16);
            }
        }
    }
    Ok(bits)
}

// --- compilation ----------------------------------------------------------

struct Interner {
    defs: Vec<Value>,
    def_index: BTreeMap<String, usize>,
    layouts: Vec<Value>,
    layout_index: BTreeMap<String, usize>,
    tints: Vec<Value>,
    tint_index: BTreeMap<String, usize>,
}

impl Interner {
    fn new() -> Interner {
        Interner {
            defs: Vec::new(),
            def_index: BTreeMap::new(),
            layouts: Vec::new(),
            layout_index: BTreeMap::new(),
            tints: Vec::new(),
            tint_index: BTreeMap::new(),
        }
    }

    /// Interns a leaf definition (`{"color": "...", "tint": "..."}`).
    fn leaf(&mut self, def: &Value) -> Result<usize, String> {
        let color = parse_hex(
            def.get("color")
                .and_then(Value::as_str)
                .ok_or_else(|| "leaf definition missing color".to_string())?,
        )?;
        let tint = tint_code(
            def.get("tint")
                .and_then(Value::as_str)
                .ok_or_else(|| "leaf definition missing tint".to_string())?,
        )?;
        let key = format!("{color}:{tint}");
        if let Some(index) = self.def_index.get(&key) {
            return Ok(*index);
        }
        let index = self.defs.len();
        self.defs.push(json!([color, tint]));
        self.def_index.insert(key, index);
        Ok(index)
    }

    /// Interns a block layout: a default leaf plus canonical state entries.
    fn layout(&mut self, def: &Value) -> Result<usize, String> {
        let (default, states) = match def.get("states") {
            Some(states) => {
                let default = def
                    .get("default")
                    .ok_or_else(|| "block layout missing default".to_string())?;
                let default = self.leaf(default)?;
                let mut entries = BTreeMap::new();
                for (when, state) in states
                    .as_object()
                    .ok_or_else(|| "block layout states is not an object".to_string())?
                {
                    entries.insert(when.clone(), self.leaf(state)?);
                }
                (default, entries)
            }
            None => (self.leaf(def)?, BTreeMap::new()),
        };
        let states = entries_to_json(states);
        // The default is part of the layout identity: two blocks can share the
        // same empty state map but different defaults.
        let key = format!(
            "{default}:{}",
            serde_json::to_string(&states).map_err(|e| e.to_string())?
        );
        if let Some(index) = self.layout_index.get(&key) {
            return Ok(*index);
        }
        let index = self.layouts.len();
        self.layouts
            .push(json!({"default": default, "states": states}));
        self.layout_index.insert(key, index);
        Ok(index)
    }

    fn tint(&mut self, tints: &Value) -> Result<usize, String> {
        let arr = tints
            .as_array()
            .ok_or_else(|| "biome tints is not an array".to_string())?;
        let mut colors = [0u32; 4];
        for (index, color) in colors.iter_mut().enumerate() {
            let value = arr.get(index).and_then(Value::as_str).unwrap_or("").trim();
            *color = if value.is_empty() {
                0
            } else {
                parse_hex(value)?
            };
        }
        let key = colors
            .iter()
            .map(|c| format!("{c:06x}"))
            .collect::<Vec<_>>()
            .join(":");
        if let Some(index) = self.tint_index.get(&key) {
            return Ok(*index);
        }
        let index = self.tints.len();
        self.tints.push(json!(colors));
        self.tint_index.insert(key, index);
        Ok(index)
    }
}

fn entries_to_json(entries: BTreeMap<String, usize>) -> Value {
    Value::Array(
        entries
            .into_iter()
            .map(|(when, index)| json!([when, index]))
            .collect(),
    )
}

fn read_delta(data: &Path, spec: &VersionSpec) -> Result<Value, String> {
    let path = data.join("versions").join(format!("{}.json", spec.label));
    let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let doc: Value = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    if doc.get("label").and_then(Value::as_str) != Some(spec.label) {
        return Err(format!(
            "{}: label does not match {}",
            path.display(),
            spec.label
        ));
    }
    if doc.get("min_data_version").and_then(Value::as_i64) != Some(i64::from(spec.min_data_version))
    {
        return Err(format!(
            "{}: min_data_version does not match {}",
            path.display(),
            spec.min_data_version
        ));
    }
    Ok(doc)
}

// In compact palettes, an omitted property compound means the block's
// default state. Select its color once while compiling the timeline.
fn compact_defaults(
    blocks: &mut VersionMap,
    defaults: &BTreeMap<String, String>,
) -> Result<(), String> {
    for (name, def) in blocks {
        if let Some(states) = def.get("states") {
            let key = defaults
                .get(name)
                .ok_or_else(|| format!("missing default state for {name}"))?;
            let color = states
                .get(key)
                .ok_or_else(|| format!("unknown default state for {name}: {key}"))?;
            def["default"] = color.clone();
        }
    }
    Ok(())
}

/// Compiles the canonical deltas into the compressed blob.
fn compile(data: &Path) -> Result<Vec<u8>, String> {
    let defaults =
        fs::read_to_string(data.join("compact_defaults.json")).map_err(|e| e.to_string())?;
    let defaults = serde_json::from_str(&defaults).map_err(|e| e.to_string())?;
    let mut version_blocks: Vec<VersionMap> = Vec::new();
    let mut version_biomes: Vec<VersionMap> = Vec::new();
    let mut prev_blocks = BTreeMap::new();
    let mut prev_biomes = BTreeMap::new();

    for spec in VERSIONS {
        let doc = read_delta(data, spec)?;
        let (mut blocks, biomes) = apply_delta(&prev_blocks, &prev_biomes, &doc)?;
        if spec.min_data_version >= 4998 {
            compact_defaults(&mut blocks, &defaults)?;
        }
        version_blocks.push(blocks.clone());
        version_biomes.push(biomes.clone());
        prev_blocks = blocks;
        prev_biomes = biomes;
    }

    let mut interner = Interner::new();

    // Block timelines, indexed by compiled version index (1-based, 1.9-1.12 is
    // index 0 and has no named block data).
    let mut names: BTreeSet<String> = BTreeSet::new();
    for blocks in &version_blocks {
        names.extend(blocks.keys().cloned());
    }
    let mut compiled_blocks = Map::new();
    for name in names {
        let mut timeline = Vec::new();
        let mut last: Option<usize> = None;
        for (index, blocks) in version_blocks.iter().enumerate() {
            let version_index = (index + 1) as i64;
            let layout = match blocks.get(&name) {
                Some(def) => Some(interner.layout(def)?),
                None => None,
            };
            if layout == last {
                continue;
            }
            timeline.push(json!([
                version_index,
                layout.map(|value| value as i64).unwrap_or(-1)
            ]));
            last = layout;
        }
        compiled_blocks.insert(name, Value::Array(timeline));
    }

    // Biome timelines for versions keyed by names.
    let mut biome_names: BTreeSet<String> = BTreeSet::new();
    for (index, spec) in VERSIONS.iter().enumerate() {
        if spec.biome_keys == BiomeKeys::Names {
            biome_names.extend(version_biomes[index].keys().cloned());
        }
    }
    let mut compiled_biomes = Map::new();
    for name in biome_names {
        let mut timeline = Vec::new();
        let mut last: Option<usize> = None;
        for (index, spec) in VERSIONS.iter().enumerate() {
            if spec.biome_keys != BiomeKeys::Names {
                continue;
            }
            let version_index = (index + 1) as i64;
            let tint = match version_biomes[index].get(&name) {
                Some(tints) => Some(interner.tint(tints)?),
                None => None,
            };
            if tint == last {
                continue;
            }
            timeline.push(json!([
                version_index,
                tint.map(|value| value as i64).unwrap_or(-1)
            ]));
            last = tint;
        }
        compiled_biomes.insert(name, Value::Array(timeline));
    }

    // Legacy (numeric biome id) tints, one array per compiled version.
    let mut legacy_biomes = vec![Value::Array(Vec::new())];
    for (index, spec) in VERSIONS.iter().enumerate() {
        let mut entries = Vec::new();
        if spec.biome_keys == BiomeKeys::Ids {
            for (id, tints) in &version_biomes[index] {
                let id: u16 = id
                    .parse()
                    .map_err(|_| format!("{}: invalid legacy biome id '{id}'", spec.label))?;
                let tint = interner.tint(tints)?;
                entries.push(json!([id, tint]));
            }
            entries.sort_by_key(|entry| entry[0].as_u64());
        }
        legacy_biomes.push(Value::Array(entries));
    }

    let properties = load_properties(data)?;
    let pre_flattening = load_pre_flattening(data)?;

    let mut versions = vec![json!({
        "label": PRE_FLATTENING_LABEL,
        "min_data_version": 0,
        "kind": "pre_flattening",
    })];
    for spec in VERSIONS {
        versions.push(json!({
            "label": spec.label,
            "min_data_version": spec.min_data_version,
            "kind": "blocks",
            "biome_keys": spec.biome_keys.as_str(),
        }));
    }

    let doc = json!({
        "schema": SCHEMA,
        "versions": versions,
        "defs": interner.defs,
        "layouts": interner.layouts,
        "blocks": compiled_blocks,
        "tints": interner.tints,
        "biomes": compiled_biomes,
        "legacy_biomes": legacy_biomes,
        "properties": properties,
        "pre_flattening": pre_flattening,
    });
    let raw = serde_json::to_vec(&doc).map_err(|e| e.to_string())?;
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
    std::io::Write::write_all(&mut encoder, &raw).map_err(|e| e.to_string())?;
    let compressed = encoder.finish().map_err(|e| e.to_string())?;
    println!(
        "compiled {} versions: {} block names, {} leaf defs, {} layouts, {} tints; {} -> {} bytes",
        VERSIONS.len() + 1,
        doc["blocks"].as_object().map(Map::len).unwrap_or(0),
        doc["defs"].as_array().map(Vec::len).unwrap_or(0),
        doc["layouts"].as_array().map(Vec::len).unwrap_or(0),
        doc["tints"].as_array().map(Vec::len).unwrap_or(0),
        raw.len(),
        compressed.len()
    );
    Ok(compressed)
}

fn apply_delta(
    prev_blocks: &VersionMap,
    prev_biomes: &VersionMap,
    doc: &Value,
) -> Result<(VersionMap, VersionMap), String> {
    Ok((
        apply_map_delta(prev_blocks, doc.get("blocks"))?,
        apply_map_delta(prev_biomes, doc.get("biomes"))?,
    ))
}

fn apply_map_delta(prev: &VersionMap, delta: Option<&Value>) -> Result<VersionMap, String> {
    let delta = delta
        .and_then(Value::as_object)
        .ok_or_else(|| "delta missing object".to_string())?;
    let mut cur = prev.clone();
    for key in ["added", "changed"] {
        if let Some(entries) = delta.get(key).and_then(Value::as_object) {
            for (name, def) in entries {
                cur.insert(name.clone(), def.clone());
            }
        }
    }
    if let Some(removed) = delta.get("removed").and_then(Value::as_array) {
        for name in removed {
            let name = name
                .as_str()
                .ok_or_else(|| "'removed' contains a non-string".to_string())?;
            cur.remove(name);
        }
    }
    Ok(cur)
}

fn load_properties(data: &Path) -> Result<Value, String> {
    let path = data.join("color_properties.json");
    let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let value: Value =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let list = |key: &str| -> Value {
        value
            .get(key)
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()))
    };
    Ok(json!({
        "transparent": list("transparent"),
        "water": list("water"),
        "foliage": list("foliage"),
    }))
}

fn load_pre_flattening(data: &Path) -> Result<Value, String> {
    let colors = fs::read_to_string(data.join("pre_flattening/colors.csv"))
        .map_err(|e| format!("pre_flattening/colors.csv: {e}"))?;
    let biomes = fs::read_to_string(data.join("pre_flattening/biome_colors.csv"))
        .map_err(|e| format!("pre_flattening/biome_colors.csv: {e}"))?;
    Ok(pre_flattening_tables(&colors, &biomes))
}

fn pre_flattening_tables(colors: &str, biomes: &str) -> Value {
    // These tables are embedded verbatim. Git can check them out with CRLF
    // on Windows, but the compiled blob must match an LF checkout.
    json!({
        "colors_csv": colors.replace("\r\n", "\n"),
        "biome_colors_csv": biomes.replace("\r\n", "\n"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_csv_is_independent_of_checkout_line_endings() {
        let colors = "0;0;000000\n1;0;7d7d7d\n";
        let biomes = "0;8eb971;71a74d;3f76e4\n1;91bd59;77ab2f;3f76e4";
        let windows =
            pre_flattening_tables(&colors.replace('\n', "\r\n"), &biomes.replace('\n', "\r\n"));
        assert_eq!(windows["colors_csv"], colors);
        assert_eq!(windows["biome_colors_csv"], biomes);
        assert_eq!(windows, pre_flattening_tables(colors, biomes));
    }

    #[test]
    fn decodes_bitset_state_keys() {
        let mut bits = HashMap::new();
        bits.insert(0, ("facing".to_string(), "north".to_string()));
        bits.insert(2, ("part".to_string(), "foot".to_string()));
        // bits {0, 2} -> 0b101 -> base64 "BQ=="
        assert_eq!(
            decode_when("BQ==", &bits).unwrap(),
            "facing=north,part=foot"
        );
    }

    #[test]
    fn diff_keeps_only_real_changes() {
        let mut prev = BTreeMap::new();
        prev.insert("same".to_string(), json!({"color": "000000"}));
        prev.insert("changed".to_string(), json!({"color": "111111"}));
        prev.insert("removed".to_string(), json!({"color": "222222"}));

        let mut cur = BTreeMap::new();
        cur.insert("same".to_string(), json!({"color": "000000"}));
        cur.insert("changed".to_string(), json!({"color": "333333"}));
        cur.insert("added".to_string(), json!({"color": "444444"}));

        let delta = diff(&prev, &cur);
        assert_eq!(delta["added"].as_object().unwrap().len(), 1);
        assert_eq!(delta["changed"].as_object().unwrap().len(), 1);
        assert_eq!(delta["removed"].as_array().unwrap().len(), 1);
    }
}
