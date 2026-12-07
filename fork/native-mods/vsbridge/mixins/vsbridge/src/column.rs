//! Column payloads: `0x82 COLUMN` and `0x92 COLUMN_BUNDLE`.
//!
//! Port of the decode half of `VsServerBridge.handleFrameInner` for those two
//! opcodes. The Java build had to trim each column to Minecraft's 16-block
//! section grid (`storedY`), rebuild `Chunk` objects and re-pack water into a
//! `BitSet`; here a column is a flat `u16` volume in VS block ids plus the
//! fluid overlay, and the host decides how to present it.
//!
//! Layout of `0x82` (all little endian):
//!
//! ```text
//! i32 cx | i32 cz | u8 status | u16 size_y | u16 palette_len | u16 * palette_len
//! i32 raw_len
//! if status bit 7: i32 comp_len | zlib(comp_len)   else rest of frame is zlib
//! u16 voxels[1024 * size_y]        cell = x + 32 * z, index = size_y * cell + y
//! if status bit 7: i32 n_waterlogged | [i32 voxel_index, i16 fluid_id, u8 pad] *
//! ```
//!
//! Layout of `0x92`:
//!
//! ```text
//! i32 cx | i32 cz | u8 status | u8 flags | u16 size_y | u16 stored_y
//! u16 sun_brightness | u8 max_sun
//! if flags bit 0: i32 raw_body_len | i32 comp_body_len | zlib body
//! u16 voxels[1024 * stored_y]
//! i32 n_waterlogged | [i32 index, i16 fluid_id, ...] *
//! ```
//!
//! Status bit 0 means "this column is not available" (unloaded, or the server
//! refused it); the payload is then header-only.

use crate::protocol::Cursor;

/// Blocks per column side.
pub const COLUMN_CELLS: usize = 32 * 32;

/// One decoded column.
#[derive(Clone, Debug)]
pub struct ColumnUpdate {
    pub cx: i32,
    pub cz: i32,
    /// Height of the decoded volume.
    pub size_y: u16,
    /// `COLUMN_CELLS * size_y` block ids, `size_y * (x + 32 * z) + y`.
    pub voxels: Vec<u16>,
    /// Fluid overlay: `(voxel index, fluid block id)`. Waterlogging lives here;
    /// the Java build folded it back into the block array and a `BitSet`.
    pub fluids: Vec<(u32, u16)>,
    /// Bytes after the fluid list (climate, light, block entities), untouched.
    pub tail: Vec<u8>,
    /// The server said it has nothing here.
    pub empty: bool,
}

impl ColumnUpdate {
    fn new(cx: i32, cz: i32, size_y: u16) -> ColumnUpdate {
        ColumnUpdate {
            cx,
            cz,
            size_y,
            voxels: Vec::new(),
            fluids: Vec::new(),
            tail: Vec::new(),
            empty: false,
        }
    }

    /// Block id at an in-column coordinate.
    pub fn get(&self, x: i32, y: i32, z: i32) -> u16 {
        if x < 0 || x > 31 || z < 0 || z > 31 || y < 0 || y as u16 >= self.size_y {
            return 0;
        }
        let cell = (x as usize) + 32 * (z as usize);
        let idx = self.size_y as usize * cell + y as usize;
        *self.voxels.get(idx).unwrap_or(&0)
    }

    /// Fluid at an in-column coordinate, 0 when not waterlogged.
    pub fn fluid_at(&self, x: i32, y: i32, z: i32) -> u16 {
        if x < 0 || x > 31 || z < 0 || z > 31 || y < 0 || y as u16 >= self.size_y {
            return 0;
        }
        let cell = (x as i64) + 32 * (z as i64);
        let idx = (self.size_y as i64 * cell + y as i64) as u32;
        self.fluids
            .iter()
            .find(|(i, _)| *i == idx)
            .map(|(_, f)| *f)
            .unwrap_or(0)
    }

    /// Highest non-air block, or -1.
    pub fn surface_y(&self) -> i32 {
        let mut best = -1;
        for cell in 0..COLUMN_CELLS {
            let base = self.size_y as usize * cell;
            if base >= self.voxels.len() {
                break;
            }
            for y in (0..self.size_y as usize).rev() {
                if self.voxels[base + y] != 0 {
                    best = best.max(y as i32);
                    break;
                }
            }
        }
        best
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ColumnError {
    Truncated,
    NotZlib,
}

impl std::fmt::Display for ColumnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ColumnError::Truncated => write!(f, "column payload truncated"),
            ColumnError::NotZlib => write!(f, "column body is not zlib"),
        }
    }
}

impl std::error::Error for ColumnError {}

fn inflate(bytes: &[u8]) -> Result<Vec<u8>, ColumnError> {
    use flate2::read::ZlibDecoder;
    use std::io::Read;
    let mut out = Vec::with_capacity(bytes.len() * 8);
    ZlibDecoder::new(bytes)
        .read_to_end(&mut out)
        .map_err(|_| ColumnError::NotZlib)?;
    Ok(out)
}

/// Decodes `0x82 COLUMN`.
pub fn parse_column(body: &[u8]) -> Result<ColumnUpdate, ColumnError> {
    let mut c = Cursor::new(body);
    let cx = c.i32().ok_or(ColumnError::Truncated)?;
    let cz = c.i32().ok_or(ColumnError::Truncated)?;
    let status = c.u8().ok_or(ColumnError::Truncated)?;
    let size_y = c.u16().ok_or(ColumnError::Truncated)?;
    let palette_len = c.u16().ok_or(ColumnError::Truncated)? as usize;
    // The palette is the server's own id table; the client already has the
    // authoritative one from WORLD_INFO, so the entries are skipped.
    let _palette = c
        .bytes(palette_len * 2)
        .ok_or(ColumnError::Truncated)?;
    let raw_len = c.i32().ok_or(ColumnError::Truncated)?;

    if status & 0x01 != 0 || raw_len <= 0 || size_y == 0 {
        let mut u = ColumnUpdate::new(cx, cz, size_y.max(0));
        u.empty = true;
        return Ok(u);
    }

    let v4 = status & 0x80 != 0;
    let comp_len = if v4 {
        c.i32().ok_or(ColumnError::Truncated)?.max(0) as usize
    } else {
        c.remaining()
    };
    let comp = c.bytes(comp_len).ok_or(ColumnError::Truncated)?;

    let raw = if v4 {
        inflate(comp)?
    } else {
        // Without bit 7 the body is the frame's `raw_len` bytes, zlib or not.
        match inflate(comp) {
            Ok(v) => v,
            Err(_) if comp.len() == raw_len as usize => comp.to_vec(),
            Err(e) => return Err(e),
        }
    };

    let want = COLUMN_CELLS * size_y as usize * 2;
    if raw.len() < want {
        return Err(ColumnError::Truncated);
    }

    let mut voxels = Vec::with_capacity(COLUMN_CELLS * size_y as usize);
    for i in 0..(COLUMN_CELLS * size_y as usize) {
        voxels.push(u16::from_le_bytes([raw[i * 2], raw[i * 2 + 1]]));
    }

    let mut update = ColumnUpdate::new(cx, cz, size_y);
    update.voxels = voxels;

    // The waterlogged list follows the compressed blob in the frame itself.
    if v4 {
        if let Some(n) = c.i32() {
            for _ in 0..n.max(0) {
                let Some(idx) = c.i32() else { break };
                let Some(fluid) = c.u16() else { break };
                let _pad = c.u8();
                if idx >= 0 {
                    update.fluids.push((idx as u32, fluid));
                }
            }
        }
    }

    Ok(update)
}

/// Decodes `0x92 COLUMN_BUNDLE`.
pub fn parse_bundle(body: &[u8]) -> Result<ColumnUpdate, ColumnError> {
    let mut c = Cursor::new(body);
    let cx = c.i32().ok_or(ColumnError::Truncated)?;
    let cz = c.i32().ok_or(ColumnError::Truncated)?;
    let status = c.u8().ok_or(ColumnError::Truncated)?;
    let flags = c.u8().ok_or(ColumnError::Truncated)?;
    let _size_y = c.u16().ok_or(ColumnError::Truncated)?;
    let stored_y = c.u16().ok_or(ColumnError::Truncated)?;
    let _sun = c.u16();
    let _max_sun = c.u8();

    if status != 0 || stored_y == 0 {
        let mut u = ColumnUpdate::new(cx, cz, stored_y);
        u.empty = true;
        return Ok(u);
    }

    let body_bytes: Vec<u8> = if flags & 0x01 != 0 {
        let _raw_len = c.i32().ok_or(ColumnError::Truncated)?;
        let comp_len = c.i32().ok_or(ColumnError::Truncated)?.max(0) as usize;
        let comp = c.bytes(comp_len).ok_or(ColumnError::Truncated)?;
        inflate(comp)?
    } else {
        c.remaining_bytes().to_vec()
    };

    let want = COLUMN_CELLS * stored_y as usize * 2;
    if body_bytes.len() < want {
        return Err(ColumnError::Truncated);
    }

    let mut voxels = Vec::with_capacity(COLUMN_CELLS * stored_y as usize);
    for i in 0..(COLUMN_CELLS * stored_y as usize) {
        voxels.push(u16::from_le_bytes([body_bytes[i * 2], body_bytes[i * 2 + 1]]));
    }

    let mut update = ColumnUpdate::new(cx, cz, stored_y);
    update.voxels = voxels;
    update.tail = body_bytes[want..].to_vec();

    // The waterlogged list follows the voxels directly.
    let mut r = Cursor::new(&update.tail);
    if let Some(n) = r.i32() {
        for _ in 0..n.max(0) {
            let Some(idx) = r.i32() else { break };
            let Some(fluid) = r.u16() else { break };
            if idx >= 0 {
                update.fluids.push((idx as u32, fluid));
            }
            // A trailing byte per entry, as the server writes one.
            let _pad = r.u8();
        }
    }
    let consumed = update.tail.len() - r.remaining();
    update.tail.drain(..consumed);

    Ok(update)
}
