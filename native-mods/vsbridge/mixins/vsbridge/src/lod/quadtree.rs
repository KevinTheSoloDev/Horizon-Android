//! Level selection: which sections to request, and which to draw.
//!
//! Port of the selection half of `VsLodSectionManager.java`. Two walks, both
//! rooted at the coarsest level so a hole never opens while finer levels are
//! still streaming:
//!
//! * [`request_plan`] lists the sections the client still needs, nearest first.
//! * [`select_draw`] picks, per frame, the finest level already resident and
//!   falls back to the parent when a child is missing.
//!
//! The rule that makes the fallback cheap is that a section is only replaced by
//! its four children when **all four** are resident.

use super::section::{pack_key, MAX_LEVEL, SECTION_SPAN};

/// Sections the client asks for at once. More than this in flight makes the
/// server's rate cap the bottleneck instead of the network.
pub const MAX_IN_FLIGHT: usize = 16;

/// Distance (blocks) at which `level` stops being used, given the LOD radius.
///
/// Level 0 exists up to `detail` columns; the coarse levels are pushed out as
/// fractions of the LOD radius so the last ring is always Level 4.
pub fn tier_max_dist_blocks(level: u8, lod_max_blocks: f32, detail_rad_cols: i32) -> f32 {
    let detail_blocks = (detail_rad_cols * 32).max(192) as f32;
    match level {
        0 => detail_blocks,
        1 => (detail_blocks + 192.0).max(lod_max_blocks * 0.25),
        2 => (detail_blocks + 448.0).max(lod_max_blocks * 0.50),
        3 => (detail_blocks + 960.0).max(lod_max_blocks * 0.75),
        _ => lod_max_blocks + 512.0,
    }
}

/// Section centre distance minus half its span: 0 inside the section.
fn ring_distance(level: u8, sx: i32, sz: i32, px: f64, pz: f64) -> f64 {
    let span = (SECTION_SPAN << level) as f64;
    let cx = (sx as f64 + 0.5) * span;
    let cz = (sz as f64 + 0.5) * span;
    (cx - px).abs().max((cz - pz).abs()) - span * 0.5
}

fn dist_sq(level: u8, sx: i32, sz: i32, px: f64, pz: f64) -> f64 {
    let span = (SECTION_SPAN << level) as f64;
    let cx = (sx as f64 + 0.5) * span;
    let cz = (sz as f64 + 0.5) * span;
    (cx - px) * (cx - px) + (cz - pz) * (cz - pz)
}

/// Coarsest sections covering the LOD radius around `(px, pz)`, in VS blocks.
pub fn root_range(lod_max_blocks: f32) -> (i32, i32, i32, i32) {
    let span = SECTION_SPAN << MAX_LEVEL; // 1024
    let r = ((lod_max_blocks + span as f32) / span as f32).ceil() as i32;
    (r, span, 0, 0)
}

/// Sections the client should ask the server for: everything in range that
/// `available` says is not resident, nearest first, capped at `max` entries.
///
/// `available` must return `true` for sections already loaded **or** in flight,
/// otherwise the same key is requested every pump.
pub fn request_plan(
    px: f64,
    pz: f64,
    lod_max_blocks: f32,
    detail_rad_cols: i32,
    available: &dyn Fn(u64) -> bool,
    max: usize,
) -> Vec<u64> {
    let span4 = (SECTION_SPAN << MAX_LEVEL) as f64;
    let r4 = ((lod_max_blocks as f64 + span4) / span4).ceil() as i32;
    let pcx4 = (px / span4).floor() as i32;
    let pcz4 = (pz / span4).floor() as i32;

    let mut want: Vec<(u64, f64)> = Vec::with_capacity(64);
    let mut push = |level: u8, sx: i32, sz: i32| {
        let key = pack_key(level, sx, sz);
        if available(key) {
            return;
        }
        if want.iter().any(|(k, _)| *k == key) {
            return;
        }
        want.push((key, dist_sq(level, sx, sz, px, pz)));
    };

    collect_needed(
        MAX_LEVEL as i32,
        pcx4 - r4,
        pcz4 - r4,
        2 * r4,
        px,
        pz,
        lod_max_blocks,
        detail_rad_cols,
        &mut push,
    );

    want.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    want.truncate(max);
    want.into_iter().map(|(k, _)| k).collect()
}

#[allow(clippy::too_many_arguments)]
fn collect_needed(
    level: i32,
    x0: i32,
    z0: i32,
    side: i32,
    px: f64,
    pz: f64,
    lod_max: f32,
    detail: i32,
    push: &mut dyn FnMut(u8, i32, i32),
) {
    // Iterative over the coarse ring, recursive into children: same order as
    // the Java walk (row-major from the coarse corner), so request order is
    // identical and the tests can assert on it.
    for dz in 0..side {
        for dx in 0..side {
            descend(level, x0 + dx, z0 + dz, px, pz, lod_max, detail, push);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn descend(
    level: i32,
    sx: i32,
    sz: i32,
    px: f64,
    pz: f64,
    lod_max: f32,
    detail: i32,
    push: &mut dyn FnMut(u8, i32, i32),
) {
    let lvl = level as u8;
    let d = ring_distance(lvl, sx, sz, px, pz);
    if d > lod_max as f64 + 256.0 {
        return;
    }
    push(lvl, sx, sz);
    if level > 0 && d <= tier_max_dist_blocks(lvl - 1, lod_max, detail) as f64 {
        for qz in 0..2 {
            for qx in 0..2 {
                descend(level - 1, sx * 2 + qx, sz * 2 + qz, px, pz, lod_max, detail, push);
            }
        }
    }
}

/// Sections to draw this frame, finest first, nearest first.
///
/// `resident` answers "is this section meshed and ready to draw". A parent is
/// emitted only when at least one of its four children is not resident.
pub fn select_draw(
    px: f64,
    pz: f64,
    lod_max_blocks: f32,
    detail_rad_cols: i32,
    resident: &dyn Fn(u64) -> bool,
) -> Vec<u64> {
    let span4 = (SECTION_SPAN << MAX_LEVEL) as f64;
    let r4 = ((lod_max_blocks as f64 + span4) / span4).ceil() as i32;
    let pcx4 = (px / span4).floor() as i32;
    let pcz4 = (pz / span4).floor() as i32;

    let mut out: Vec<u64> = Vec::with_capacity(128);
    for dz in -r4..=r4 {
        for dx in -r4..=r4 {
            select_recursive(
                MAX_LEVEL,
                pcx4 + dx,
                pcz4 + dz,
                px,
                pz,
                lod_max_blocks,
                detail_rad_cols,
                resident,
                &mut out,
            );
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn select_recursive(
    level: u8,
    sx: i32,
    sz: i32,
    px: f64,
    pz: f64,
    lod_max: f32,
    detail: i32,
    resident: &dyn Fn(u64) -> bool,
    out: &mut Vec<u64>,
) -> bool {
    let d = ring_distance(level, sx, sz, px, pz);
    if d > lod_max as f64 + 256.0 {
        return true;
    }

    if level > 0 && d <= tier_max_dist_blocks(level - 1, lod_max, detail) as f64 {
        let before = out.len();
        let mut all_children = true;
        for qz in 0..2 {
            for qx in 0..2 {
                if !select_recursive(
                    level - 1,
                    sx * 2 + qx,
                    sz * 2 + qz,
                    px,
                    pz,
                    lod_max,
                    detail,
                    resident,
                    out,
                ) {
                    all_children = false;
                }
            }
        }
        if all_children {
            return true;
        }
        out.truncate(before);
    }

    let key = pack_key(level, sx, sz);
    if resident(key) {
        out.push(key);
        true
    } else {
        false
    }
}
