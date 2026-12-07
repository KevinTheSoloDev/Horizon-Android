//! The adapter: `EngineHost` implemented against Horizon's real mod API.
//!
//! Every signature below was read from the fork (`docs/HORIZON_API_MAP.md`), not guessed.
//! The whole module is behind `--features horizon-game`, because it only compiles inside a
//! build that links `horizon-client`; the engine-independent crate is what `cargo test`
//! exercises.
//!
//! Build wiring: this crate is a **trait mod**, so its `Cargo.toml` gains, for the pinned
//! build,
//!
//! ```toml
//! [dependencies]
//! horizon-client = { path = "<game>/crates/horizon-client" }
//! horizon-client-render = { path = "<game>/crates/horizon-client-render" }
//!
//! [features]
//! horizon-game = []
//! ```
//!
//! and the launcher links it by calling `entry::main_with(Mods)`.


use crate::engine::{Camera, EngineHost};
use crate::lod::BuiltMesh;
use crate::world::Mirror;
use horizon_client::mod_api::{self, Hooks, Host, NativeCamera};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// The starter map (`src/data/blocks.default.json`, built by `tools/make-default-blocks.py`):
/// 846 VS terrain blocks (rock, soil, water, lava, snow, ice, sand, gravel, logs, leaves, ores)
/// onto 48 vanilla states. A player's `config/vsbridge/blocks.json` replaces it wholesale.
pub const DEFAULT_BLOCKS: &[u8] =
    include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/data/blocks.default.json"));

/// VS block id -> the Horizon block state a run of it becomes.
///
/// VS has 14,091 blocks and Horizon's palette is vanilla's plus whatever a content mod
/// defines, so this is a mapping, not an identity: a content `.hmod` ships the block
/// definitions, and this table says which of them each VS block maps to. The table is
/// loaded from `config/vsbridge/blocks.json` (`{"game:rock-granite": "vsbridge:granite"}`),
/// so retargeting a block needs no rebuild.
pub struct BlockMap {
    map: HashMap<i32, String>,
    /// Palette entry per distinct state, as `edit_blocks` wants them.
    pub palette: Vec<String>,
    index: HashMap<String, u32>,
}

impl BlockMap {
    pub fn new(map: HashMap<i32, String>) -> BlockMap {
        let mut index = HashMap::new();
        let mut palette = Vec::new();
        for state in map.values() {
            if !index.contains_key(state) {
                index.insert(state.clone(), palette.len() as u32);
                palette.push(state.clone());
            }
        }
        BlockMap { map, palette, index }
    }

    /// The player's map, else the starter map shipped in the bundle.
    pub fn load(config_dir: &std::path::Path) -> BlockMap {
        let path = config_dir.join("vsbridge").join("blocks.json");
        let bytes = std::fs::read(&path).unwrap_or_default();
        let parsed: HashMap<String, String> = serde_json::from_slice(&bytes).unwrap_or_default();
        let mut map = Self::resolve(parsed);
        let source = "config/vsbridge/blocks.json";
        if map.is_empty() {
            // No file, or one that maps nothing: without a map the mirror publishes nothing, so
            // fall back to the starter table rather than silently doing nothing.
            let bundled: HashMap<String, String> =
                serde_json::from_slice(DEFAULT_BLOCKS).unwrap_or_default();
            map = Self::resolve(bundled);
            eprintln!(
                "[vsbridge] no usable blocks.json at {}; using the bundled starter map ({} blocks)",
                path.display(),
                map.len()
            );
            let _ = source;
        } else {
            eprintln!(
                "[vsbridge] {} mapping(s) from {}",
                map.len(),
                path.display()
            );
        }
        BlockMap::new(map)
    }

    /// VS code -> id, through the catalogue.
    fn resolve(parsed: HashMap<String, String>) -> HashMap<i32, String> {
        parsed
            .into_iter()
            .filter_map(|(code, state)| {
                crate::catalog::catalog()
                    .and_then(|c| c.id_of(&code))
                    .map(|id| (id, state))
            })
            .collect()
    }

    /// How many VS blocks the map covers, for the status line.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn state_index(&self, vs_block_id: i32) -> Option<u32> {
        let state = self.map.get(&vs_block_id)?;
        self.index.get(state).copied()
    }
}

/// One vertical run of one VS block: a column, ready to become blocks.
///
/// Deliberately our own type and not the game's `NativeBlockRun`. Two reasons, both read off the
/// fork this ships to (commit 82439cc9):
///
/// * `Host::edit_blocks` — the bulk write — has **no implementation** there: the trait declares it
///   with `unimplemented!()`, `game/mod_api_host_generated.rs` does not override it, and there is no
///   `native_edit_blocks` among the 611 hook points in `game/native_hooks.rs`. Calling it would
///   panic in the player's world.
/// * a client mod has no way to name a block: `NativeBlockRun` wants a `BlockStateId`, and the only
///   lookup that converts a name to one (`BlockRegistry::default_state`) is not reachable through
///   `mod_api` — the trait re-exports the id type only, and `Host` has no name→state call.
///
/// So the mirror is built, counted and shown, and the near field is left to Horizon (the far field
/// is ours and does not need the level). The day that build gains `edit_blocks` or a name→state
/// lookup, this is the only function that has to change: the runs are already the right shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    /// First block, Horizon coordinates.
    pub start: [i32; 3],
    /// How many blocks up from `start` (VS columns run along +Y).
    pub len: u32,
    /// The VS block id, mapped through `BlockMap` before it gets here.
    pub vs_block: i32,
}

pub fn column_runs(
    map: &BlockMap,
    cx: i32,
    cz: i32,
    origin_x: i32,
    origin_z: i32,
    ids: &[i32],
    map_y: i32,
) -> Vec<Run> {
    let mut runs = Vec::new();
    for z in 0..32 {
        for x in 0..32 {
            let wx = cx * 32 + x - origin_x;
            let wz = cz * 32 + z - origin_z;
            let base_of = |y: i32| (y as usize) * 1024 + (z as usize) * 32 + x as usize;
            let mut y = 0;
            while y < map_y {
                let id = ids.get(base_of(y)).copied().unwrap_or(0);
                let mut run = 1;
                while y + run < map_y && ids.get(base_of(y + run)).copied().unwrap_or(0) == id {
                    run += 1;
                }
                if map.state_index(id).is_some() {
                    runs.push(Run {
                        start: [wx, y, wz],
                        len: run as u32,
                        vs_block: id,
                    });
                }
                y += run;
            }
        }
    }
    runs
}

/// Runs and blocks the mirror has built since start, and whether the first one has been reported.
static MIRRORED: Mutex<Option<(u64, u64)>> = Mutex::new(None);
static MIRROR_WHY_REPORTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn count_mirrored(runs: usize, blocks: u64) {
    if let Ok(mut cell) = MIRRORED.lock() {
        let e = cell.get_or_insert((0, 0));
        e.0 += runs as u64;
        e.1 += blocks;
    }
    if !MIRROR_WHY_REPORTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        eprintln!(
            "[vsbridge] mirror built, not written: this build's Host::edit_blocks is unimplemented \
             and a client mod cannot name a block state (see column_runs)"
        );
    }
}

/// `(runs, blocks)` the mirror has built, for `/vstatus` and `status.txt`.
pub fn mirrored() -> (u64, u64) {
    MIRRORED.lock().ok().and_then(|g| *g).unwrap_or((0, 0))
}

/// `EngineHost` over one Hook call's `Host`.
///
/// The host reference is held for the length of a hook, which is why this is built per call
/// instead of stored.
pub struct GameHost<'a> {
    /// Held for the hook call and not read yet: the write path that would use it needs a
    /// `BlockStateId`, which this build cannot name (see [`column_runs`]).
    #[allow(dead_code)]
    host: &'a mut dyn Host,
    pub map: &'a BlockMap,
    pub origin_x: i32,
    pub origin_z: i32,
    pub map_y: i32,
    pub camera: Camera,
    /// Sections uploaded this frame, so the renderer knows what to draw.
    pub ready: Arc<Mutex<std::collections::HashSet<u64>>>,
    /// Section meshes, shared with the render thread.
    pub meshes: Arc<Mutex<HashMap<u64, BuiltMesh>>>,
    #[allow(dead_code)]
    dimension: String,
}

impl<'a> GameHost<'a> {
    pub fn new(
        host: &'a mut dyn Host,
        map: &'a BlockMap,
        mirror: &Mirror,
        ready: Arc<Mutex<std::collections::HashSet<u64>>>,
        meshes: Arc<Mutex<HashMap<u64, BuiltMesh>>>,
    ) -> GameHost<'a> {
        let camera = host
            .camera()
            .map(camera_from)
            .unwrap_or(Camera {
                x: 0.0,
                y: 70.0,
                z: 0.0,
                near_render_chunks: 12,
            });
        // The mirror layout maps Horizon blocks to VS blocks; before WORLD_INFO the layout is
        // zeroed, and the raw position is what the streamer would use anyway.
        store_camera_vs((
            mirror.layout.to_vs_x(camera.x as i32) as f64,
            mirror.layout.to_vs_z(camera.z as i32) as f64,
        ));
        GameHost {
            dimension: host.dimension().to_string(),
            host,
            map,
            origin_x: mirror.layout.origin_cx * 32,
            origin_z: mirror.layout.origin_cz * 32,
            map_y: mirror.layout.map_y,
            camera,
            ready,
            meshes,
        }
    }
}

fn camera_from(c: NativeCamera) -> Camera {
    Camera {
        x: c.position[0],
        y: c.position[1] + c.eye_height as f64,
        z: c.position[2],
        // Horizon's own view distance is not in the camera; the adapter reads it from the
        // game's settings host (`Host::setting("renderDistance")`) where that is available.
        near_render_chunks: 12,
    }
}

impl EngineHost for GameHost<'_> {
    fn publish_column(&mut self, cx: i32, cz: i32, ids: &[i32]) {
        let runs = column_runs(
            self.map,
            cx,
            cz,
            self.origin_x,
            self.origin_z,
            ids,
            self.map_y,
        );
        if runs.is_empty() {
            return;
        }
        let blocks: u64 = runs.iter().map(|r| r.len as u64).sum();
        count_mirrored(runs.len(), blocks);
    }

    fn upload_lod_section(&mut self, mesh: &BuiltMesh) {
        if let Ok(mut ready) = self.ready.lock() {
            ready.insert(mesh.key);
        }
        if let Ok(mut meshes) = self.meshes.lock() {
            meshes.insert(mesh.key, mesh.clone());
        }
    }

    fn release_lod_section(&mut self, key: u64) {
        if let Ok(mut ready) = self.ready.lock() {
            ready.remove(&key);
        }
        if let Ok(mut meshes) = self.meshes.lock() {
            meshes.remove(&key);
        }
    }

    fn reset_world(&mut self) {
        if let Ok(mut ready) = self.ready.lock() {
            ready.clear();
        }
        if let Ok(mut meshes) = self.meshes.lock() {
            meshes.clear();
        }
    }

    fn camera(&self) -> Camera {
        self.camera
    }

    fn status_line(&mut self, line: &str) {
        // The HUD panel is a render-side surface in Horizon, so the adapter logs and lets the
        // render module pick the line up through `VSBRIDGE_STATUS`.
        eprintln!("[vsbridge] {line}");
        if let Some(cell) = VSBRIDGE_STATUS.get() {
            if let Ok(mut guard) = cell.lock() {
                *guard = line.to_string();
            }
        }
    }
}

/// Last status line, read by the HUD/render side.
pub static VSBRIDGE_STATUS: std::sync::OnceLock<Mutex<String>> = std::sync::OnceLock::new();

/// The camera in VS blocks from the last frame that had one, so the column streamer can work
/// without a `Host` reference (it runs before `GameHost` is built).
static LAST_CAMERA_VS: std::sync::OnceLock<Mutex<(f64, f64)>> = std::sync::OnceLock::new();

/// Fills the process-wide cells; called once at install.
pub fn init_status() {
    VSBRIDGE_STATUS.get_or_init(|| Mutex::new(String::new()));
    LAST_CAMERA_VS.get_or_init(|| Mutex::new((0.0, 0.0)));
}

/// Publishes one line where the HUD and `/vslod` can read it.
pub fn publish_status(line: &str) {
    if let Some(cell) = VSBRIDGE_STATUS.get() {
        if let Ok(mut guard) = cell.lock() {
            guard.clear();
            guard.push_str(line);
        }
    }
}

/// The camera in VS blocks, as of the last frame.
pub fn last_camera_vs() -> (f64, f64) {
    match LAST_CAMERA_VS.get() {
        Some(cell) => cell.lock().map(|g| *g).unwrap_or((0.0, 0.0)),
        None => (0.0, 0.0),
    }
}

fn store_camera_vs(pos: (f64, f64)) {
    if let Some(cell) = LAST_CAMERA_VS.get() {
        if let Ok(mut guard) = cell.lock() {
            *guard = pos;
        }
    }
}

/// `Hooks` for the gameplay half of the bridge.
///
/// These four hooks are exactly the ones the port needed from the Java build:
/// `frame` (was `RenderWorldLastEvent`), `client_level_load` (was `ClientConnectedToServerEvent`),
/// `chunk_load` (was the chunk-provider hook), and `tick` (was `ServerTickEvent`).
pub struct VsBridgeHooks {
    pub mod_state: Arc<Mutex<super::state::HorizonState>>,
}

impl VsBridgeHooks {
    fn with<R>(&self, f: impl FnOnce(&mut super::state::HorizonState) -> R) -> R {
        let mut guard = self.mod_state.lock().expect("vsbridge state poisoned");
        f(&mut guard)
    }
}

impl Hooks for VsBridgeHooks {
    fn frame(&self, host: &mut dyn Host, event: &mut mod_api::FrameEvent) {
        self.with(|state| state.frame(host, event.elapsed.as_secs_f32()));
    }

    fn tick(&self, host: &mut dyn Host, _event: &mut mod_api::TickEvent) {
        self.with(|state| state.tick(host));
    }

    fn client_level_load(&self, host: &mut dyn Host, event: &mut mod_api::ClientLevelLoadEvent<'_>) {
        self.with(|state| state.level_loaded(host, event.dimension));
    }

    fn chunk_load(&self, host: &mut dyn Host, event: &mut mod_api::ChunkLoadEvent<'_>) {
        self.with(|state| state.chunk_loaded(host, event.dimension, event.chunk));
    }

    fn commands(&self, _host: &mut dyn Host, event: &mut mod_api::CommandsEvent<'_>) {
        event.commands.push("vslod");
    }

    /// The same name in a server's command tree (`NativeCommand`: usage plus the operator level
    /// needed to see it), so `/vslod` completes on a dedicated server's clients too.
    fn register_commands(
        &self,
        _host: &mut dyn Host,
        event: &mut mod_api::RegisterCommandsEvent<'_>,
    ) {
        event
            .commands
            .push(mod_api::NativeCommand::new("/vslod [on|off|<columns 4..128>]"));
    }

    /// `/vslod` — the whole command surface of the port so far, same words as the Java build:
    /// `/vslod`, `/vslod <cols>`, `/vslod on`, `/vslod off`.
    fn command(&self, host: &mut dyn Host, event: &mut mod_api::CommandEvent<'_>) -> mod_api::Flow {
        let args: Vec<&str> = event.command.split_whitespace().collect();
        let Some((name, rest)) = args.split_first() else {
            return mod_api::Flow::Continue;
        };
        if !name.eq_ignore_ascii_case("vslod") {
            return mod_api::Flow::Continue;
        }

        let line = self.with(|state| match rest.first().copied() {
            None => state.status(),
            Some("on") => state.toggle_lod_on(true),
            Some("off") => state.toggle_lod_on(false),
            Some(arg) => match arg.parse::<i32>() {
                Ok(cols) => state.set_radius(cols),
                Err(_) => format!("usage: /vslod [on|off|<columns 4..128>] | {arg}?"),
            },
        });

        eprintln!("[vsbridge] /vslod: {line}");
        publish_status(&line);
        // The player who ran it, when the hook runs with one (server side); a client-side
        // command has no acting player and the line goes to the log and the status cell.
        if let Some(player) = host.acting_player() {
            host.tell(player.uuid, line.as_str().into());
        }
        mod_api::Flow::Cancel
    }
}
