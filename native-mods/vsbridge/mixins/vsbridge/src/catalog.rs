//! The Vintage Story block catalogue, as the thin client needs it.
//!
//! `data/vs_catalog.json.gz` is the same dump the Java jar
//! shipped (14,091 blocks, 4,469 items), produced from a VS 1.22.7 install.
//! Only the fields the LOD mesher and the block presentation layer read are
//! modelled; the rest of the dump stays available through [`BlockEntry::raw`].


use crate::lod::{BlockLodMeta, LodMetaSource};
use flate2::read::GzDecoder;
use serde::Deserialize;
use std::collections::HashMap;
use std::io::Read;

/// One block's catalogue record. Field names follow the dump.
#[derive(Clone, Debug, Deserialize)]
pub struct BlockEntry {
    pub id: i32,
    pub code: String,
    #[serde(default)]
    pub draw: i32,
    #[serde(default)]
    pub pass: i32,
    #[serde(default)]
    pub matter: i32,
    /// Per-face opaque mask; `63` is a fully opaque cube.
    #[serde(default)]
    pub opaque: i32,
    #[serde(default)]
    pub ss: i32,
    #[serde(default)]
    pub la: i32,
    #[serde(default)]
    pub shape: String,
    /// Climate colour map index: 0 means "no climate tint".
    ///
    /// The index refers to the server's colormap registry order, so the map a
    /// block actually uses is only known from the server's `0x84 BLOCK_INFO`
    /// (the Java build resolved it through `VsColormaps`). Until that list is
    /// wired into [`Catalog`], a non-zero index means "climate-tinted of some
    /// kind", which is all the far field needs: the tint changes, not the shape.
    #[serde(default)]
    pub col: i32,
    #[serde(default)]
    pub mat: String,
    #[serde(default, rename = "cls")]
    pub class: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ItemEntry {
    pub id: i32,
    pub code: String,
}

#[derive(Debug, Deserialize)]
struct CatalogFile {
    blocks: Vec<BlockEntry>,
    items: Vec<ItemEntry>,
}

/// The parsed catalogue.
pub struct Catalog {
    pub blocks: Vec<BlockEntry>,
    pub items: Vec<ItemEntry>,
    by_code: HashMap<String, i32>,
    max_id: i32,
}

impl Catalog {
    /// Parses the gzipped dump.
    pub fn load_gz(bytes: &[u8]) -> Result<Catalog, String> {
        let mut json = Vec::with_capacity(bytes.len() * 8);
        GzDecoder::new(bytes)
            .read_to_end(&mut json)
            .map_err(|e| format!("catalog gzip: {e}"))?;
        Catalog::load_json(&json)
    }

    pub fn load_json(json: &[u8]) -> Result<Catalog, String> {
        let file: CatalogFile =
            serde_json::from_slice(json).map_err(|e| format!("catalog json: {e}"))?;
        let mut by_code = HashMap::with_capacity(file.blocks.len());
        let mut max_id = 0;
        for b in &file.blocks {
            by_code.insert(b.code.clone(), b.id);
            max_id = max_id.max(b.id);
        }
        Ok(Catalog {
            blocks: file.blocks,
            items: file.items,
            by_code,
            max_id,
        })
    }

    pub fn id_of(&self, code: &str) -> Option<i32> {
        self.by_code.get(code).copied()
    }

    pub fn block(&self, id: i32) -> Option<&BlockEntry> {
        if id < 0 {
            return None;
        }
        // The dump is sorted by id and starts at 0, so indexing is exact.
        self.blocks.get(id as usize).filter(|b| b.id == id)
    }

    pub fn max_block_id(&self) -> i32 {
        self.max_id
    }
}

impl BlockEntry {
    /// Vintage Horizons `LodBlockPolicy::FlagsFor`: water, thin plants, and
    /// blocks that must never appear in the far field.
    pub fn is_water(&self) -> bool {
        self.mat == "water"
    }

    pub fn is_lava(&self) -> bool {
        self.mat == "lava"
    }

    /// Nothing to draw: air, fire, and the invisible shapes. Their runs stay in
    /// the section so Y order is preserved, but the mesher skips them.
    pub fn is_skipped(&self) -> bool {
        self.id == 0 || self.draw == 9 || self.mat == "fire" || self.shape.contains("invisible")
    }

    /// A face of this block hides the neighbour's face. `opaque` is a per-face
    /// mask, so anything with any face opaque counts (matches the Java build,
    /// which keyed off the full-cube box rather than the mask tail).
    pub fn is_opaque(&self) -> bool {
        self.opaque & 0x3F != 0
    }

    /// Per-face tint rule, same numbering as the mesher: 0 plain, 1 climate,
    /// 2 seasonal lerp, 3 water.
    pub fn tint_mode(&self) -> u8 {
        if self.is_water() {
            3
        } else if self.col != 0 {
            1
        } else {
            0
        }
    }
}

/// A dense `block id -> BlockLodMeta` table, built once at start-up.
///
/// `atlas` supplies the face rectangle the mesher writes into each vertex;
/// the renderer passes the same function it used to build its texture array,
/// so the far field and the near blocks agree on UVs.
pub struct MetaTable {
    metas: Vec<BlockLodMeta>,
}

impl MetaTable {
    pub fn build(
        cat: &Catalog,
        atlas: &dyn Fn(&BlockEntry, usize) -> [f32; 4],
    ) -> MetaTable {
        let mut metas = vec![BlockLodMeta::SKIP; (cat.max_block_id() + 1) as usize];
        for b in &cat.blocks {
            if b.id < 0 {
                continue;
            }
            let meta = if b.is_skipped() {
                BlockLodMeta::SKIP
            } else {
                let mut face_rect = [[0.0f32; 4]; 6];
                // Faces in EnumFacing order: DOWN, UP, NORTH, SOUTH, WEST, EAST.
                for (f, slot) in face_rect.iter_mut().enumerate() {
                    *slot = atlas(b, f);
                }
                let mode = b.tint_mode();
                BlockLodMeta {
                    skip: false,
                    is_water: b.is_water(),
                    is_opaque: b.is_opaque(),
                    face_tint_mode: [mode; 6],
                    face_rect,
                }
            };
            metas[b.id as usize] = meta;
        }
        MetaTable { metas }
    }

    /// A table where every solid block uses one atlas rect: enough to mesh and
    /// counts correctly before the texture array exists.
    pub fn uniform(cat: &Catalog, rect: [f32; 4]) -> MetaTable {
        MetaTable::build(cat, &|_, _| rect)
    }
}

/// The catalogue shipped in this crate: 618 KiB gzipped, 14 MiB parsed.
///
/// It lives under `src/data/`, not beside it, because Horizon's native-mods build copies only a
/// mod's `src/` into the crate it generates (`native_stage_bundles.py`, `wire_api`). `include_bytes!`
/// then keeps it in the binary, so the mod needs no runtime file access for it.
pub const CATALOG_GZ: &[u8] =
    include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/data/vs_catalog.json.gz"));

static CATALOG: std::sync::OnceLock<Catalog> = std::sync::OnceLock::new();
static META: std::sync::OnceLock<MetaTable> = std::sync::OnceLock::new();

/// The bundled catalogue, parsed once.
pub fn catalog() -> Option<&'static Catalog> {
    if CATALOG.get().is_none() {
        match Catalog::load_gz(CATALOG_GZ) {
            Ok(c) => {
                let _ = CATALOG.set(c);
            }
            Err(e) => {
                eprintln!("[vsbridge] catalogue failed to load: {e}");
                return None;
            }
        }
    }
    CATALOG.get()
}

/// The mesher's block table over the bundled catalogue.
///
/// Atlas rects are a single unit square until the renderer's texture array is built; the
/// mesher only needs them to write UVs, and the far field samples the VS atlas, so a uniform
/// rect is correct for a first pass and wrong only in the sprite each face shows.
pub fn meta_table() -> &'static MetaTable {
    META.get_or_init(|| match catalog() {
        Some(c) => MetaTable::uniform(c, [0.0, 0.0, 1.0, 1.0]),
        None => MetaTable { metas: Vec::new() },
    })
}

impl LodMetaSource for MetaTable {
    fn meta(&self, block_id: i32) -> BlockLodMeta {
        if block_id < 0 {
            return BlockLodMeta::SKIP;
        }
        self.metas
            .get(block_id as usize)
            .copied()
            .unwrap_or(BlockLodMeta::SKIP)
    }
}
