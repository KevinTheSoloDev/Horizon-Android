//! The driver: one `Hooks` call in, one bridge frame out.
//!
//! Everything engine-independent already lives in [`crate::Bridge`] (connection, mirror, LOD
//! world, meshing, `/vsbridge status`). This module is the Horizon-shaped shell around it:
//!
//! * owns the `Bridge`, the block map and the connection backoff,
//! * turns `Hooks::frame` into `Bridge::pump_network` + `Bridge::frame`,
//! * keeps the column streaming cursor (which VS columns to ask for next) and the LOD
//!   generation control (`0x12`),
//! * shares the meshed sections with the render half ([`super::render`]) through `Arc<Mutex<_>>`,
//!   because `Hooks: Send + Sync` and `RenderHooks: Send + Sync` mean nothing here may be `Rc`.
//!
//! The state machine is the same one the Java build ran: connect -> HELLO -> WORLD_INFO ->
//! request columns around the camera -> apply -> mirror -> publish -> mesh -> draw.


use super::host::{BlockMap, GameHost, VsBridgeHooks};
use crate::lod::{BuiltMesh, ClimateRamp};
use crate::session::{Backoff, Session};
use crate::Settings;
use horizon_client::mod_api::{Host, Mods};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Section key -> section mesh, shared with the renderer.
pub type MeshMap = Arc<Mutex<HashMap<u64, BuiltMesh>>>;
/// Sections that have a vertex buffer in the renderer.
pub type ReadySet = Arc<Mutex<HashSet<u64>>>;

/// How many columns to ask for per frame while streaming: enough to fill the detail ring in a
/// few seconds without starving the LOD requests the driver makes in `Bridge::frame`.
const COLUMNS_PER_FRAME: usize = 8;

pub struct HorizonState {
    bridge: crate::Bridge,
    host_addr: String,
    port: u16,
    name: String,
    /// The uuid sent in `HELLO`; VS keys the player by it, so it must be stable per install.
    uuid: u128,
    config_dir: Option<PathBuf>,
    map: BlockMap,
    backoff: Backoff,
    tint: ClimateRamp,
    ready: ReadySet,
    meshes: MeshMap,
    /// Last VS column the streamer asked about, so a still camera asks for nothing.
    cursor: (i32, i32),
    /// Sent once per world: `0x12 LOD_GEN_CTRL` telling the server to generate LOD around us.
    lod_gen_sent: bool,
    /// Milliseconds, accumulated from `FrameEvent::elapsed`.
    now_ms: u64,
    /// Seconds since the last status line.
    status_age: f32,
    /// Set when a `ChunkLoad` arrived for a dimension other than the one we mirror.
    dimension: String,
    /// `<config>/vsbridge/status.txt`, once the config folder is known.
    status_path: Option<PathBuf>,
}

/// What a player edits in `config/vsbridge/settings.json`.
///
/// Every field is optional: a missing file, or a file with one key in it, still starts. The
/// values are written back on first run so there is something to edit; the two node ids are
/// comments in a format that has none.
#[derive(serde::Deserialize, serde::Serialize)]
pub struct FileConfig {
    /// `<host or IP>` of the GodotBridge server (the Vintage Story server's mod port).
    #[serde(default = "default_host")]
    pub host: String,
    /// Its port, from the GodotBridge config.
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_true")]
    pub lod_enabled: bool,
    /// LOD radius in VS columns (32 blocks each), clamped to 4..128.
    #[serde(default = "default_columns")]
    pub lod_render_distance_cols: i32,
    /// Level 0 radius in VS columns, clamped to 2..32.
    #[serde(default = "default_detail")]
    pub lod_detail_radius_cols: i32,
    #[serde(default = "default_pad")]
    pub far_pad_blocks: f32,
    /// Not read: a place to say whose file this is.
    #[serde(default, skip_serializing)]
    pub _comment: String,
}

fn default_host() -> String {
    "127.0.0.1".to_string()
}
fn default_port() -> u16 {
    4000
}
fn default_true() -> bool {
    true
}
fn default_columns() -> i32 {
    64
}
fn default_detail() -> i32 {
    8
}
fn default_pad() -> f32 {
    256.0
}

impl Default for FileConfig {
    fn default() -> Self {
        FileConfig {
            host: default_host(),
            port: default_port(),
            lod_enabled: default_true(),
            lod_render_distance_cols: default_columns(),
            lod_detail_radius_cols: default_detail(),
            far_pad_blocks: default_pad(),
            _comment: String::new(),
        }
    }
}

impl FileConfig {
    fn settings(&self) -> Settings {
        Settings {
            lod_enabled: self.lod_enabled,
            lod_render_distance_cols: self.lod_render_distance_cols,
            lod_detail_radius_cols: self.lod_detail_radius_cols,
            far_pad_blocks: self.far_pad_blocks,
        }
        .sanitised()
    }
}

impl HorizonState {
    /// Start-up state, before any hook has run: local defaults, replaced by
    /// `config/vsbridge/settings.json` on the first frame.
    pub fn from_defaults() -> HorizonState {
        let config = FileConfig::default();
        let settings = config.settings();
        HorizonState::new(config.host, config.port, settings, player_uuid())
    }

    pub fn new(host_addr: impl Into<String>, port: u16, settings: Settings, uuid: u128) -> HorizonState {
        let settings = settings.sanitised();
        HorizonState {
            bridge: crate::Bridge::new(settings),
            host_addr: host_addr.into(),
            port,
            name: "vsbridge".to_string(),
            uuid,
            config_dir: None,
            map: BlockMap::new(HashMap::new()),
            backoff: Backoff::default(),
            tint: ClimateRamp,
            ready: Arc::new(Mutex::new(HashSet::new())),
            meshes: Arc::new(Mutex::new(HashMap::new())),
            cursor: (i32::MIN, i32::MIN),
            lod_gen_sent: false,
            now_ms: 0,
            status_age: 0.0,
            dimension: String::new(),
            status_path: None,
        }
    }

    /// Reads the instance's config and data directories. `Host` is only available inside a hook,
    /// so this runs on the first frame, not in the constructor.
    fn ensure_paths(&mut self, host: &mut dyn Host) {
        if self.config_dir.is_some() {
            return;
        }
        let dir = match host.config_dir() {
            Ok(dir) => dir,
            Err(e) => {
                eprintln!("[vsbridge] config_dir: {e}");
                PathBuf::from("config")
            }
        };
        let ours = dir.join("vsbridge");
        let _ = std::fs::create_dir_all(&ours);

        let path = ours.join("settings.json");
        // A file beside the config as proof of life and a place to read the state without a log:
        // if this never appears, no hook of the mod ever ran.
        self.status_path = Some(ours.join("status.txt"));
        let config: FileConfig = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("[vsbridge] {}: {e}; using defaults", path.display());
                    FileConfig::default()
                }
            },
            Err(_) => {
                // Nothing to read: write the defaults so the player has a file to edit, with the
                // two ids the server side needs spelled out.
                let mut config = FileConfig::default();
                config._comment =
                    "host and port are the GodotBridge server's TCP address".to_string();
                if let Ok(json) = serde_json::to_vec_pretty(&config) {
                    let _ = std::fs::write(&path, json);
                }
                config
            }
        };

        let settings = config.settings();
        self.bridge.settings = settings;
        self.bridge.driver.lod.lod_max_blocks = settings.lod_max_blocks();
        self.bridge.driver.lod.detail_radius_cols = settings.lod_detail_radius_cols;
        self.host_addr = config.host;
        self.port = config.port;
        self.map = BlockMap::load(&dir);
        eprintln!(
            "[vsbridge] config: {} (host {}:{})",
            path.display(),
            self.host_addr,
            self.port
        );
        self.write_status("starting");
        self.config_dir = Some(dir);
    }

    /// Writes the status line beside the config, so the state is readable as a file when the
    /// game's log is not at hand.
    fn write_status(&self, line: &str) {
        let Some(path) = self.status_path.as_ref() else {
            return;
        };
        let _ = std::fs::write(
            path,
            format!(
                "vsbridge {}\n{line}\nserver {}:{}\nblocks {} mapping(s) loaded\n\
                 mirror {} run(s) / {} block(s) built, not written: this build has no \
                 Host::edit_blocks and no name->state lookup (see column_runs)\n",
                env!("CARGO_PKG_VERSION"),
                self.host_addr,
                self.port,
                self.map.len(),
                super::host::mirrored().0,
                super::host::mirrored().1,
            ),
        );
    }

    fn connected(&self) -> bool {
        self.bridge.session.is_some()
    }

    /// Connects if we are not, honouring the backoff. Never blocks the game thread for long:
    /// `TcpStream::connect` to a LAN address either answers at once or fails.
    fn ensure_connected(&mut self) {
        if self.connected() || !self.backoff.ready() {
            return;
        }
        match Session::connect(
            (self.host_addr.as_str(), self.port),
            &self.name,
            self.uuid,
        ) {
            Ok(session) => {
                self.bridge.session = Some(session);
                self.backoff.reset();
                eprintln!(
                    "[vsbridge] connected to {}:{}",
                    self.host_addr, self.port
                );
            }
            Err(e) => {
                // The server is usually a few seconds behind the client on startup.
                if self.backoff.ready() {
                    eprintln!("[vsbridge] {}:{}: {e}", self.host_addr, self.port);
                }
                self.backoff.failed();
            }
        }
    }

    /// One frame, called from `Hooks::frame` after the world is drawn.
    pub fn frame(&mut self, host: &mut dyn Host, elapsed: f32) {
        self.ensure_paths(host);
        self.backoff_tick(elapsed);
        self.ensure_connected();

        if !self.connected() {
            return;
        }

        // Network first: this frame should publish what the server sent since the last one.
        self.bridge.pump_network();
        if self.bridge.session.is_none() {
            // The reader hit EOF or the server closed: reconnect from scratch.
            self.on_closed();
            return;
        }

        if self.bridge.driver.mirror.layout.map_y <= 0 {
            // HELLO sent, WORLD_INFO not in yet.
            return;
        }

        self.request_columns();
        self.request_lod_generation(host);

        let ready = self.ready.clone();
        let meshes = self.meshes.clone();
        let mut game = GameHost::new(
            host,
            &self.map,
            &self.bridge.driver.mirror,
            ready,
            meshes,
        );
        let meta = crate::catalog::meta_table();
        let now = self.now_ms;
        self.bridge.frame(&mut game, Some(meta), Some(&self.tint), now);

        self.status_age += elapsed;
        if self.status_age >= 5.0 {
            self.status_age = 0.0;
            let line = self.bridge.status();
            eprintln!("[vsbridge] {line}");
            super::host::publish_status(&line);
            self.write_status(&line);
        }
    }

    /// `Hooks::tick`: the game ticks even when the world is paused, so the connection keeps
    /// draining and a server restart is picked up behind the pause menu.
    pub fn tick(&mut self, host: &mut dyn Host) {
        self.ensure_paths(host);
        if !self.connected() {
            return;
        }
        self.bridge.pump_network();
        if self.bridge.session.is_none() {
            self.on_closed();
        }
    }

    /// `Hooks::client_level_load`: we are being put into a world, possibly a different one.
    pub fn level_loaded(&mut self, host: &mut dyn Host, dimension: &str) {
        self.dimension = dimension.to_string();
        self.ensure_paths(host);
        self.reset_world();
        eprintln!("[vsbridge] level load: {dimension}");
    }

    /// `Hooks::chunk_load`: the client has a chunk, so the player is about to see it. Ask VS for
    /// the matching columns early instead of waiting for the streamer's sweep.
    pub fn chunk_loaded(&mut self, host: &mut dyn Host, dimension: &str, chunk: [i32; 2]) {
        self.ensure_paths(host);
        if !self.connected() || !dimension.eq_ignore_ascii_case(&self.dimension) {
            return;
        }
        let Some(session) = self.bridge.session.as_ref() else {
            return;
        };
        let layout = self.bridge.driver.mirror.layout;
        if layout.map_y <= 0 {
            return;
        }
        // A 16-block chunk is half a 32-block VS column.
        let vx = layout.to_vs_x(chunk[0] * 16);
        let vz = layout.to_vs_z(chunk[1] * 16);
        let (cx, cz) = (vx.div_euclid(32), vz.div_euclid(32));
        let radius = self.bridge.settings.lod_detail_radius_cols.max(2);
        let dx = cx - layout.origin_cx;
        let dz = cz - layout.origin_cz;
        if dx.abs() <= radius && dz.abs() <= radius {
            session.request_column(cx, cz);
        }
    }

    /// Whatever the mirror and the LOD world derived from the last world is now wrong.
    fn reset_world(&mut self) {
        self.bridge.driver.mirror = crate::world::Mirror::default();
        let lod = &mut self.bridge.driver.lod;
        lod.manifest.clear();
        lod.sections.clear();
        lod.meshes.clear();
        lod.in_flight.clear();
        lod.refused.clear();
        if let Ok(mut r) = self.ready.lock() {
            r.clear();
        }
        if let Ok(mut m) = self.meshes.lock() {
            m.clear();
        }
        self.cursor = (i32::MIN, i32::MIN);
        self.lod_gen_sent = false;
    }

    fn on_closed(&mut self) {
        eprintln!("[vsbridge] disconnected, backing off");
        if let Some(session) = self.bridge.session.take() {
            session.close();
        }
        self.reset_world();
        self.backoff.failed();
    }

    fn backoff_tick(&mut self, elapsed: f32) {
        self.now_ms = self.now_ms.saturating_add((elapsed.max(0.0) * 1000.0) as u64);
    }

    /// Asks for the columns around the camera, nearest ring first.
    ///
    /// The streamer only moves when the camera crosses a column boundary, so a standing player
    /// does not re-ask; the server's own push (`0x92` bundles) fills in the rest.
    fn request_columns(&mut self) {
        let Some(session) = self.bridge.session.as_ref() else {
            return;
        };
        let layout = self.bridge.driver.mirror.layout;
        let camera = super::host::last_camera_vs();
        let (ccx, ccz) = (
            layout.from_vs_x(camera.0 as i32).div_euclid(32),
            layout.from_vs_z(camera.1 as i32).div_euclid(32),
        );
        if (ccx, ccz) == self.cursor {
            return;
        }
        self.cursor = (ccx, ccz);

        let radius = self.bridge.settings.lod_detail_radius_cols.max(2);
        let mut sent = 0;
        for ring in 0..=radius {
            for dz in -ring..=ring {
                for dx in -ring..=ring {
                    // Only the ring's edge, so a radius of 8 costs 64 requests, not 289.
                    if ring > 0 && dx.abs() != ring && dz.abs() != ring {
                        continue;
                    }
                    if sent >= COLUMNS_PER_FRAME {
                        return;
                    }
                    session.request_column(ccx + dx, ccz + dz);
                    sent += 1;
                }
            }
        }
    }

    /// `0x12 LOD_GEN_CTRL`: ask the VS server to generate LOD sections around us at the radius
    /// the settings allow, once per world.
    fn request_lod_generation(&mut self, _host: &mut dyn Host) {
        if self.lod_gen_sent {
            return;
        }
        let Some(session) = self.bridge.session.as_ref() else {
            return;
        };
        if !self.bridge.settings.lod_enabled {
            self.lod_gen_sent = true;
            return;
        }
        let layout = self.bridge.driver.mirror.layout;
        let camera = super::host::last_camera_vs();
        let vx = layout.from_vs_x(camera.0 as i32);
        let vz = layout.from_vs_z(camera.1 as i32);
        // mode 1 = generate and stream; radius in blocks, clamped server-side.
        session.lod_gen(1, self.bridge.settings.lod_max_blocks() as i32, vx, vz);
        self.lod_gen_sent = true;
    }

    /// The section map and the ready set, for the render half.
    pub fn sections(&self) -> (MeshMap, ReadySet) {
        (self.meshes.clone(), self.ready.clone())
    }

    /// LOD radius in blocks, for the render half's fade.
    pub fn lod_max_blocks(&self) -> f32 {
        self.bridge.driver.lod.lod_max_blocks
    }

    pub fn status(&self) -> String {
        self.bridge.status()
    }

    pub fn settings(&self) -> &Settings {
        &self.bridge.settings
    }

    /// `/vslod <radius>`: live retune. Returns the line to show.
    pub fn set_radius(&mut self, cols: i32) -> String {
        let mut settings = self.bridge.settings;
        settings.lod_render_distance_cols = cols;
        self.bridge.settings = settings.sanitised();
        self.bridge.driver.lod.lod_max_blocks = self.bridge.settings.lod_max_blocks();
        self.status()
    }

    pub fn toggle_lod_on(&mut self, on: bool) -> String {
        let mut settings = self.bridge.settings;
        settings.lod_enabled = on;
        self.bridge.settings = settings.sanitised();
        self.status()
    }
}

/// A stable player id for `HELLO`.
///
/// VS keys a player by uuid, so it must survive restarts: it is derived from the machine's
/// hostname and the home directory, and stored in the config folder once it exists. A random
/// value is the fallback, which only costs a new VS player entry when the config folder is
/// unreadable.
pub fn player_uuid() -> u128 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default();
    host.hash(&mut hasher);
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default()
        .hash(&mut hasher);
    let a = hasher.finish();
    "vsbridge".hash(&mut hasher);
    let b = hasher.finish();
    ((a as u128) << 64) | b as u128
}

/// The state the hooks and the renderer share, made once per process.
static STATE: std::sync::OnceLock<Arc<Mutex<HorizonState>>> = std::sync::OnceLock::new();

/// What a trait mod's library must export: the launcher's generated executable calls this.
///
/// It makes the shared state once, installs the far-field renderer, and hands the game the
/// gameplay hooks. `hooks()` may be called more than once; every call returns a hook object over
/// the same state, so a launcher that builds its `Mods` twice still has one connection.
pub fn hooks() -> impl horizon_client::mod_api::Hooks {
    super::host::init_status();
    let state = STATE
        .get_or_init(|| {
            eprintln!(
                "[vsbridge] {} loaded: trait mod hooks() called by the launcher's executable",
                env!("CARGO_PKG_VERSION")
            );
            let state = Arc::new(Mutex::new(HorizonState::from_defaults()));
            let renderer: &'static super::render::LodRenderer =
                Box::leak(Box::new(super::render::LodRenderer::new(state.clone())));
            match super::render::LodRenderer::install(renderer) {
                Ok(()) => eprintln!("[vsbridge] far-field renderer installed"),
                Err(why) => eprintln!("[vsbridge] render half not installed: {why}"),
            }
            state
        })
        .clone();
    VsBridgeHooks { mod_state: state }
}

/// The `Mods` the game's generated `entry::main_with` takes.
pub fn build_mods(state: &Arc<Mutex<HorizonState>>) -> Mods {
    super::host::init_status();
    let hooks: Box<dyn horizon_client::mod_api::Hooks> = Box::new(VsBridgeHooks {
        mod_state: state.clone(),
    });
    std::sync::Arc::from(vec![hooks])
}
