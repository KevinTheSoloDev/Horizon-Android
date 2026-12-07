//! The world mirror: VS block coordinates, columns, and the delta bookkeeping
//! the renderer reads.
//!
//! Port of the coordinate half of `VsWorldCache.java` / `VsServerState.java`.
//! The Java build also had to rebuild Minecraft `Chunk` objects, block states
//! and tile entities to make a Java client show VS blocks; that layer does not
//! exist here. Horizon owns its own `Level`, so the mirror is a pure data
//! structure and the adapter decides how it is published (see
//! `src/horizon/mod.rs`).

use std::collections::{HashMap, HashSet};

/// Blocks per VS column side. A column is 32x32 blocks and full map height.
pub const COLUMN_BLOCKS: i32 = 32;
/// Blocks per LOD Level 0 section side.
pub const SECTION_BLOCKS: i32 = 64;

/// Column index from VS block coordinates (floor division, negatives included).
pub fn column_of(vx: i32) -> i32 {
    vx.div_euclid(COLUMN_BLOCKS)
}

/// In-column offset 0..31.
pub fn cell_of(vx: i32) -> i32 {
    vx.rem_euclid(COLUMN_BLOCKS)
}

/// Key of a VS column, as the server's `colKey`.
pub fn column_key(cx: i32, cz: i32) -> u64 {
    ((cx as u32 as u64) << 32) | (cz as u32 as u64)
}

/// Placement of the VS world inside the client's own coordinate space.
///
/// The Java build anchored the VS spawn column to Minecraft's origin so the
/// client's own chunk coordinates never went negative far from spawn; the same
/// anchor is kept here so the two builds agree on where a block is.
#[derive(Clone, Copy, Debug, Default)]
pub struct Layout {
    pub origin_cx: i32,
    pub origin_cz: i32,
    pub map_y: i32,
    pub spawn_x: i32,
    pub spawn_y: i32,
    pub spawn_z: i32,
    pub sea_level: i32,
}

impl Layout {
    pub fn new(spawn_x: i32, spawn_y: i32, spawn_z: i32, map_y: i32, sea_level: i32) -> Layout {
        Layout {
            origin_cx: column_of(spawn_x),
            origin_cz: column_of(spawn_z),
            map_y,
            spawn_x,
            spawn_y,
            spawn_z,
            sea_level,
        }
    }

    /// Client block X -> VS block X.
    pub fn to_vs_x(&self, x: i32) -> i32 {
        x + self.origin_cx * COLUMN_BLOCKS
    }

    /// Client block Z -> VS block Z.
    pub fn to_vs_z(&self, z: i32) -> i32 {
        z + self.origin_cz * COLUMN_BLOCKS
    }

    pub fn from_vs_x(&self, vx: i32) -> i32 {
        vx - self.origin_cx * COLUMN_BLOCKS
    }

    pub fn from_vs_z(&self, vz: i32) -> i32 {
        vz - self.origin_cz * COLUMN_BLOCKS
    }
}

/// One VS column's block ids, `x + 32 * z` per layer, layers stacked by Y.
#[derive(Clone, Default)]
pub struct Column {
    pub cx: i32,
    pub cz: i32,
    /// `None` until the first `0x82 COLUMN` lands, `Some` (possibly empty) after.
    pub ids: Option<Vec<i32>>,
    /// Bumped on every delta, so the renderer knows what to re-mesh.
    pub version: u64,
}

impl Column {
    pub fn new(cx: i32, cz: i32) -> Column {
        Column {
            cx,
            cz,
            ids: None,
            version: 1,
        }
    }

    pub fn index(&self, lx: i32, y: i32, lz: i32) -> usize {
        (y as usize) * 1024 + (lz as usize) * 32 + lx as usize
    }

    pub fn get(&self, lx: i32, y: i32, lz: i32) -> i32 {
        match &self.ids {
            Some(v) => {
                let i = self.index(lx, y, lz);
                *v.get(i).unwrap_or(&0)
            }
            None => 0,
        }
    }
}

/// All columns the client holds, plus the set of columns edited since the last
/// frame. This is what the block presentation layer and the LOD capture read.
#[derive(Default)]
pub struct Mirror {
    pub layout: Layout,
    pub columns: HashMap<u64, Column>,
    pub dirty: HashSet<u64>,
    pub savegame_id: String,
    pub block_id_to_code: HashMap<i32, String>,
    pub block_code_to_id: HashMap<String, i32>,
    /// Bumped whenever anything a renderer caches changes.
    pub epoch: u64,
}

impl Mirror {
    pub fn apply_world_info(&mut self, info: &crate::protocol::WorldInfo) {
        self.layout = Layout::new(
            info.spawn_x,
            info.spawn_y,
            info.spawn_z,
            info.map_y,
            info.sea_level,
        );
        self.savegame_id = info.savegame_id.clone();
        self.block_id_to_code.clear();
        self.block_code_to_id.clear();
        for (id, code) in &info.blocks {
            self.block_id_to_code.insert(*id, code.clone());
            self.block_code_to_id.insert(code.clone(), *id);
        }
        self.epoch = self.epoch.wrapping_add(1);
    }

    pub fn block_id(&self, vx: i32, vy: i32, vz: i32) -> i32 {
        if vy < 0 || vy >= self.layout.map_y {
            return 0;
        }
        let key = column_key(column_of(vx), column_of(vz));
        match self.columns.get(&key) {
            Some(col) => col.get(cell_of(vx), vy, cell_of(vz)),
            None => 0,
        }
    }

    pub fn set_block(&mut self, vx: i32, vy: i32, vz: i32, id: i32) -> bool {
        if vy < 0 || vy >= self.layout.map_y {
            return false;
        }
        let key = column_key(column_of(vx), column_of(vz));
        let Some(col) = self.columns.get_mut(&key) else {
            return false;
        };
        let (lx, lz) = (cell_of(vx), cell_of(vz));
        let i = (vy as usize) * 1024 + (lz as usize) * 32 + lx as usize;
        let Some(ids) = col.ids.as_mut() else {
            return false;
        };
        if i >= ids.len() || ids[i] == id {
            return false;
        }
        ids[i] = id;
        col.version = col.version.wrapping_add(1);
        self.dirty.insert(key);
        self.epoch = self.epoch.wrapping_add(1);
        true
    }

    /// Installs a column payload. `ids` must already be in the mirror's layout.
    pub fn put_column(&mut self, cx: i32, cz: i32, ids: Vec<i32>) {
        let key = column_key(cx, cz);
        let col = self.columns.entry(key).or_insert_with(|| Column::new(cx, cz));
        col.ids = Some(ids);
        col.version = col.version.wrapping_add(1);
        self.dirty.insert(key);
        self.epoch = self.epoch.wrapping_add(1);
    }

    /// Installs a decoded column, padding the volume to the map height.
    ///
    /// `voxels` is `size_y * (x + 32 * z) + y`, as [`crate::column`] decodes it;
    /// the mirror stores `y * 1024 + z * 32 + x`, so this is the one place the
    /// two orders meet.
    pub fn put_column_layer(&mut self, cx: i32, cz: i32, size_y: u16, voxels: &[u16]) -> bool {
        let map_y = self.layout.map_y.max(size_y as i32).max(0) as usize;
        let mut ids = vec![0i32; 1024 * map_y];
        let rows = (size_y as usize).min(map_y);
        for z in 0..32usize {
            for x in 0..32usize {
                let cell = x + 32 * z;
                let src = size_y as usize * cell;
                if src + rows > voxels.len() {
                    continue;
                }
                for y in 0..rows {
                    ids[y * 1024 + z * 32 + x] = voxels[src + y] as i32;
                }
            }
        }
        self.put_column(cx, cz, ids);
        true
    }

    pub fn take_dirty(&mut self) -> Vec<u64> {
        let mut v: Vec<u64> = self.dirty.drain().collect();
        v.sort_unstable();
        v
    }

    /// Drops columns outside `radius` Chebyshev columns of `(cx, cz)`.
    pub fn evict(&mut self, cx: i32, cz: i32, radius: i32) {
        let keep = radius.max(1);
        let drop: Vec<u64> = self
            .columns
            .values()
            .filter(|c| (c.cx - cx).abs().max((c.cz - cz).abs()) > keep)
            .map(|c| column_key(c.cx, c.cz))
            .collect();
        for k in drop {
            self.columns.remove(&k);
            self.dirty.remove(&k);
        }
    }

    /// Height of the highest non-air block in one column cell, or -1.
    pub fn surface_y(&self, vx: i32, vz: i32) -> i32 {
        let key = column_key(column_of(vx), column_of(vz));
        let Some(col) = self.columns.get(&key) else {
            return -1;
        };
        if col.ids.is_none() {
            return -1;
        }
        let (lx, lz) = (cell_of(vx), cell_of(vz));
        for y in (0..self.layout.map_y).rev() {
            if col.get(lx, y, lz) != 0 {
                return y;
            }
        }
        -1
    }
}
