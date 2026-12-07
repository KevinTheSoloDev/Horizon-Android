//! Vintage Horizons LOD engine, ported to Rust.
//!
//! The engine has four parts, each of which is pure data with no engine calls,
//! so all of it runs off the render thread and all of it is unit-tested:
//!
//! * [`section`] — the 64x64 RLE vertical-run section and its Zlib wire format.
//! * [`mesher`] — interval-subtraction meshing into 40-byte vertices.
//! * [`quadtree`] — which sections to request and which to draw.
//! * [`tint`] — climate colouring for plant and water faces.

pub mod mesher;
pub mod quadtree;
pub mod section;
pub mod tint;

pub use mesher::{build_mesh, BlockLodMeta, BuiltMesh, LodMetaSource, VERTEX_STRIDE};
pub use quadtree::{request_plan, select_draw, tier_max_dist_blocks, MAX_IN_FLIGHT};
pub use section::{pack_key, unpack_level, unpack_sx, unpack_sz, LodError, Section, MAX_LEVEL};
pub use tint::{ClimateRamp, LutSampler, NoTint, TintSampler};

use std::collections::HashMap;

/// Everything the client holds for the far field.
///
/// One `LodWorld` is owned by the client thread. Sections arrive from the
/// network thread through [`LodWorld::accept`], are meshed on a worker, and are
/// kept until they fall outside the radius.
pub struct LodWorld {
    /// Sections resident in memory, by key.
    pub sections: HashMap<u64, Section>,
    /// Meshes ready to draw, by key.
    pub meshes: HashMap<u64, BuiltMesh>,
    /// Server-side revisions, from `0x94 LOD_MANIFEST`.
    pub manifest: HashMap<u64, i64>,
    /// Keys requested and not yet answered.
    pub in_flight: HashMap<u64, u64>,
    /// Keys the server refused as not-yet-generated, with a retry budget.
    pub refused: HashMap<u64, u8>,
    /// LOD radius in blocks (4..128 VS columns -> 128..4096 blocks).
    pub lod_max_blocks: f32,
    /// Level 0 radius in VS columns.
    pub detail_radius_cols: i32,
}

impl Default for LodWorld {
    fn default() -> Self {
        LodWorld {
            sections: HashMap::new(),
            meshes: HashMap::new(),
            manifest: HashMap::new(),
            in_flight: HashMap::new(),
            refused: HashMap::new(),
            lod_max_blocks: 2048.0,
            detail_radius_cols: 8,
        }
    }
}

impl LodWorld {
    pub fn new(lod_max_blocks: f32, detail_radius_cols: i32) -> Self {
        LodWorld {
            lod_max_blocks,
            detail_radius_cols,
            ..Default::default()
        }
    }

    /// Applies a `0x94 LOD_MANIFEST`. `full_reset` drops every section the
    /// server no longer lists; otherwise the manifest is a delta.
    pub fn apply_manifest(&mut self, full_reset: bool, keys: &[u64], revs: &[i64]) {
        if full_reset {
            self.manifest.clear();
        }
        for (k, r) in keys.iter().zip(revs.iter()) {
            self.manifest.insert(*k, *r);
        }
        // Drop resident sections whose revision went backwards (server rebuilt
        // the world) so the next request re-fetches them.
        let stale: Vec<u64> = self
            .sections
            .iter()
            .filter(|(k, s)| self.manifest.get(*k).is_some_and(|r| *r != s.revision))
            .map(|(k, _)| *k)
            .collect();
        for k in stale {
            self.sections.remove(&k);
            self.meshes.remove(&k);
        }
    }

    /// Records a `0x95 LOD_SECTION` payload.
    ///
    /// Returns `true` when the section decoded and is worth meshing.
    pub fn accept(&mut self, key: u64, revision: i64, retryable: bool, zblob: &[u8]) -> bool {
        self.in_flight.remove(&key);
        match Section::decode(key, revision, zblob) {
            Ok(sec) => {
                self.refused.remove(&key);
                self.sections.insert(key, sec);
                true
            }
            Err(_) => {
                if retryable {
                    let n = self.refused.entry(key).or_insert(0);
                    *n = n.saturating_add(1);
                    if *n >= 8 {
                        self.refused.remove(&key);
                    }
                }
                false
            }
        }
    }

    /// Marks meshes as built and ready to draw.
    pub fn install_mesh(&mut self, mesh: BuiltMesh) {
        self.meshes.insert(mesh.key, mesh);
    }

    /// True when the key is loaded or already requested: the `available`
    /// predicate [`request_plan`] wants.
    pub fn is_available(&self, key: u64) -> bool {
        self.sections.contains_key(&key) || self.in_flight.contains_key(&key)
    }

    pub fn is_resident(&self, key: u64) -> bool {
        self.meshes.contains_key(&key)
    }

    /// Sections to ask the server for right now (nearest first), and marks
    /// them in flight so the next pump does not repeat them.
    pub fn next_requests(&mut self, px: f64, pz: f64, now_ms: u64) -> Vec<u64> {
        let room = MAX_IN_FLIGHT.saturating_sub(self.in_flight.len());
        if room == 0 {
            return Vec::new();
        }
        let available = |k: u64| self.is_available(k);
        let plan = request_plan(
            px,
            pz,
            self.lod_max_blocks,
            self.detail_radius_cols,
            &available,
            room,
        );
        for k in &plan {
            self.in_flight.insert(*k, now_ms);
        }
        plan
    }

    /// Drops sections outside the radius; called on a slow cadence.
    pub fn evict(&mut self, px: f64, pz: f64) {
        let keep = self.lod_max_blocks as f64 + 1024.0;
        let drop: Vec<u64> = self
            .sections
            .keys()
            .copied()
            .filter(|k| {
                let level = unpack_level(*k);
                let span = (64i32 << level) as f64;
                let cx = (unpack_sx(*k) as f64 + 0.5) * span;
                let cz = (unpack_sz(*k) as f64 + 0.5) * span;
                (cx - px).abs().max((cz - pz).abs()) - span * 0.5 > keep
            })
            .collect();
        for k in drop {
            self.sections.remove(&k);
            self.meshes.remove(&k);
        }
    }

    /// Bytes of vertex data currently held: the number a memory budget watches.
    pub fn gpu_bytes(&self) -> usize {
        self.meshes.values().map(|m| m.vertices.len()).sum()
    }
}
