//! The `GodotBridge` (Vintage Story 1.22.7 server) wire protocol, version 14.
//!
//! Framing is one length-prefixed message:
//!
//! ```text
//! u32 le  len          (1 + body length)
//! u8      opcode
//! u8[len - 1] body
//! ```
//!
//! The Rust client speaks this directly over TCP. The Java thin client needed
//! Forge's `SimpleChannel` (`VsNativeTransport`) or a raw socket; here there is
//! no host to route around, so `std::net` is the whole story.

use std::io::{self, Read};

/// Version this client speaks. The server refuses anything newer.
pub const PROTOCOL: i32 = 14;

/// Largest frame the server will send (it clamps the same way).
pub const MAX_FRAME: usize = 64 * 1024 * 1024;

pub mod op {
    // client -> server
    pub const HELLO: u8 = 0x01;
    pub const REQ_COLUMN: u8 = 0x02;
    pub const POS: u8 = 0x03;
    pub const PREGEN_CTRL: u8 = 0x04;
    pub const REQ_CATALOG: u8 = 0x06;
    pub const SET_BLOCKS: u8 = 0x07;
    pub const REQ_CLIMATE_AT: u8 = 0x08;
    pub const ENTITY_STATE: u8 = 0x0A;
    pub const GS_INTERACT: u8 = 0x0B;
    pub const GS_BREAK: u8 = 0x0C;
    pub const GS_SYNC: u8 = 0x0E;
    pub const REQ_BATCH: u8 = 0x0F;
    pub const BE_SYNC: u8 = 0x10;
    pub const REQ_LOD_SECTIONS: u8 = 0x11;
    pub const LOD_GEN_CTRL: u8 = 0x12;

    // server -> client
    pub const WORLD_INFO: u8 = 0x81;
    pub const COLUMN: u8 = 0x82;
    pub const ERROR: u8 = 0x83;
    pub const BLOCK_INFO: u8 = 0x84;
    pub const CLIMATE: u8 = 0x85;
    pub const PREGEN_STATUS: u8 = 0x86;
    pub const CATALOG: u8 = 0x87;
    pub const EDIT_ACK: u8 = 0x88;
    pub const COLUMN_ENTITIES: u8 = 0x89;
    pub const WORLD_STATE: u8 = 0x8A;
    pub const REGION_MAPS: u8 = 0x8B;
    pub const CLIMATE_AT: u8 = 0x8C;
    pub const COLUMN_LIGHT: u8 = 0x8D;
    pub const ENTITY_STATE_ACK: u8 = 0x8E;
    pub const GS_RESULT: u8 = 0x8F;
    pub const GS_PUSH: u8 = 0x90;
    pub const GS_STATE: u8 = 0x91;
    pub const COLUMN_BUNDLE: u8 = 0x92;
    pub const BE_SYNC_ACK: u8 = 0x93;
    pub const LOD_MANIFEST: u8 = 0x94;
    pub const LOD_SECTION: u8 = 0x95;
}

/// One frame: `kind` is the opcode, `body` the payload after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub kind: u8,
    pub body: Vec<u8>,
}

impl Frame {
    pub fn new(kind: u8, body: Vec<u8>) -> Frame {
        Frame { kind, body }
    }

    /// `u32 le len | u8 kind | body`.
    pub fn encode(&self) -> Vec<u8> {
        let inner = 1 + self.body.len();
        let mut out = Vec::with_capacity(4 + inner);
        out.extend_from_slice(&(inner as u32).to_le_bytes());
        out.push(self.kind);
        out.extend_from_slice(&self.body);
        out
    }

    /// Splits a whole frame payload (`kind` byte first) as it sits on the wire.
    pub fn split(payload: &[u8]) -> Option<Frame> {
        if payload.is_empty() {
            return None;
        }
        Some(Frame {
            kind: payload[0],
            body: payload[1..].to_vec(),
        })
    }
}

/// Reads and checks one length-prefixed frame.
pub fn read_frame<R: Read>(r: &mut R) -> io::Result<Frame> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let n = u32::from_le_bytes(len) as usize;
    if n == 0 || n > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid frame length {n}"),
        ));
    }
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf)?;
    Frame::split(&buf)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "empty frame"))
}

// ---------------------------------------------------------------------------
// Outbound messages
// ---------------------------------------------------------------------------

/// `0x01 HELLO`: `i32 protocol | u64 uuid_msb | u64 uuid_lsb | u16 name_len | name`.
pub fn hello(protocol: i32, uuid: u128, name: &str) -> Frame {
    let mut b = Vec::with_capacity(4 + 16 + 2 + name.len());
    b.extend_from_slice(&protocol.to_le_bytes());
    b.extend_from_slice(&((uuid >> 64) as u64).to_le_bytes());
    b.extend_from_slice(&(uuid as u64).to_le_bytes());
    b.extend_from_slice(&(name.len() as u16).to_le_bytes());
    b.extend_from_slice(name.as_bytes());
    Frame::new(op::HELLO, b)
}

/// `0x02 REQ_COLUMN`: `i32 cx | i32 cz` in VS columns (32x32 blocks).
pub fn req_column(cx: i32, cz: i32) -> Frame {
    let mut b = Vec::with_capacity(8);
    b.extend_from_slice(&cx.to_le_bytes());
    b.extend_from_slice(&cz.to_le_bytes());
    Frame::new(op::REQ_COLUMN, b)
}

/// `0x11 REQ_LOD_SECTIONS`: `u16 count | i64 key *`. The server caps the count,
/// so requests are chunked here rather than by the caller.
pub fn req_lod_sections(keys: &[u64]) -> Vec<Frame> {
    const PER_FRAME: usize = 64;
    keys.chunks(PER_FRAME)
        .map(|chunk| {
            let mut b = Vec::with_capacity(2 + chunk.len() * 8);
            b.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
            for k in chunk {
                b.extend_from_slice(&k.to_le_bytes());
            }
            Frame::new(op::REQ_LOD_SECTIONS, b)
        })
        .collect()
}

/// `0x12 LOD_GEN_CTRL`: `u8 mode (0 stop, 2 generate) | i32 radius | i32 vx | i32 vz`.
pub fn lod_gen_ctrl(mode: u8, radius_blocks: i32, vx: i32, vz: i32) -> Frame {
    let mut b = Vec::with_capacity(13);
    b.push(mode);
    b.extend_from_slice(&radius_blocks.to_le_bytes());
    b.extend_from_slice(&vx.to_le_bytes());
    b.extend_from_slice(&vz.to_le_bytes());
    Frame::new(op::LOD_GEN_CTRL, b)
}

/// `0x06 REQ_CATALOG`: no body.
pub fn req_catalog() -> Frame {
    Frame::new(op::REQ_CATALOG, Vec::new())
}

// ---------------------------------------------------------------------------
// Inbound messages
// ---------------------------------------------------------------------------

/// `0x81 WORLD_INFO`. Trailing fields are optional: older servers stopped after
/// the block table, so every read past that point is length-guarded.
#[derive(Clone, Debug, Default)]
pub struct WorldInfo {
    pub protocol: i32,
    pub seed: i32,
    /// Map size in columns (`mx`, `my`, `mz`).
    pub map_x: i32,
    pub map_y: i32,
    pub map_z: i32,
    /// Spawn in VS blocks.
    pub spawn_x: i32,
    pub spawn_y: i32,
    pub spawn_z: i32,
    pub version: String,
    /// `(block id, block code)` for every block the server knows.
    pub blocks: Vec<(i32, String)>,
    pub sea_level: i32,
    pub season: f32,
    pub savegame_id: String,
}

impl WorldInfo {
    pub fn parse(body: &[u8]) -> Option<WorldInfo> {
        let mut c = Cursor::new(body);
        let mut w = WorldInfo {
            protocol: c.i32()?,
            seed: c.i32()?,
            map_x: c.i32()?,
            map_y: c.i32()?,
            map_z: c.i32()?,
            spawn_x: c.i32()?,
            spawn_y: c.i32()?,
            spawn_z: c.i32()?,
            version: c.string()?,
            ..Default::default()
        };
        let n = c.i32()?;
        if n < 0 || n > 1_000_000 {
            return None;
        }
        w.blocks.reserve(n as usize);
        for _ in 0..n {
            let id = c.i32()?;
            let code = c.string()?;
            w.blocks.push((id, code));
        }
        w.sea_level = c.i32().unwrap_or(110);
        w.season = c.f32().unwrap_or(0.35);
        let _world_gen_version = c.i32();
        w.savegame_id = c.string().unwrap_or_default();
        Some(w)
    }
}

/// `0x94 LOD_MANIFEST`: `u8 flags (bit0 full reset, bit1 last) | i32 count |
/// [i64 key, i64 revision] *`. A manifest may arrive as several frames; `last`
/// marks the end of the burst.
#[derive(Clone, Debug, Default)]
pub struct LodManifest {
    pub full_reset: bool,
    pub last: bool,
    pub keys: Vec<u64>,
    pub revisions: Vec<i64>,
}

impl LodManifest {
    pub fn parse(body: &[u8]) -> Option<LodManifest> {
        let mut c = Cursor::new(body);
        let flags = c.u8()?;
        let count = c.i32()?;
        if count < 0 || count > 1_000_000 {
            return None;
        }
        let mut m = LodManifest {
            full_reset: flags & 1 != 0,
            last: flags & 2 != 0,
            keys: Vec::with_capacity(count as usize),
            revisions: Vec::with_capacity(count as usize),
        };
        for _ in 0..count {
            m.keys.push(c.u64()?);
            m.revisions.push(c.i64()?);
        }
        Some(m)
    }
}

/// `0x95 LOD_SECTION`: `i64 key | i64 revision | u8 retryable | i32 len | blob`.
#[derive(Clone, Debug)]
pub struct LodSectionMsg<'a> {
    pub key: u64,
    pub revision: i64,
    pub retryable: bool,
    pub blob: &'a [u8],
}

impl<'a> LodSectionMsg<'a> {
    pub fn parse(body: &'a [u8]) -> Option<LodSectionMsg<'a>> {
        let mut c = Cursor::new(body);
        let key = c.u64()?;
        let revision = c.i64()?;
        let retryable = c.u8()? & 1 != 0;
        let len = c.i32()?;
        if len < 0 {
            return None;
        }
        let blob = c.bytes(len as usize)?;
        Some(LodSectionMsg {
            key,
            revision,
            retryable,
            blob,
        })
    }
}

/// `0x83 ERROR`: `u16 len | utf8 message`.
pub fn parse_error(body: &[u8]) -> Option<String> {
    Cursor::new(body).string()
}

/// Little-endian reader shared by the inbound parsers.
pub struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    pub fn new(buf: &'a [u8]) -> Cursor<'a> {
        Cursor { buf, pos: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    /// Everything not yet consumed.
    pub fn remaining_bytes(&self) -> &'a [u8] {
        &self.buf[self.pos..]
    }

    pub fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        if end > self.buf.len() {
            return None;
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Some(s)
    }

    pub fn u8(&mut self) -> Option<u8> {
        Some(self.bytes(1)?[0])
    }

    pub fn u16(&mut self) -> Option<u16> {
        let b = self.bytes(2)?;
        Some(u16::from_le_bytes([b[0], b[1]]))
    }

    pub fn i32(&mut self) -> Option<i32> {
        let b = self.bytes(4)?;
        Some(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn f32(&mut self) -> Option<f32> {
        let b = self.bytes(4)?;
        Some(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn i64(&mut self) -> Option<i64> {
        let b = self.bytes(8)?;
        Some(i64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    pub fn u64(&mut self) -> Option<u64> {
        Some(self.i64()? as u64)
    }

    /// `u16 len | utf8`.
    pub fn string(&mut self) -> Option<String> {
        let n = self.u16()? as usize;
        let b = self.bytes(n)?;
        String::from_utf8(b.to_vec()).ok()
    }
}
