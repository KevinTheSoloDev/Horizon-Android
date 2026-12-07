//! Vintage Horizons 64x64 RLE vertical-run LOD section (Mip Levels 0..4).
//!
//! Wire format of one `0x95 LOD_SECTION` blob, Zlib-compressed, little endian:
//!
//! ```text
//! u8    version            (1)
//! u16   palette_count
//! [ i32 block_id, u8 flags ] * palette_count
//! u8    captured_bits[512]   (4096 bits, one per 64x64 column)
//! u8    climate[128]         (8x8 grid of (temp, rain), row-major)
//! i32   total_runs
//! u16   run_count[4096]      (top-down run count per column)
//! u64   runs[total_runs]     ( (palette_id << 28) | (y_top << 14) | y_bottom )
//! ```

use flate2::read::ZlibDecoder;
use std::io::Read;

/// Columns per section side.
pub const GRID: usize = 64;
/// Columns per section (64 * 64).
pub const COLUMNS: usize = GRID * GRID;
/// Highest mip level: a Level 4 section covers 64 << 4 = 1024 blocks.
pub const MAX_LEVEL: u8 = 4;
/// Blocks per column of a Level 0 section.
pub const SECTION_SPAN: i32 = 64;

/// Packs a section key: `level` in bits 60..63, `sx` in 30..59, `sz` in 0..29.
pub fn pack_key(level: u8, sx: i32, sz: i32) -> u64 {
    (((level as u64) & 0xF) << 60) | (((sx as u64) & 0x3FFF_FFFF) << 30) | ((sz as u64) & 0x3FFF_FFFF)
}

pub fn unpack_level(key: u64) -> u8 {
    ((key >> 60) & 0xF) as u8
}

fn sign_extend_30(v: u32) -> i32 {
    // 30-bit two's complement -> i32.
    ((v << 2) as i32) >> 2
}

pub fn unpack_sx(key: u64) -> i32 {
    sign_extend_30(((key >> 30) & 0x3FFF_FFFF) as u32)
}

pub fn unpack_sz(key: u64) -> i32 {
    sign_extend_30((key & 0x3FFF_FFFF) as u32)
}

/// Index into a section's palette.
pub fn run_pid(run: u64) -> usize {
    (run >> 28) as usize
}

/// Top of a run, exclusive.
pub fn run_y_top(run: u64) -> i32 {
    ((run >> 14) & 0x3FFF) as i32
}

/// Bottom of a run, inclusive.
pub fn run_y_bot(run: u64) -> i32 {
    (run & 0x3FFF) as i32
}

#[derive(Debug, PartialEq, Eq)]
pub enum LodError {
    NotZlib,
    BadVersion(u8),
    Truncated,
}

impl std::fmt::Display for LodError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LodError::NotZlib => write!(f, "section blob is not zlib"),
            LodError::BadVersion(v) => write!(f, "unsupported section version {v}"),
            LodError::Truncated => write!(f, "section blob truncated"),
        }
    }
}

impl std::error::Error for LodError {}

/// One decoded LOD section. Runs are a flat `Vec<u64>`, so a section is cheap
/// to keep around and cheap to mesh.
#[derive(Clone)]
pub struct Section {
    pub key: u64,
    pub level: u8,
    pub sx: i32,
    pub sz: i32,
    pub revision: i64,
    pub palette_ids: Vec<i32>,
    pub palette_flags: Vec<u8>,
    pub captured: Vec<bool>,
    pub climate: Vec<u8>,
    /// `COLUMNS + 1` offsets into `runs`.
    pub column_start: Vec<u32>,
    pub runs: Vec<u64>,
}

impl Section {
    /// Blocks per LOD column at this level (1 << level).
    pub fn block_step(&self) -> i32 {
        1 << self.level
    }

    /// Side of the section in blocks.
    pub fn span_blocks(&self) -> i32 {
        SECTION_SPAN << self.level
    }

    pub fn temp(&self, gx: usize, gz: usize) -> u8 {
        if self.climate.len() < 128 {
            return 128;
        }
        let cx = (gx >> 3).min(7);
        let cz = (gz >> 3).min(7);
        self.climate[((cz << 3) | cx) << 1]
    }

    pub fn rain(&self, gx: usize, gz: usize) -> u8 {
        if self.climate.len() < 128 {
            return 128;
        }
        let cx = (gx >> 3).min(7);
        let cz = (gz >> 3).min(7);
        self.climate[(((cz << 3) | cx) << 1) + 1]
    }

    /// Run indices of one column.
    pub fn run_range(&self, col: usize) -> (usize, usize) {
        (
            self.column_start[col] as usize,
            self.column_start[col + 1] as usize,
        )
    }

    /// Origin of the section in blocks along X.
    pub fn origin_x(&self) -> i32 {
        self.sx * self.span_blocks()
    }

    /// Origin of the section in blocks along Z.
    pub fn origin_z(&self) -> i32 {
        self.sz * self.span_blocks()
    }

    /// Decodes one Zlib wire blob for `key` at revision `rev`.
    pub fn decode(key: u64, rev: i64, zblob: &[u8]) -> Result<Section, LodError> {
        if zblob.is_empty() {
            return Err(LodError::Truncated);
        }

        let mut raw = Vec::with_capacity(16 * 1024);
        let mut dec = ZlibDecoder::new(zblob);
        dec.read_to_end(&mut raw).map_err(|_| LodError::NotZlib)?;

        let mut r = Reader::new(&raw);
        let version = r.u8()?;
        if version != 1 {
            return Err(LodError::BadVersion(version));
        }

        let pcount = r.u16()? as usize;
        if pcount > 4096 {
            return Err(LodError::Truncated);
        }
        let mut palette_ids = Vec::with_capacity(pcount);
        let mut palette_flags = Vec::with_capacity(pcount);
        for _ in 0..pcount {
            palette_ids.push(r.i32()?);
            palette_flags.push(r.u8()?);
        }

        let cap_bits = r.bytes(512)?;
        let mut captured = vec![false; COLUMNS];
        for (i, c) in captured.iter_mut().enumerate() {
            *c = cap_bits[i >> 3] & (1 << (i & 7)) != 0;
        }

        let climate = r.bytes(128)?.to_vec();
        let total_runs = r.i32()?;
        if total_runs < 0 || total_runs as usize > 64 * 1024 * 1024 {
            return Err(LodError::Truncated);
        }

        let mut column_start = vec![0u32; COLUMNS + 1];
        let mut off: u32 = 0;
        for slot in column_start.iter_mut().take(COLUMNS) {
            *slot = off;
            off = off.saturating_add(r.u16()? as u32);
        }
        column_start[COLUMNS] = off;

        let mut runs = Vec::with_capacity(total_runs as usize);
        for _ in 0..total_runs {
            runs.push(r.u64()?);
        }

        Ok(Section {
            key,
            level: unpack_level(key),
            sx: unpack_sx(key),
            sz: unpack_sz(key),
            revision: rev,
            palette_ids,
            palette_flags,
            captured,
            climate,
            column_start,
            runs,
        })
    }
}

/// Minimal little-endian cursor; every read fails closed on truncation.
struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }

    fn bytes(&mut self, n: usize) -> Result<&'a [u8], LodError> {
        let end = self.pos.checked_add(n).ok_or(LodError::Truncated)?;
        if end > self.buf.len() {
            return Err(LodError::Truncated);
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8, LodError> {
        Ok(self.bytes(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, LodError> {
        let b = self.bytes(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn i32(&mut self) -> Result<i32, LodError> {
        let b = self.bytes(4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> Result<u64, LodError> {
        let b = self.bytes(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }
}

// ---------------------------------------------------------------------------
// Disk cache. `0x95` blobs are the streaming artefact, so the client keeps a
// copy at `vsbridge/lod_sections/<savegame>/L<lvl>_<sx>_<sz>.vhlod` and only
// re-requests a section when the server manifest revision moves.
// ---------------------------------------------------------------------------

/// Header in front of a cached blob: `i64 revision`, `i32 zblob_len`.
pub const CACHE_HEADER: usize = 12;

/// File name a cached section is stored under.
pub fn cache_file_name(key: u64) -> String {
    format!(
        "L{}_{}_{}.vhlod",
        unpack_level(key),
        unpack_sx(key),
        unpack_sz(key)
    )
}

/// Wraps a wire blob in its cache header.
pub fn encode_cache_entry(rev: i64, zblob: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(CACHE_HEADER + zblob.len());
    out.extend_from_slice(&rev.to_le_bytes());
    out.extend_from_slice(&(zblob.len() as i32).to_le_bytes());
    out.extend_from_slice(zblob);
    out
}

/// Reads a cache entry back into `(revision, zblob)`.
pub fn decode_cache_entry(bytes: &[u8]) -> Option<(i64, &[u8])> {
    if bytes.len() < CACHE_HEADER {
        return None;
    }
    let rev = i64::from_le_bytes(bytes[0..8].try_into().ok()?);
    let len = i32::from_le_bytes(bytes[8..12].try_into().ok()?) as usize;
    if len == 0 || bytes.len() < CACHE_HEADER + len {
        return None;
    }
    Some((rev, &bytes[CACHE_HEADER..CACHE_HEADER + len]))
}
