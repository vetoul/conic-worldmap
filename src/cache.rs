//! LRU cache over parsed chunks, keyed by region file.
//!
//! Rendering visits chunk data repeatedly (e.g. when panning), so region
//! files stay open in memory once loaded, evicted least-recently-used.
//! The block-palette colors resolved for a chunk are cached alongside it, so
//! tiles that share chunks don't re-resolve every palette entry per render.
//! The cache is bounded by a budget of *loaded chunks* (regions can vary
//! wildly in how many chunks are populated), keeping memory from growing
//! without bound while browsing large areas.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::chunk::Chunk;
use crate::color::{BlockDef, ColorTable};
use crate::error::WorldError;
use crate::nbt;
use crate::region::{self, RegionPos};

/// Resolved palette colors for every section of one chunk.
type SectionDefs = Arc<Vec<Vec<BlockDef>>>;

/// A lazily populated set of chunks belonging to one region file.
#[derive(Debug)]
struct RegionEntry {
    /// One slot per chunk index (z*32 + x), `None` = empty or failed.
    chunks: Vec<Option<Arc<Chunk>>>,
    /// Resolved block-palette colors, one `Vec<BlockDef>` per section, kept
    /// in lockstep with `chunks` so both are evicted together. The stored
    /// table id invalidates the colors when a different [`ColorTable`] is used
    /// with the same cache (e.g. a world opened with an overlay).
    defs: Vec<Option<(u64, SectionDefs)>>,
    /// Number of populated chunk slots.
    loaded: usize,
}

impl RegionEntry {
    fn new() -> RegionEntry {
        RegionEntry {
            chunks: (0..1024).map(|_| None).collect(),
            defs: (0..1024).map(|_| None).collect(),
            loaded: 0,
        }
    }
}

/// A loaded chunk together with its resolved block-palette colors.
type ResolvedChunk = (Arc<Chunk>, SectionDefs);

/// LRU cache over [`Chunk`]s grouped by region.
///
/// Shared access is synchronized with an internal mutex so several render
/// calls (e.g. tiles of one world) can run concurrently; chunk lookups are
/// brief, and the pixel work happens outside the lock.
#[derive(Debug)]
pub struct RegionCache {
    region_dir: PathBuf,
    /// Maximum number of loaded chunks kept in memory (LRU).
    capacity: usize,
    state: Mutex<CacheState>,
}

/// The lock-guarded cache contents.
#[derive(Debug)]
struct CacheState {
    entries: HashMap<RegionPos, RegionEntry>,
    order: VecDeque<RegionPos>,
    loaded: usize,
}

impl RegionCache {
    pub fn new(region_dir: impl Into<PathBuf>) -> RegionCache {
        RegionCache {
            region_dir: region_dir.into(),
            capacity: 2048,
            state: Mutex::new(CacheState {
                entries: HashMap::new(),
                order: VecDeque::new(),
                loaded: 0,
            }),
        }
    }

    /// Returns the parsed chunk at absolute chunk coords, or `None` if the
    /// region/chunk is missing or unreadable.
    pub fn chunk(&self, chunk_x: i32, chunk_z: i32) -> Option<Arc<Chunk>> {
        let region = RegionPos::from_block(chunk_x << 4, chunk_z << 4);
        let index = region.chunk_index(chunk_x, chunk_z);
        let region_dir = self.region_dir.clone();
        let capacity = self.capacity;

        let mut state = self.state.lock().unwrap();
        ensure_loaded(
            &mut state,
            &region_dir,
            region,
            chunk_x,
            chunk_z,
            index,
            capacity,
        );
        state
            .entries
            .get(&region)
            .and_then(|entry| entry.chunks[index].clone())
    }

    /// Returns the parsed chunk at absolute chunk coords together with its
    /// resolved block-palette colors, or `None` if the region/chunk is
    /// missing or unreadable. The palette colors are computed once per loaded
    /// chunk and reused across renders of overlapping tiles.
    pub fn chunk_resolved(
        &self,
        chunk_x: i32,
        chunk_z: i32,
        table: &ColorTable,
    ) -> Option<ResolvedChunk> {
        let region = RegionPos::from_block(chunk_x << 4, chunk_z << 4);
        let index = region.chunk_index(chunk_x, chunk_z);
        let region_dir = self.region_dir.clone();
        let capacity = self.capacity;

        let mut state = self.state.lock().unwrap();
        ensure_loaded(
            &mut state,
            &region_dir,
            region,
            chunk_x,
            chunk_z,
            index,
            capacity,
        );
        let chunk = state
            .entries
            .get(&region)
            .and_then(|entry| entry.chunks[index].clone())?;
        let table_id = table.id();
        let defs = {
            let entry = state.entries.get_mut(&region).unwrap();
            match &entry.defs[index] {
                Some((cached_id, defs)) if *cached_id == table_id => defs.clone(),
                _ => {
                    let defs = Arc::new(resolve_sections(&chunk, table));
                    entry.defs[index] = Some((table_id, defs.clone()));
                    defs
                }
            }
        };
        Some((chunk, defs))
    }
}

fn touch_region(state: &mut CacheState, region: RegionPos) -> &mut RegionEntry {
    if let Entry::Vacant(entry) = state.entries.entry(region) {
        entry.insert(RegionEntry::new());
    }
    if let Some(pos) = state.order.iter().position(|r| *r == region) {
        state.order.remove(pos);
    }
    state.order.push_back(region);
    state.entries.get_mut(&region).unwrap()
}

/// Loads a chunk into an empty slot, tracking the loaded count and evicting
/// least-recently-used regions once the chunk budget is exceeded.
fn ensure_loaded(
    state: &mut CacheState,
    region_dir: &Path,
    region: RegionPos,
    chunk_x: i32,
    chunk_z: i32,
    index: usize,
    capacity: usize,
) {
    // A miss must not allocate a region: empty entries never count toward
    // the loaded-chunk budget, even when panning far beyond the world.
    if state
        .entries
        .get(&region)
        .is_some_and(|entry| entry.chunks[index].is_some())
    {
        touch_region(state, region);
        return;
    }
    if let Some(chunk) = load_chunk(region_dir, chunk_x, chunk_z) {
        let entry = touch_region(state, region);
        entry.chunks[index] = Some(chunk);
        entry.loaded += 1;
        state.loaded += 1;
        evict_until_below(state, capacity);
    }
}

fn evict_until_below(state: &mut CacheState, capacity: usize) {
    while state.loaded > capacity {
        let oldest = match state.order.pop_front() {
            Some(region) => region,
            None => return,
        };
        if let Some(entry) = state.entries.remove(&oldest) {
            state.loaded = state.loaded.saturating_sub(entry.loaded);
        }
    }
}

fn load_chunk(region_dir: &Path, chunk_x: i32, chunk_z: i32) -> Option<Arc<Chunk>> {
    let raw = match region::read_chunk_nbt(region_dir, chunk_x, chunk_z) {
        Ok(Some(raw)) => raw,
        Ok(None) => return None,
        Err(_) => return None,
    };
    let (_, root) = match nbt::read(&raw) {
        Ok(root) => root,
        Err(_) => return None,
    };
    match Chunk::parse(&root) {
        Ok(chunk) => Some(Arc::new(chunk)),
        Err(_) => None,
    }
}

/// Pre-resolves every block palette entry of a chunk into a [`BlockDef`].
pub(crate) fn resolve_sections(chunk: &Chunk, table: &ColorTable) -> Vec<Vec<BlockDef>> {
    chunk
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
        .collect()
}

/// Returns a human-readable error for missing/unreadable worlds.
pub fn ensure_world_dir(path: &std::path::Path) -> Result<(), WorldError> {
    if !path.is_dir() {
        return Err(WorldError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{} is not a directory", path.display()),
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn misses_do_not_retain_empty_regions() {
        let cache = RegionCache::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"));
        for x in -32..32 {
            assert!(cache.chunk(x * 32, 0).is_none());
        }
        let state = cache.state.lock().unwrap();
        assert_eq!(state.loaded, 0);
        assert_eq!(state.entries.len(), 0);
        assert!(state.order.is_empty());
    }
}
