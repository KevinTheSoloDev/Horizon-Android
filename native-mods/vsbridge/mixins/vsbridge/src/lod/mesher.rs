//! Direct RLE-interval 3D mesher for Vintage Horizons sections.
//!
//! This is the port of `VsLodSectionMesher.java`. It subtracts the neighbour
//! column's RLE intervals from every column's own interval, so one tall quad
//! covers a whole exposed cliff or overhang span instead of one quad per block.
//! Level 0 sections are additionally sliced into the 16 Minecraft chunks they
//! cover, so the near field can hand each chunk to the engine while the rest
//! stays on the far-terrain path.
//!
//! Vertex layout is unchanged from the Java build (40 bytes), so numbers from
//! the Java verification harness can be compared with this port line for line:
//!
//! ```text
//! 0..12   f32 x, y, z           position, section-local blocks
//! 12..16  u8  r, g, b, a        baked shade * climate tint
//! 16..24  f32 u, v              local UV inside the quad (0..step, 0..height)
//! 24..40  f32 atlas rect        u0, v0, u1, v1 of the block face in the atlas
//! ```

use super::section::{Section, COLUMNS, GRID};
use super::tint::TintSampler;

/// Bytes per vertex.
pub const VERTEX_STRIDE: usize = 40;

/// `VsLodShader` attribute index of the atlas rect (position 0, colour 1, uv 2).
pub const ATTR_ATLAS_RECT: u32 = 6;

/// Minecraft `EnumFacing` index order: DOWN, UP, NORTH, SOUTH, WEST, EAST.
pub const FACE_DOWN: usize = 0;
pub const FACE_UP: usize = 1;
pub const FACE_NORTH: usize = 2;
pub const FACE_SOUTH: usize = 3;
pub const FACE_WEST: usize = 4;
pub const FACE_EAST: usize = 5;

const DIR_SHADE: [f32; 6] = [0.62, 1.00, 0.86, 0.86, 0.78, 0.78];

/// What the mesher needs to know about one block id.
///
/// The Java build filled this from `VsLodMesher3D.BlockLodMeta` (block boxes +
/// atlas sprites). [`super::catalog_meta`] fills it from the bundled VS block
/// catalogue, and the renderer overrides the atlas rects once it has built the
/// texture array.
#[derive(Clone, Copy, Debug)]
pub struct BlockLodMeta {
    /// Never drawn (air, fire, invisibles).
    pub skip: bool,
    /// Treated as a water surface: its top face sits slightly lower, and water
    /// does not hide water.
    pub is_water: bool,
    /// Hides the face it touches.
    pub is_opaque: bool,
    /// Per face tint rule: 0 plain, 1 climate, 2 seasonal lerp, 3 water.
    pub face_tint_mode: [u8; 6],
    /// Per face atlas rect `[u0, v0, u1, v1]`.
    pub face_rect: [[f32; 4]; 6],
}

impl BlockLodMeta {
    pub const SKIP: BlockLodMeta = BlockLodMeta {
        skip: true,
        is_water: false,
        is_opaque: false,
        face_tint_mode: [0; 6],
        face_rect: [[0.0; 4]; 6],
    };

    /// A plain opaque cube with `rect` on every face.
    pub fn cube(rect: [f32; 4]) -> BlockLodMeta {
        BlockLodMeta {
            skip: false,
            is_water: false,
            is_opaque: true,
            face_tint_mode: [0; 6],
            face_rect: [rect; 6],
        }
    }
}

/// Block id -> [`BlockLodMeta`]. Called once per run, so it must be cheap.
pub trait LodMetaSource {
    fn meta(&self, block_id: i32) -> BlockLodMeta;
}

/// One meshed section, ready to upload.
///
/// `Clone` because the gameplay half hands it to the render half through an `Arc<Mutex<_>>`
/// (`Hooks` and `RenderHooks` are both `Send + Sync`, so the two halves cannot share a borrow).
#[derive(Clone)]
pub struct BuiltMesh {
    pub key: u64,
    pub level: u8,
    pub sx: i32,
    pub sz: i32,
    pub revision: i64,
    /// Tightly packed `VERTEX_STRIDE`-byte vertices, triangles.
    pub vertices: Vec<u8>,
    pub total_verts: u32,
    /// Level 0 only: first vertex of each of the 16 chunks, row-major `qz << 2 | qx`.
    pub slice_start: Option<[u32; 16]>,
    /// Level 0 only: vertex count of each of the 16 chunks.
    pub slice_count: Option<[u32; 16]>,
}

impl BuiltMesh {
    /// Vertex offset of one of the 16 chunks (Level 0).
    pub fn slice(&self, qx: usize, qz: usize) -> Option<(u32, u32)> {
        let starts = self.slice_start?;
        let counts = self.slice_count?;
        let i = (qz << 2) | qx;
        Some((starts[i], counts[i]))
    }
}

struct Emitter<'a> {
    out: Vec<u8>,
    iv_bot: [i32; 32],
    iv_top: [i32; 32],
    tint: &'a dyn TintSampler,
}

/// Meshes one section.
pub fn build_mesh(sec: &Section, meta_src: &dyn LodMetaSource, tint: &dyn TintSampler) -> BuiltMesh {
    let empty = |sec: &Section| BuiltMesh {
        key: sec.key,
        level: sec.level,
        sx: sec.sx,
        sz: sec.sz,
        revision: sec.revision,
        vertices: Vec::new(),
        total_verts: 0,
        slice_start: None,
        slice_count: None,
    };

    if sec.runs.is_empty() || sec.captured.len() < COLUMNS {
        return empty(sec);
    }

    let mut em = Emitter {
        out: Vec::with_capacity(8192 * VERTEX_STRIDE),
        iv_bot: [0; 32],
        iv_top: [0; 32],
        tint,
    };

    let step = sec.block_step();
    let origin_x = sec.origin_x();
    let origin_z = sec.origin_z();

    let mut slice_start = [0u32; 16];
    let mut slice_count = [0u32; 16];
    let level0 = sec.level == 0;

    if level0 {
        for qz in 0..4 {
            for qx in 0..4 {
                let q = (qz << 2) | qx;
                slice_start[q] = (em.out.len() / VERTEX_STRIDE) as u32;
                for gz in qz * 16..qz * 16 + 16 {
                    for gx in qx * 16..qx * 16 + 16 {
                        mesh_column(&mut em, sec, meta_src, gx, gz, step, origin_x, origin_z);
                    }
                }
                slice_count[q] = (em.out.len() / VERTEX_STRIDE) as u32 - slice_start[q];
            }
        }
    } else {
        for gz in 0..GRID {
            for gx in 0..GRID {
                mesh_column(&mut em, sec, meta_src, gx, gz, step, origin_x, origin_z);
            }
        }
    }

    let total_verts = (em.out.len() / VERTEX_STRIDE) as u32;
    BuiltMesh {
        key: sec.key,
        level: sec.level,
        sx: sec.sx,
        sz: sec.sz,
        revision: sec.revision,
        vertices: em.out,
        total_verts,
        slice_start: level0.then_some(slice_start),
        slice_count: level0.then_some(slice_count),
    }
}

#[allow(clippy::too_many_arguments)]
fn mesh_column(
    em: &mut Emitter,
    sec: &Section,
    meta_src: &dyn LodMetaSource,
    gx: usize,
    gz: usize,
    step: i32,
    origin_x: i32,
    origin_z: i32,
) {
    let col = gz * GRID + gx;
    if !sec.captured[col] {
        return;
    }
    let (rs, re) = sec.run_range(col);
    if rs >= re {
        return;
    }

    let temp = sec.temp(gx, gz);
    let rain = sec.rain(gx, gz);
    let vx = origin_x + gx as i32 * step;
    let vz = origin_z + gz as i32 * step;
    let x0 = (gx as i32 * step) as f32;
    let x1 = x0 + step as f32;
    let z0 = (gz as i32 * step) as f32;
    let z1 = z0 + step as f32;

    // Neighbour columns, -1 when the column is outside the 64x64 grid.
    let n_col = (gx < COLUMNS && gz > 0).then(|| (gz - 1) * GRID + gx);
    let s_col = (gz + 1 < GRID).then(|| (gz + 1) * GRID + gx);
    let w_col = (gx > 0).then(|| gz * GRID + (gx - 1));
    let e_col = (gx + 1 < GRID).then(|| gz * GRID + (gx + 1));

    for (idx, r) in (rs..re).enumerate() {
        let run = sec.runs[r];
        let pid = super::section::run_pid(run);
        if pid >= sec.palette_ids.len() {
            continue;
        }
        let bid = sec.palette_ids[pid];
        if bid <= 0 {
            continue;
        }
        let meta = meta_src.meta(bid);
        if meta.skip {
            continue;
        }

        let y_top = super::section::run_y_top(run);
        let y_bot = super::section::run_y_bot(run);
        if y_top <= y_bot {
            continue;
        }

        // Runs deeper than the topmost one are drawn darker: this is the cave
        // and overhang depth cue, without a light bake.
        let light: u8 = if idx == 0 { 0xF0 } else { 0x70 };
        let y_top_f = if meta.is_water {
            y_top as f32 - 0.125
        } else {
            y_top as f32
        };

        // UP: hidden by the run directly above touching this top.
        let mut top_exposed = true;
        if r > rs {
            let above = sec.runs[r - 1];
            if super::section::run_y_bot(above) == y_top {
                let apid = super::section::run_pid(above);
                if apid < sec.palette_ids.len() {
                    let am = meta_src.meta(sec.palette_ids[apid]);
                    if am.is_opaque || (meta.is_water && am.is_water) {
                        top_exposed = false;
                    }
                }
            }
        }
        if top_exposed {
            let rgb = shade(
                resolve_tint(em.tint, &meta, FACE_UP, vx, y_top, vz, temp, rain),
                DIR_SHADE[FACE_UP],
                light,
            );
            emit_quad_up(em, x0, y_top_f, z0, x1, z1, rgb, &meta.face_rect[FACE_UP], step as f32);
        }

        // DOWN: hidden by the run directly below touching this bottom.
        if y_bot > 0 {
            let mut bot_exposed = true;
            if r + 1 < re {
                let below = sec.runs[r + 1];
                if super::section::run_y_top(below) == y_bot {
                    let bpid = super::section::run_pid(below);
                    if bpid < sec.palette_ids.len() {
                        let bm = meta_src.meta(sec.palette_ids[bpid]);
                        if bm.is_opaque || (meta.is_water && bm.is_water) {
                            bot_exposed = false;
                        }
                    }
                }
            }
            if bot_exposed {
                let rgb = shade(
                    resolve_tint(em.tint, &meta, FACE_DOWN, vx, y_bot, vz, temp, rain),
                    DIR_SHADE[FACE_DOWN],
                    0x60,
                );
                emit_quad_down(
                    em,
                    x0,
                    y_bot as f32,
                    z0,
                    x1,
                    z1,
                    rgb,
                    &meta.face_rect[FACE_DOWN],
                    step as f32,
                );
            }
        }

        // Sides: neighbour interval subtraction, one quad per exposed span.
        let span = SideSpanCtx {
            y_bot,
            y_top_f,
            y_top_i: y_top,
            x0,
            x1,
            z0,
            z1,
            step,
            vx,
            vz,
            temp,
            rain,
            light,
        };
        for (ncol, face) in [
            (n_col, FACE_NORTH),
            (s_col, FACE_SOUTH),
            (w_col, FACE_WEST),
            (e_col, FACE_EAST),
        ] {
            emit_exposed_side_spans(em, sec, meta_src, ncol, face, &meta, &span);
        }
    }
}

struct SideSpanCtx {
    y_bot: i32,
    y_top_f: f32,
    y_top_i: i32,
    x0: f32,
    x1: f32,
    z0: f32,
    z1: f32,
    step: i32,
    vx: i32,
    vz: i32,
    temp: u8,
    rain: u8,
    light: u8,
}

#[allow(clippy::too_many_arguments)]
fn emit_exposed_side_spans(
    em: &mut Emitter,
    sec: &Section,
    meta_src: &dyn LodMetaSource,
    neigh_col: Option<usize>,
    face: usize,
    meta: &BlockLodMeta,
    ctx: &SideSpanCtx,
) {
    let Some(ncol) = neigh_col else {
        // Section edge: only the top cap, so neighbouring sections do not draw
        // deep underground curtains against each other.
        let span_bot = ctx.y_bot.max(ctx.y_top_i - ctx.step);
        emit_side_quad(em, face, meta, span_bot, ctx.y_top_f, ctx, ctx.vx, ctx.vz);
        return;
    };
    if !sec.captured[ncol] {
        return;
    }

    let (n_start, n_end) = sec.run_range(ncol);
    let mut iv_count = 1usize;
    em.iv_bot[0] = ctx.y_bot;
    em.iv_top[0] = ctx.y_top_i;

    for nr in n_start..n_end {
        if iv_count == 0 {
            break;
        }
        let nrun = sec.runs[nr];
        let n_bot = super::section::run_y_bot(nrun);
        let n_top = super::section::run_y_top(nrun);
        if n_top <= ctx.y_bot || n_bot >= ctx.y_top_i {
            continue;
        }
        let npid = super::section::run_pid(nrun);
        if npid >= sec.palette_ids.len() {
            continue;
        }
        let nm = meta_src.meta(sec.palette_ids[npid]);
        if !(nm.is_opaque || (meta.is_water && nm.is_water)) {
            continue;
        }

        // Subtract [n_bot, n_top) from the live intervals.
        let mut next = 0usize;
        for i in 0..iv_count {
            let (a, b) = (em.iv_bot[i], em.iv_top[i]);
            if n_top <= a || n_bot >= b {
                em.iv_bot[next] = a;
                em.iv_top[next] = b;
                next += 1;
            } else {
                if n_top < b && next < em.iv_bot.len() - 1 {
                    em.iv_bot[next] = n_top;
                    em.iv_top[next] = b;
                    next += 1;
                }
                if a < n_bot && next < em.iv_bot.len() - 1 {
                    em.iv_bot[next] = a;
                    em.iv_top[next] = n_bot;
                    next += 1;
                }
            }
        }
        iv_count = next;
    }

    for i in 0..iv_count {
        let (sb, st) = (em.iv_bot[i], em.iv_top[i]);
        if st <= sb {
            continue;
        }
        let st_f = if st == ctx.y_top_i {
            ctx.y_top_f
        } else {
            st as f32
        };
        emit_side_quad(em, face, meta, sb, st_f, ctx, ctx.vx, ctx.vz);
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_side_quad(
    em: &mut Emitter,
    face: usize,
    meta: &BlockLodMeta,
    y_bot: i32,
    y_top_f: f32,
    ctx: &SideSpanCtx,
    vx: i32,
    vz: i32,
) {
    let yb = y_bot as f32;
    let tint = resolve_tint(em.tint, meta, face, vx, y_top_f as i32, vz, ctx.temp, ctx.rain);
    let rgb = shade(tint, DIR_SHADE[face], ctx.light);
    let rect = &meta.face_rect[face];
    let v_span = (y_top_f - yb).max(1.0);
    let (x0, x1, z0, z1) = (ctx.x0, ctx.x1, ctx.z0, ctx.z1);
    let step = ctx.step as f32;

    match face {
        FACE_NORTH => {
            put(em, x0, yb, z0, rgb, 0.0, v_span, rect);
            put(em, x0, y_top_f, z0, rgb, 0.0, 0.0, rect);
            put(em, x1, y_top_f, z0, rgb, step, 0.0, rect);
            put(em, x0, yb, z0, rgb, 0.0, v_span, rect);
            put(em, x1, y_top_f, z0, rgb, step, 0.0, rect);
            put(em, x1, yb, z0, rgb, step, v_span, rect);
        }
        FACE_SOUTH => {
            put(em, x0, yb, z1, rgb, 0.0, v_span, rect);
            put(em, x1, yb, z1, rgb, step, v_span, rect);
            put(em, x1, y_top_f, z1, rgb, step, 0.0, rect);
            put(em, x0, yb, z1, rgb, 0.0, v_span, rect);
            put(em, x1, y_top_f, z1, rgb, step, 0.0, rect);
            put(em, x0, y_top_f, z1, rgb, 0.0, 0.0, rect);
        }
        FACE_WEST => {
            put(em, x0, yb, z0, rgb, 0.0, v_span, rect);
            put(em, x0, yb, z1, rgb, step, v_span, rect);
            put(em, x0, y_top_f, z1, rgb, step, 0.0, rect);
            put(em, x0, yb, z0, rgb, 0.0, v_span, rect);
            put(em, x0, y_top_f, z1, rgb, step, 0.0, rect);
            put(em, x0, y_top_f, z0, rgb, 0.0, 0.0, rect);
        }
        _ => {
            put(em, x1, yb, z0, rgb, 0.0, v_span, rect);
            put(em, x1, y_top_f, z0, rgb, 0.0, 0.0, rect);
            put(em, x1, y_top_f, z1, rgb, step, 0.0, rect);
            put(em, x1, yb, z0, rgb, 0.0, v_span, rect);
            put(em, x1, y_top_f, z1, rgb, step, 0.0, rect);
            put(em, x1, yb, z1, rgb, step, v_span, rect);
        }
    }
}

fn emit_quad_up(
    em: &mut Emitter,
    x0: f32,
    y: f32,
    z0: f32,
    x1: f32,
    z1: f32,
    rgb: u32,
    rect: &[f32; 4],
    step: f32,
) {
    put(em, x0, y, z0, rgb, 0.0, 0.0, rect);
    put(em, x0, y, z1, rgb, 0.0, step, rect);
    put(em, x1, y, z1, rgb, step, step, rect);
    put(em, x0, y, z0, rgb, 0.0, 0.0, rect);
    put(em, x1, y, z1, rgb, step, step, rect);
    put(em, x1, y, z0, rgb, step, 0.0, rect);
}

fn emit_quad_down(
    em: &mut Emitter,
    x0: f32,
    y: f32,
    z0: f32,
    x1: f32,
    z1: f32,
    rgb: u32,
    rect: &[f32; 4],
    step: f32,
) {
    put(em, x0, y, z0, rgb, 0.0, 0.0, rect);
    put(em, x1, y, z0, rgb, step, 0.0, rect);
    put(em, x1, y, z1, rgb, step, step, rect);
    put(em, x0, y, z0, rgb, 0.0, 0.0, rect);
    put(em, x1, y, z1, rgb, step, step, rect);
    put(em, x0, y, z1, rgb, 0.0, step, rect);
}

/// Applies the per-face tint rule (0 plain, 1 climate, 2 seasonal lerp, 3 water).
fn resolve_tint(
    tint: &dyn TintSampler,
    meta: &BlockLodMeta,
    face: usize,
    vx: i32,
    y: i32,
    vz: i32,
    temp: u8,
    rain: u8,
) -> u32 {
    match meta.face_tint_mode[face] {
        0 => 0x00FF_FFFF,
        3 => {
            let t = tint.water_tint(vx, y, vz, temp, rain);
            lerp_rgb(0x36_67_EE, multiply_rgb(0xD8_EE_FF, t), 0.25)
        }
        2 => {
            let t = tint.climate_tint(vx, y, vz, temp, rain);
            lerp_rgb(0xDC_DC_DC, t, 0.72)
        }
        _ => tint.climate_tint(vx, y, vz, temp, rain),
    }
}

/// `sky` is the 0..15 sky level in the high nibble; the low nibble is block light.
fn shade(rgb: u32, dir_shade: f32, light: u8) -> u32 {
    let sky = ((light >> 4) & 0xF) as f32;
    let mul = dir_shade * (0.25 + 0.75 * (sky / 15.0));
    let r = (((rgb >> 16) & 0xFF) as f32 * mul).min(255.0).round() as u32;
    let g = (((rgb >> 8) & 0xFF) as f32 * mul).min(255.0).round() as u32;
    let b = ((rgb & 0xFF) as f32 * mul).min(255.0).round() as u32;
    (r << 16) | (g << 8) | b
}

pub fn multiply_rgb(a: u32, b: u32) -> u32 {
    let m = |x: u32, y: u32| (((x & 0xFF) * (y & 0xFF)) / 255) & 0xFF;
    (m(a >> 16, b >> 16) << 16) | (m(a >> 8, b >> 8) << 8) | m(a, b)
}

pub fn lerp_rgb(a: u32, b: u32, t: f32) -> u32 {
    let l = |x: u32, y: u32| {
        let v = (x & 0xFF) as f32 + ((y & 0xFF) as f32 - (x & 0xFF) as f32) * t;
        (v.clamp(0.0, 255.0).round() as u32) << 0
    };
    (l(a >> 16, b >> 16) << 16) | (l(a >> 8, b >> 8) << 8) | l(a, b)
}

#[allow(clippy::too_many_arguments)]
fn put(
    em: &mut Emitter,
    x: f32,
    y: f32,
    z: f32,
    rgb: u32,
    u: f32,
    v: f32,
    rect: &[f32; 4],
) {
    em.out.extend_from_slice(&x.to_le_bytes());
    em.out.extend_from_slice(&y.to_le_bytes());
    em.out.extend_from_slice(&z.to_le_bytes());
    em.out.push(((rgb >> 16) & 0xFF) as u8);
    em.out.push(((rgb >> 8) & 0xFF) as u8);
    em.out.push((rgb & 0xFF) as u8);
    em.out.push(255);
    em.out.extend_from_slice(&u.to_le_bytes());
    em.out.extend_from_slice(&v.to_le_bytes());
    em.out.extend_from_slice(&rect[0].to_le_bytes());
    em.out.extend_from_slice(&rect[1].to_le_bytes());
    em.out.extend_from_slice(&rect[2].to_le_bytes());
    em.out.extend_from_slice(&rect[3].to_le_bytes());
    debug_assert_eq!(em.out.len() % VERTEX_STRIDE, 0);
}
