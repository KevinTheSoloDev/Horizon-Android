//! The seam between this crate and the game it runs in.
//!
//! Everything above this file is engine-agnostic and unit-tested. Everything
//! that actually touches Horizon goes through [`EngineHost`], so the mod file
//! (`src/horizon/mod.rs`) is the only place that has to be revisited when the
//! mod API moves — which, at `api = "0.2"`, it will.

use crate::lod::BuiltMesh;
use crate::world::Mirror;

/// Camera and view state, once per frame.
#[derive(Clone, Copy, Debug, Default)]
pub struct Camera {
    /// Client block position of the eye.
    pub x: f64,
    pub y: f64,
    pub z: f64,
    /// Render distance of the near field, in client chunks (16 blocks).
    pub near_render_chunks: i32,
}

impl Camera {
    /// Client chunk the camera stands in.
    pub fn chunk(&self) -> (i32, i32) {
        (
            (self.x.floor() as i32) >> 4,
            (self.z.floor() as i32) >> 4,
        )
    }
}

/// What the host must be able to do for the bridge to work.
///
/// The three capability groups are deliberate: a host that can only do the
/// first still gets a working (if near-sighted) world, and each one is a
/// separate item to confirm against the real API.
pub trait EngineHost {
    /// Publish one mirrored VS column into the host's own world, replacing the
    /// host's native terrain there. `ids` is `x + 32 * z` per layer, layers
    /// stacked by Y, in VS block ids.
    ///
    /// *Needs*: write access to the client `Level`'s chunk storage. In the Java
    /// build this was `VsChunkApplier` driving `Chunk.setBlockState`.
    fn publish_column(&mut self, cx: i32, cz: i32, ids: &[i32]);

    /// Publish the block id -> code mapping so the host can name blocks it
    /// draws (tooltips, F3, item picks).
    fn publish_block_table(&mut self, id_to_code: &[(i32, String)]) {
        let _ = id_to_code;
    }

    /// Upload one meshed LOD section. `mesh.vertices` is the 40-byte vertex
    /// stream; `mesh.slice_*` are the 16 chunk slices of a Level 0 section.
    ///
    /// *Needs*: a way to add custom geometry to the level render pass. The
    /// Java build drew it after the sky-masked vanilla pass with its own
    /// `VsLodShader`.
    fn upload_lod_section(&mut self, mesh: &BuiltMesh);

    /// Drop a section's GPU copy.
    fn release_lod_section(&mut self, key: u64) {
        let _ = key;
    }

    /// The mirror changed wholesale (new world, reconnect): drop everything the
    /// host derived from it.
    fn reset_world(&mut self) {
        let _ = ();
    }

    /// Camera for this frame.
    fn camera(&self) -> Camera;

    /// Memory the host will let the far field use, in bytes. The LOD world
    /// stops asking for sections once it is over.
    fn lod_budget_bytes(&self) -> usize {
        256 * 1024 * 1024
    }

    /// One line for the HUD / `/vsbridge status`: the host prints it wherever
    /// it prints its own text.
    fn status_line(&mut self, line: &str) {
        let _ = line;
    }
}

/// Drives one game frame: mirror publication, LOD requests, meshing, upload.
///
/// The Java build spread this over `VsChunkApplier`, `VsLodRenderer`,
/// `VsLodSectionManager` and `VsServerBridge` because each of them needed a
/// different Minecraft hook. Here it is one function with one host.
pub struct FrameDriver {
    pub mirror: Mirror,
    pub lod: crate::lod::LodWorld,
    /// Set once per world so the host publishes the block table exactly once.
    table_published: bool,
}

impl FrameDriver {
    pub fn new(lod_max_blocks: f32, detail_radius_cols: i32) -> FrameDriver {
        FrameDriver {
            mirror: Mirror::default(),
            lod: crate::lod::LodWorld::new(lod_max_blocks, detail_radius_cols),
            table_published: false,
        }
    }

    /// Steps the frame. `meta` meshes sections; pass `None` to only publish
    /// world data and requests.
    #[allow(clippy::too_many_arguments)]
    pub fn frame(
        &mut self,
        host: &mut dyn EngineHost,
        meta: Option<&dyn crate::lod::LodMetaSource>,
        tint: Option<&dyn crate::lod::TintSampler>,
        request_out: &mut dyn FnMut(&[u64]),
        now_ms: u64,
    ) {
        // 1. Publish what changed in the mirror.
        if !self.table_published && !self.mirror.block_id_to_code.is_empty() {
            let mut table: Vec<(i32, String)> = self
                .mirror
                .block_id_to_code
                .iter()
                .map(|(k, v)| (*k, v.clone()))
                .collect();
            table.sort_by_key(|(id, _)| *id);
            host.publish_block_table(&table);
            self.table_published = true;
        }
        for key in self.mirror.take_dirty() {
            if let Some(col) = self.mirror.columns.get(&key) {
                if let Some(ids) = col.ids.as_ref() {
                    host.publish_column(col.cx, col.cz, ids);
                }
            }
        }

        let cam = host.camera();
        let (cx, cz) = cam.chunk();
        let vx = self.mirror.layout.to_vs_x(cx * 16) as f64;
        let vz = self.mirror.layout.to_vs_z(cz * 16) as f64;

        // 2. Ask for what is missing, nearest first.
        if self.lod.gpu_bytes() < host.lod_budget_bytes() {
            let want = self.lod.next_requests(vx, vz, now_ms);
            if !want.is_empty() {
                request_out(&want);
            }
        }

        // 3. Mesh whatever arrived, oldest request first.
        if let (Some(meta), Some(tint)) = (meta, tint) {
            let mut ready: Vec<u64> = self
                .lod
                .sections
                .keys()
                .copied()
                .filter(|k| !self.lod.meshes.contains_key(k))
                .collect();
            // Deterministic order keeps the tests (and profiles) comparable.
            ready.sort_unstable();
            ready.truncate(4);
            for key in ready {
                if let Some(sec) = self.lod.sections.get(&key) {
                    let mesh = crate::lod::build_mesh(sec, meta, tint);
                    if mesh.total_verts > 0 {
                        host.upload_lod_section(&mesh);
                        self.lod.install_mesh(mesh);
                    } else {
                        // An empty section is still "resident": otherwise the
                        // quadtree asks for it forever.
                        self.lod.install_mesh(crate::lod::BuiltMesh {
                            key,
                            level: sec.level,
                            sx: sec.sx,
                            sz: sec.sz,
                            revision: sec.revision,
                            vertices: Vec::new(),
                            total_verts: 0,
                            slice_start: None,
                            slice_count: None,
                        });
                    }
                }
            }
        }

        self.lod.evict(vx, vz);
    }

    /// Sections the renderer should draw this frame, finest first.
    pub fn draw_list(&self, host: &dyn EngineHost) -> Vec<u64> {
        let cam = host.camera();
        let (cx, cz) = cam.chunk();
        let vx = self.mirror.layout.to_vs_x(cx * 16) as f64;
        let vz = self.mirror.layout.to_vs_z(cz * 16) as f64;
        let resident = |k: u64| self.lod.meshes.contains_key(&k);
        crate::lod::select_draw(
            vx,
            vz,
            self.lod.lod_max_blocks,
            self.lod.detail_radius_cols,
            &resident,
        )
    }
}
