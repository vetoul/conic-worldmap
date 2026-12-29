//! A lightweight Minecraft world map renderer.
//!
//! Reads a world save's region files, decodes chunks (sections, block
//! palettes, biomes) and renders a top-down RGBA bitmap using MCA Selector's
//! color mapping data. 1 world block = 1 pixel.
//!
//! ```no_run
//! use conic_worldmap::{WorldMap, RenderRequest, RenderOptions};
//!
//! let mut world = WorldMap::open("world").unwrap();
//! let (sx, sz) = world.spawn();
//! let result = world
//!     .render(&RenderRequest::new(sx, sz, 512, 512), &RenderOptions::default())
//!     .unwrap();
//! assert_eq!(result.pixels.len(), 512 * 512 * 4);
//! ```
//!
//! Rendering is not the only thing a world save is good for. Turn on
//! [`RenderOptions::columns`] to get a [`ColumnData`] alongside the pixels, or
//! ask for a single position with [`WorldMap::column`]:
//!
//! ```no_run
//! use conic_worldmap::{RenderOptions, RenderRequest, WorldMap};
//!
//! let world = WorldMap::open("world").unwrap();
//! let (sx, sz) = world.spawn();
//! let result = world
//!     .render(
//!         &RenderRequest::new(sx, sz, 64, 64),
//!         &RenderOptions {
//!             columns: true,
//!             ..Default::default()
//!         },
//!     )
//!     .unwrap();
//! let columns = result.columns.as_ref().unwrap();
//! let column = columns.column(sx, sz).unwrap();
//! println!("surface y {:?}, biome {:?}", column.surface_y, column.biome);
//!
//! if let Some(column) = world.column(sx, sz) {
//!     println!("the same column, without rendering: {:?}", column.top_y);
//! }
//! ```

mod cache;
mod chunk;
mod color;
mod column;
mod error;
mod level;
mod mapping;
mod nbt;
mod region;
mod render;

pub use cache::RegionCache;
pub use chunk::{decode_block_index, infer_grid_base, BlockState, Chunk, ChunkFormat, GridOrigin};
pub use color::{BiomeDef, BlockDef, ColorTable, TintKind, UNKNOWN_BIOME};
pub use column::{Column, ColumnData, ColumnInfo};
pub use error::WorldError;
pub use level::LevelInfo;
pub use render::{
    render_prepared, render_streamed, render_streamed_in_order, render_streamed_levels,
    render_streamed_recording, render_streamed_with_errors, PreparedChunk, RenderOptions,
    RenderRequest, RenderResult, VerticalView, UNPARSED_PALETTE_ENTRY,
};

/// The oldest world `DataVersion` this build was checked against: Minecraft
/// 1.9, where sections replaced the chunk-wide block array.
pub const MIN_DATA_VERSION: i32 = 169;

/// The newest world `DataVersion` this build was checked against: Minecraft
/// 26.4.1.
pub const MAX_DATA_VERSION: i32 = 5141;

/// Whether a world saved with `data_version` has a layout this build knows.
///
/// Newer worlds are not attempted: the section encoding has changed with
/// every few releases, and a caller that would rather show "unsupported" than
/// a wrong map can ask first.
pub fn supports_data_version(data_version: i32) -> bool {
    (MIN_DATA_VERSION..=MAX_DATA_VERSION).contains(&data_version)
}

use std::path::{Path, PathBuf};

use mapping::embedded;

/// The overworld dimension id in both legacy and `dimensions/` world layouts.
const OVERWORLD_DIMENSION: &str = "minecraft:overworld";

/// An open world: metadata + the data needed to render tiles.
#[derive(Debug)]
pub struct WorldMap {
    world_dir: PathBuf,
    dimension: String,
    level: LevelInfo,
    mapping: embedded::LoadedMapping,
    cache: RegionCache,
}

impl WorldMap {
    /// Opens a world directory's overworld, loading level.dat and selecting
    /// the color mapping matching the world's data version.
    pub fn open(world_dir: impl AsRef<Path>) -> Result<WorldMap, WorldError> {
        WorldMap::open_dimension(world_dir, OVERWORLD_DIMENSION)
    }

    /// Opens a specific dimension of a world. `dimension` is a namespaced id
    /// such as `"minecraft:overworld"`, `"minecraft:the_nether"` or
    /// `"minecraft:the_end"`.
    pub fn open_dimension(
        world_dir: impl AsRef<Path>,
        dimension: &str,
    ) -> Result<WorldMap, WorldError> {
        let world_dir = world_dir.as_ref().to_path_buf();
        cache::ensure_world_dir(&world_dir)?;

        let region_dir = resolve_region_dir(&world_dir, dimension)?;
        let level = LevelInfo::load(&world_dir)?;

        let mapping = embedded::load(level.data_version)?;

        Ok(WorldMap {
            cache: RegionCache::new(region_dir),
            mapping,
            dimension: dimension.to_string(),
            level,
            world_dir,
        })
    }

    /// The Minecraft version label of the color mapping chosen for this
    /// world, e.g. `"26.3"` (see [`WorldMap::color_mapping_min_data_version`]).
    pub fn color_mapping_version(&self) -> &str {
        &self.mapping.version
    }

    /// The lowest DataVersion the selected color mapping covers. A world saved
    /// by a newer Minecraft may still render, but any blocks added since this
    /// mapping will show up in [`RenderResult::unknown_blocks`].
    pub fn color_mapping_min_data_version(&self) -> i32 {
        self.mapping.min_data_version
    }

    /// The active color mapping table.
    pub fn color_table(&self) -> &ColorTable {
        self.mapping.table.as_ref()
    }

    /// World metadata from level.dat.
    pub fn level(&self) -> &LevelInfo {
        &self.level
    }

    /// The world directory this map was opened from.
    pub fn world_dir(&self) -> &Path {
        &self.world_dir
    }

    /// The dimension this map was opened for, e.g. `"minecraft:overworld"`.
    pub fn dimension(&self) -> &str {
        &self.dimension
    }

    /// Namespaced ids of all dimensions that have region data in this world.
    pub fn available_dimensions(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.world_dir.join("region").is_dir() {
            out.push(OVERWORLD_DIMENSION.to_string());
        }
        let dims_root = self.world_dir.join("dimensions");
        if dims_root.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&dims_root) {
                for namespace in entries.flatten() {
                    if !namespace.path().is_dir() {
                        continue;
                    }
                    let ns = match namespace.file_name().into_string() {
                        Ok(ns) => ns,
                        Err(_) => continue,
                    };
                    if let Ok(inner) = std::fs::read_dir(namespace.path()) {
                        for dimension in inner.flatten() {
                            if !dimension.path().join("region").is_dir() {
                                continue;
                            }
                            let name = match dimension.file_name().into_string() {
                                Ok(name) => name,
                                Err(_) => continue,
                            };
                            out.push(format!("{ns}:{name}"));
                        }
                    }
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// The spawn point in world block coordinates.
    pub fn spawn(&self) -> (i32, i32) {
        (self.level.spawn_x, self.level.spawn_z)
    }

    /// Renders the requested rectangle into an RGBA buffer.
    ///
    /// Set [`RenderOptions::columns`] to also get per-column heights, water
    /// and biome data in [`RenderResult::columns`].
    ///
    /// Thread-safe: multiple renders can run concurrently on the same world.
    pub fn render(
        &self,
        request: &RenderRequest,
        options: &RenderOptions,
    ) -> Result<RenderResult, WorldError> {
        render::render(&self.cache, self.mapping.table.as_ref(), request, options)
    }

    /// The block column at world position `(x, z)`: surface/floor heights, the
    /// height map value, water depth, biome and surface block.
    ///
    /// Answers the same question a render answers per pixel, without rendering
    /// a rectangle. `None` means the chunk holding `(x, z)` is missing or
    /// unreadable, exactly like the blank pixels a render leaves there; a
    /// column that exists but is empty air is reported as `Some`.
    ///
    /// Thread-safe, and shares the chunk cache with [`WorldMap::render`].
    pub fn column(&self, x: i32, z: i32) -> Option<ColumnInfo> {
        let table = self.mapping.table.as_ref();
        let (chunk, defs) = self.cache.chunk_resolved(x >> 4, z >> 4, table)?;
        let bx = (x & 0x0F) as usize;
        let bz = (z & 0x0F) as usize;
        let scanned = column::scan(&chunk, &defs, table, bx, bz);
        Some(ColumnInfo::from_scan(x, z, &scanned))
    }
}

/// Resolves the directory holding `r.*.*.mca` files for a dimension.
///
/// Worlds up to 1.21.5 store the overworld in `<world>/region`; 1.21.6+
/// store every dimension under `<world>/dimensions/<namespace>/<name>/region`.
fn resolve_region_dir(world_dir: &Path, dimension: &str) -> Result<PathBuf, WorldError> {
    let legacy = world_dir.join("region");
    if legacy.is_dir() {
        if dimension == OVERWORLD_DIMENSION {
            return Ok(legacy);
        }
        return Err(WorldError::Unsupported(format!(
            "dimension {dimension}: this world uses the legacy layout and only has an overworld"
        )));
    }
    let dir = world_dir
        .join("dimensions")
        .join(dimension.replace(':', "/"))
        .join("region");
    if dir.is_dir() {
        Ok(dir)
    } else {
        Err(WorldError::Unsupported(format!(
            "dimension {dimension} not found in world"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_version_window_covers_1_9_through_26_4() {
        assert!(!supports_data_version(MIN_DATA_VERSION - 1));
        assert!(supports_data_version(MIN_DATA_VERSION));
        assert!(supports_data_version(MAX_DATA_VERSION));
        assert!(!supports_data_version(MAX_DATA_VERSION + 1));
    }
}
