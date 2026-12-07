//! # vsbridge — a Vintage Story thin client for Horizon
//!
//! Horizon is Minecraft: Java Edition 26.3 rewritten in Rust. This crate is the
//! port of the `vsbridge` 1.12.2 Forge mod to a Horizon **native** `.hmod`: the
//! Vintage Story 1.22.7 server stays the single source of truth, and the client
//! mirrors it, presents its blocks, and draws its far field from the server's
//! own LOD sections.
//!
//! ## Why native, not WebAssembly
//!
//! Two things the bridge cannot do without are outside the wasm sandbox: open
//! a TCP connection to the VS server, and put its own geometry into the level
//! render pass. A native mod is the same Rust source with no sandbox, which is
//! also why the launcher asks the player to allow native code.
//!
//! ## Layout
//!
//! | module | ported from | what it does |
//! |---|---|---|
//! | [`protocol`] | `VsServerBridge` | the v14 wire format, byte for byte |
//! | [`session`] | `VsServerBridge` threads | TCP, frames, reconnect backoff |
//! | [`world`] | `VsWorldCache`, `VsChunkApplier` | coordinates, columns, deltas |
//! | [`lod`] | `VsLodSection*`, `VsLodSectionManager` | sections, meshing, selection |
//! | [`engine`] | `VsLodRenderer` glue | the one seam that touches the game |
//! | [`catalog`] | `VsCatalog` | the bundled block/item dump |
//!
//! ## What is proven here, and what is not
//!
//! Everything above [`engine`] is engine-independent and covered by
//! `cargo test`. The game side is a single trait, because Horizon's mod API is
//! `api = "0.2"` (experimental) and its reference is not public: `src/horizon/`
//! records exactly which calls are still to be confirmed against a real build.
//! Nothing in this crate pretends to compile against an SDK it has not seen.

pub mod column;
pub mod engine;
pub mod lod;
pub mod protocol;
pub mod session;
pub mod world;

pub mod catalog;

pub mod horizon;

/// A trait mod's entry point. Both consumers call `vsbridge::hooks()`:
/// the launcher's generated executable, and Horizon's native-mods build, which writes
/// `Box::new(<crate>::hooks()) as Box<dyn horizon_client::mod_api::Hooks>` into its own
/// `android_main.rs` (`packaging/android/native_stage_bundles.py`, `--wire-api`). That is why the
/// return type is `impl Hooks` and not a box: theirs wraps ours in one.
pub use horizon::state::hooks;

/// Settings the player changes, mirroring the Java `VsBridgeConfig`.
#[derive(Clone, Copy, Debug)]
pub struct Settings {
    /// Draw the far field at all.
    pub lod_enabled: bool,
    /// LOD radius in VS columns (32 blocks each): 4..128.
    pub lod_render_distance_cols: i32,
    /// Level 0 radius in VS columns: 2..32.
    pub lod_detail_radius_cols: i32,
    /// Far plane padding beyond the LOD radius, in blocks.
    pub far_pad_blocks: f32,
}

impl Default for Settings {
    fn default() -> Self {
        // 128 columns = 4096 blocks: the top of the Android/Pojav budget, and
        // the same default the Java build shipped (64 columns = 2048 blocks).
        Settings {
            lod_enabled: true,
            lod_render_distance_cols: 64,
            lod_detail_radius_cols: 8,
            far_pad_blocks: 256.0,
        }
    }
}

impl Settings {
    /// Clamps every field into the range the server and the GPU can serve.
    pub fn sanitised(mut self) -> Settings {
        self.lod_render_distance_cols = self.lod_render_distance_cols.clamp(4, 128);
        self.lod_detail_radius_cols = self.lod_detail_radius_cols.clamp(2, 32);
        self.far_pad_blocks = self.far_pad_blocks.clamp(64.0, 1024.0);
        self
    }

    /// LOD radius in blocks.
    pub fn lod_max_blocks(&self) -> f32 {
        self.lod_render_distance_cols as f32 * 32.0
    }

    /// Far plane the renderer must use: LOD radius plus padding.
    pub fn z_far(&self) -> f32 {
        self.lod_max_blocks() + self.far_pad_blocks
    }
}

/// The bridge: one session, one mirror, one LOD world.
pub struct Bridge {
    pub settings: Settings,
    pub session: Option<session::Session>,
    pub driver: engine::FrameDriver,
    events: Vec<session::Event>,
}

impl Bridge {
    pub fn new(settings: Settings) -> Bridge {
        let s = settings.sanitised();
        Bridge {
            settings: s,
            session: None,
            driver: engine::FrameDriver::new(s.lod_max_blocks(), s.lod_detail_radius_cols),
            events: Vec::new(),
        }
    }

    /// Connects to `<host>:<port>` and sends `HELLO`.
    pub fn connect(&mut self, host: &str, port: u16, name: &str, uuid: u128) -> std::io::Result<()> {
        self.session = Some(session::Session::connect((host, port), name, uuid)?);
        Ok(())
    }

    /// Drains the network and applies it to the mirror and the LOD world.
    ///
    /// Call once per tick, before [`Bridge::frame`].
    pub fn pump_network(&mut self) -> usize {
        self.events.clear();
        let Some(session) = self.session.as_ref() else {
            return 0;
        };
        let mut buf = Vec::with_capacity(64);
        session.poll(&mut buf);
        let mut applied = 0;
        for ev in &buf {
            applied += self.apply_event(ev);
        }
        self.events = buf;
        applied
    }

    fn apply_event(&mut self, ev: &session::Event) -> usize {
        match ev {
            session::Event::WorldInfo(info) => {
                self.driver.mirror.apply_world_info(info);
                self.driver.lod.manifest.clear();
                self.driver.lod.sections.clear();
                self.driver.lod.meshes.clear();
                self.driver.lod.in_flight.clear();
                1
            }
            session::Event::Manifest(m) => {
                self.driver
                    .lod
                    .apply_manifest(m.full_reset, &m.keys, &m.revisions);
                m.keys.len()
            }
            session::Event::Column(col) | session::Event::Bundle(col) => {
                if col.empty {
                    return 0;
                }
                self.driver
                    .mirror
                    .put_column_layer(col.cx, col.cz, col.size_y, &col.voxels);
                1
            }
            session::Event::Section {
                key,
                revision,
                retryable,
                blob,
            } => {
                let ok = self.driver.lod.accept(*key, *revision, *retryable, blob);
                usize::from(ok)
            }
            _ => 0,
        }
    }

    /// Events produced by the last [`Bridge::pump_network`].
    pub fn last_events(&self) -> &[session::Event] {
        &self.events
    }

    /// Runs one frame against the host.
    pub fn frame(
        &mut self,
        host: &mut dyn engine::EngineHost,
        meta: Option<&dyn lod::LodMetaSource>,
        tint: Option<&dyn lod::TintSampler>,
        now_ms: u64,
    ) {
        let mut to_send: Vec<u64> = Vec::new();
        // Split the borrow: the driver writes requests, the session sends them.
        let session = self.session.as_ref();
        let mut sink = |keys: &[u64]| to_send.extend_from_slice(keys);
        self.driver.frame(host, meta, tint, &mut sink, now_ms);
        if let (Some(s), false) = (session, to_send.is_empty()) {
            s.request_lod_sections(&to_send);
        }
    }

    /// The VS position of the camera, in blocks.
    pub fn camera_vs(&self) -> (f64, f64) {
        let cam = self.driver.mirror.layout;
        let x = cam.spawn_x as f64;
        let z = cam.spawn_z as f64;
        (x, z)
    }

    /// `/vsbridge status`.
    pub fn status(&self) -> String {
        let lod = &self.driver.lod;
        format!(
            "vsbridge {} | VS {} | LOD {} ({} cols / {} blocks, detail {} cols) | manifest {} | loaded {} | meshes {} | in flight {} | {:.1} MiB gpu",
            env!("CARGO_PKG_VERSION"),
            if self.driver.mirror.savegame_id.is_empty() {
                "not connected".to_string()
            } else {
                self.driver.mirror.savegame_id.clone()
            },
            if self.settings.lod_enabled { "on" } else { "off" },
            self.settings.lod_render_distance_cols,
            self.settings.lod_max_blocks() as i32,
            self.settings.lod_detail_radius_cols,
            lod.manifest.len(),
            lod.sections.len(),
            lod.meshes.len(),
            lod.in_flight.len(),
            lod.gpu_bytes() as f64 / (1024.0 * 1024.0),
        )
    }
}
