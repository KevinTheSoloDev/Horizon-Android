//! The Horizon side of the bridge.
//!
//! **The API is known now.** Upstream `horizon-rust/horizon` was taken down, but the maintained
//! fork `kkerneldev/Elyhorizon` (MIT) carries the same trait-mod API, so every call this crate
//! makes was read from source rather than guessed. The full map — with file and line — is
//! `docs/HORIZON_API_MAP.md`; the short version:
//!
//! | Seam | Horizon API | Where |
//! |---|---|---|
//! | 1. TCP to the VS server | none needed: native code, `std::net` | `src/session.rs` |
//! | 2. Write the mirrored world | `Host::edit_blocks(&str, &NativeBlockEdit)` (API 126), vertical runs | `game/native_world_edit.rs:28` |
//! | 3. Draw the far field | `RenderHooks::world_drawn(&mut WorldDrawn)` (API 58), raw wgpu | `gfx/native_render.rs:44` |
//! | 4. Frame + camera | `Hooks::frame`, `Host::camera() -> Option<NativeCamera>` | `mod_api/generated.rs`, `mod_api.rs:59` |
//! | 5. Commands, text | `Hooks::command`/`register_commands`, `Host::tell`/`action_bar`/`run_command` | `mod_api/generated*.rs` |
//! | 6. Config, data | `Host::config_dir()`, `world_dir()`, `data(path)` | `mod_api/generated_host.rs` |
//!
//! The mapping is close to a gift: `edit_blocks` takes **vertical runs up a column**, which is
//! exactly the shape a Vintage Story column decodes to, and `world_drawn` hands over the device,
//! queue, encoder, colour and depth views, so the port keeps its own pipeline and shader instead
//! of bending the game's chunk renderer.
//!
//! One consequence to keep in mind: `edit_blocks` acts on **the authoritative level being
//! ticked**. The bridge therefore mirrors VS into Horizon's own integrated server — single
//! player, LAN host, or a dedicated server — not into a world hosted elsewhere.
//!
//! Modules:
//!
//! * [`VsBridgeMod`] — engine-independent surface (`/vslod`, settings, status); unit-tested.
//! * `state` — the driver: connection, mirror, meshing, publication (`--features horizon-game`).
//! * `host` — `EngineHost` over `Host`, including the column-to-runs publisher.
//! * `render` — the `RenderHooks` far-field pass and its WGSL shader.

pub mod host;
pub mod render;
pub mod shader;
pub mod state;

use crate::engine::{Camera, EngineHost};
use crate::session::Event;
use crate::Settings;

/// Handle the host drives.
pub struct VsBridgeMod {
    pub bridge: crate::Bridge,
    /// Player name sent in `HELLO`.
    pub player_name: String,
    /// Stable per-installation UUID; the host writes it once.
    pub uuid: u128,
    /// Whether the block table has been pushed.
    pub tick: u64,
}

impl VsBridgeMod {
    pub fn new(settings: Settings, player_name: impl Into<String>, uuid: u128) -> VsBridgeMod {
        VsBridgeMod {
            bridge: crate::Bridge::new(settings),
            player_name: player_name.into(),
            uuid,
            tick: 0,
        }
    }

    /// Connects; safe to call every frame — it no-ops while connected.
    pub fn ensure_connected(&mut self, host: &str, port: u16) {
        if self.bridge.session.is_some() {
            return;
        }
        if let Err(e) = self
            .bridge
            .connect(host, port, &self.player_name, self.uuid)
        {
            let _ = e;
        }
    }

    /// One client tick: drain the network, run a frame against `host`.
    pub fn tick(
        &mut self,
        host: &mut dyn EngineHost,
        meta: Option<&dyn crate::lod::LodMetaSource>,
        tint: Option<&dyn crate::lod::TintSampler>,
    ) {
        self.tick += 1;
        self.bridge.pump_network();
        let now_ms = self.tick.saturating_mul(50);
        self.bridge.frame(host, meta, tint, now_ms);
    }

    /// Events the last tick produced, for the host's own log.
    pub fn drain_events(&mut self) -> Vec<&Event> {
        self.bridge.last_events().iter().collect()
    }

    /// `/vslod <on|off|status|gen [blocks]|stop|4..128>`.
    pub fn command(&mut self, args: &[&str], camera: Camera) -> String {
        let settings = &mut self.bridge.settings;
        match args.first().copied() {
            None | Some("status") => self.bridge.status(),
            Some("on") => {
                settings.lod_enabled = true;
                "LOD on".to_string()
            }
            Some("off") => {
                settings.lod_enabled = false;
                "LOD off".to_string()
            }
            Some("gen") => {
                let blocks = args
                    .get(1)
                    .and_then(|s| s.parse::<i32>().ok())
                    .unwrap_or((settings.lod_max_blocks()) as i32)
                    .clamp(128, 8192);
                let vx = self.bridge.driver.mirror.layout.to_vs_x(camera.x as i32);
                let vz = self.bridge.driver.mirror.layout.to_vs_z(camera.z as i32);
                if let Some(s) = self.bridge.session.as_ref() {
                    s.lod_gen(2, blocks, vx, vz);
                }
                format!("asked the server to build {blocks} blocks of horizon around ({vx}, {vz})")
            }
            Some("stop") => {
                if let Some(s) = self.bridge.session.as_ref() {
                    s.lod_gen(0, 0, 0, 0);
                }
                "asked the server to stop building the horizon".to_string()
            }
            Some(n) => match n.parse::<i32>() {
                Ok(cols) => {
                    settings.lod_render_distance_cols = cols;
                    let s = settings.sanitised();
                    *settings = s;
                    self.bridge.driver.lod.lod_max_blocks = s.lod_max_blocks();
                    format!(
                        "LOD radius {} cols ({} blocks)",
                        s.lod_render_distance_cols,
                        s.lod_max_blocks() as i32
                    )
                }
                Err(_) => "usage: /vslod <on|off|status|gen [blocks]|stop|4..128>".to_string(),
            },
        }
    }
}
