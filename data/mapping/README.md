# Color mapping data

Everything in this directory is the **source of truth** for the color mapping
the crate embeds. The compiled artifact is `../../src/mapping/mapping.bin.zlib`.

| Path | Contents |
|---|---|
| `versions/1.13.json` … `versions/26.4.json` | canonical per-version deltas (reviewable) |
| `compact_defaults.json` | default color-state keys for compact block palettes |
| `color_properties.json` | version-independent runtime flags (transparent/water/foliage lists) |
| `pre_flattening/colors.csv`, `biome_colors.csv` | 1.9–1.12 numeric block/biome colors |

The base tables come from MCA Selector's generated color
mappings (MIT, see `THIRD_PARTY_LICENSES.md`). The raw per-version JSON files
are only an import input; they are not embedded and are not kept in the tree
(the last imported copies are in git history at the commit that introduced the
delta files). Fetch/regenerate them with MCA Selector's mapping generator if a
new import is needed.

The numeric table covers the 1,682 registered ID and metadata combinations
in [minecraft-data](https://github.com/PrismarineJS/minecraft-data/blob/0472b895985a7be903a86dfd8ce814c1edb8d8d2/data/pc/common/legacy.json).
Power, occupancy and other flags reuse the color of the same material.
Horizontal bone blocks use the side texture. The light blue variants,
mushroom interiors and stems, and the dead chorus flower use the mean RGB
of visible pixels from a local Java Edition 1.12.2 client. Air, barriers
and structure voids stay transparent for all metadata values. These
entries apply only to the vanilla IDs, leaving extended IDs independent.
Wooden fences, gates, stairs and slabs use the plank color for their
species. Horizontal logs and bark blocks use the side texture, while
upright logs use their end grain. No client assets are included.

The Java source named `colors_21w37a.json` contains the release biome names.
Two native deltas preserve earlier 1.18 palettes. The first uses the same
block definitions and keeps all previously recognized spellings. For the
older names it uses the corresponding 1.17 numeric tints, plus the frozen
and jagged peak colors for snowcapped and lofty peaks. The second removes
38 names at [21w40a](https://www.minecraft.net/en-us/article/minecraft-snapshot-21w40a).
Deep warm ocean keeps its own tint through DataVersion 2842.
The registry checks used the [21w37a](https://github.com/misode/mcmeta/blob/aa312a0a6db0ab001dc5aeed18af6f1fedd1f303/data/worldgen/biome/data.json),
[21w40a](https://github.com/misode/mcmeta/blob/cc720ce9cabb5a19649061357538be9033114888/data/worldgen/biome/data.json)
and [21w43a](https://github.com/misode/mcmeta/blob/407c39dbb16b9b554d2912638938471636b2b333/data/worldgen/biome/data.json)
summaries from misode/mcmeta.

The 26.3 import also assigns the full concrete block color to its stairs
and slabs. The game can store a default state as a bare name. For the
112 state-dependent blocks in 26.3 and 115 in 26.4, the compiler selects
the matching state from `compact_defaults.json`. Each key consists of
the sorted color properties of the local Java Edition registry's
`Block.defaultBlockState()`. Explicit properties still select their own
colors at render time.

The 26.4 delta is maintained directly. The importer reads and preserves
it. Its first snapshot with new blocks is DataVersion 5122. The 25 block
colors are integer averages of nontransparent top-face pixels from a
local Minecraft Java Edition 26.4.1 installation. Crossed plants and
icicles use the visible sprite, with separate entries for thickness and
brittle ice age. The Ice Caves tints use the biome's water color and the
grass, foliage and dry foliage lookup at temperature and downfall zero.
No game textures are distributed.

## Delta format

`versions/<label>.json` describes one Minecraft version relative to the
previous one:

```json
{
  "label": "26.3",
  "min_data_version": 4998,
  "biome_keys": "names",
  "blocks": {
    "added":   {"minecraft:new_block": {"color": "8a8f98", "tint": "none"}},
    "changed": {"minecraft:red_bed": {
      "default": {"color": "b8807e", "tint": "none"},
      "states":  {"facing=north,part=foot": {"color": "b22f28", "tint": "none"}}
    }},
    "removed": ["minecraft:old_block"]
  },
  "biomes": {
    "added":   {"minecraft:new_biome": ["91bd59", "77ab2f", "3f76e4", ""]},
    "changed": {},
    "removed": []
  }
}
```

`1.13.json` is the base version: its `added` map is the whole table.

- Block definitions are either a leaf `{"color": "...", "tint": "..."}` or a
  layout `{"default": leaf, "states": {"when": leaf}}`.
- `when` is a canonical, sorted property list (`facing=north,part=foot`).
  Properties that do not appear in any state key are not part of the key; a
  chunk's state is filtered to the properties the table actually uses before
  matching. This is why e.g. `occupied` on beds no longer prevents the bed's
  `facing`/`part` colors from matching.
- `tint` is `none`, `grass`, `foliage`, `water` or `dry_foliage`.
- Biome tints are `[grass, foliage, water, dry_foliage]`; `""` means "unset".
- `biome_keys` is `ids` for 1.13–1.17 (numeric biome ids) and `names` for
  1.18+ (namespaced biome ids).

## Regenerate

Prerequisites: the raw MCA Selector JSON directory (same layout as the old
`src/mapping/`: `java_1_13/colors_17w47a.json`, …).

```sh
# 1. raw MCA Selector JSON -> canonical deltas
cargo run -p mapping-gen -- --import --raw <raw-dir> --data data/mapping

# 2. deltas + properties + CSVs -> embedded blob
cargo run -p mapping-gen -- --compile --data data/mapping --blob src/mapping/mapping.bin.zlib

# 3. verify a committed blob is reproducible (CI / pre-commit)
cargo run -p mapping-gen -- --check --data data/mapping --blob src/mapping/mapping.bin.zlib
```

`--check` only needs the committed deltas, so it works without the raw import
inputs. The blob uses zlib (no timestamps, deterministic output) so the check
is byte-for-byte.

## Size

| Artifact | Size |
|---|---|
| former per-version JSONs (no longer embedded) | ~1.33 MB |
| canonical deltas + properties + CSVs (repo source) | ~470 KB |
| embedded `mapping.bin.zlib` | ~35 KB |

The compiled form interns leaf definitions, layouts and biome tints, and stores
each block/biome as a run-length version timeline, so a definition is stored
once even when it is unchanged across a dozen versions.
