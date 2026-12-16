//! Tile creation (`cache/tile.py` TileManager/TileCreator + `image/merge.py`): metatile,
//! sources, merge, split, encode, store. Sources are fetched concurrently (MapProxy fetches
//! them one after another); the merge order and arithmetic are MapProxy's.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Context, Result, anyhow, bail};
use futures::StreamExt;
use futures::stream::FuturesOrdered;
use tracing::{debug, info, warn};

use crate::cache::FileCache;
use crate::config::{Config, ImageOpts};
use crate::grid::{MetaGrid, MetaTile, TileCoord};
use crate::image::{MergeMode, Rgba, encode_png_rgba};
use crate::source::{SourceImage, WmsSource};

/// One cache in one grid (MapProxy creates one TileManager per pair).
pub struct CacheGrid {
    pub cache: String,
    pub grid: String,
    pub file: FileCache,
    pub meta: MetaGrid,
    pub sources: Vec<Arc<WmsSource>>,
    pub image: ImageOpts,
    /// Metatiles being rendered on demand in this process: requests for tiles of the same
    /// metatile wait here instead of each polling the flock in a blocking thread.
    inflight: parking_lot::Mutex<HashMap<TileCoord, Arc<tokio::sync::Mutex<()>>>>,
}

/// A request's claim on an `inflight` slot; the slot is removed by the last one out.
struct Flight<'a> {
    cg: &'a CacheGrid,
    main: TileCoord,
    slot: Arc<tokio::sync::Mutex<()>>,
}

impl<'a> Flight<'a> {
    fn join(cg: &'a CacheGrid, main: TileCoord) -> Self {
        let slot = cg.inflight.lock().entry(main).or_default().clone();
        Flight { cg, main, slot }
    }
}

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        let mut m = self.cg.inflight.lock();
        // The map's reference and ours: nobody else waits.
        if Arc::strong_count(&self.slot) == 2 {
            m.remove(&self.main);
        }
    }
}

/// A tile of a rendered metatile: coordinate, encoded image, single colour (if any).
type EncodedTile = (TileCoord, Vec<u8>, Option<[u8; 4]>);

pub struct Tile {
    pub data: Vec<u8>,
    pub mtime: Option<SystemTime>,
}

pub struct TileManager {
    pub cfg: Arc<Config>,
    caches: HashMap<(String, String), Arc<CacheGrid>>,
    /// Bounds concurrent on-demand metatile renders (`RMAPPROXY_MAX_RENDERS`, 0 = unbounded);
    /// each render fetches all of the cache's sources at once. Seeding has its own `-c`.
    renders: Option<tokio::sync::Semaphore>,
    /// Bounds tile files being written at once (`RMAPPROXY_STORE_PARALLEL`, default 32) across
    /// all metatiles of this process. A metatile's tiles are stored in parallel so it stops
    /// holding its seed slot through 16 serial NFS round trips; the cap keeps the load on the
    /// share near today's (~27 serial writers per prod seed worker, 2026-12-16), so the gain
    /// comes from fewer ops per tile, not from more pressure on Filestore.
    stores: Arc<tokio::sync::Semaphore>,
}

impl TileManager {
    pub fn new(cfg: Arc<Config>) -> Result<TileManager> {
        let max_renders = match std::env::var("RMAPPROXY_MAX_RENDERS") {
            Ok(v) => v.parse::<usize>().with_context(|| format!("RMAPPROXY_MAX_RENDERS={v}"))?,
            Err(_) => 32,
        };
        Self::with_max_renders(cfg, max_renders)
    }

    fn store_parallel() -> Result<usize> {
        match std::env::var("RMAPPROXY_STORE_PARALLEL") {
            Ok(v) => Ok(v.parse::<usize>().with_context(|| format!("RMAPPROXY_STORE_PARALLEL={v}"))?.max(1)),
            Err(_) => Ok(32),
        }
    }

    /// `new` with an explicit on-demand render limit (0 = unbounded).
    pub fn with_max_renders(cfg: Arc<Config>, max_renders: usize) -> Result<TileManager> {
        let client = reqwest::Client::builder()
            .pool_max_idle_per_host(64)
            .user_agent(concat!("rmapproxy/", env!("CARGO_PKG_VERSION")))
            .build()?;
        let mut sources: HashMap<String, Arc<WmsSource>> = HashMap::new();
        for (name, s) in &cfg.sources {
            sources.insert(name.clone(), Arc::new(WmsSource::new(s.clone(), client.clone())));
        }
        let mut caches = HashMap::new();
        for c in cfg.caches.values() {
            let srcs: Vec<Arc<WmsSource>> = match c
                .sources
                .iter()
                .map(|s| sources.get(s).cloned().ok_or_else(|| anyhow!("cache {}: source {s} is not a WMS source", c.name)))
                .collect::<Result<_>>()
            {
                Ok(s) => s,
                Err(e) => {
                    warn!("{e:#}; cache skipped");
                    continue;
                }
            };
            // compatible_image_options: the cache is transparent if any source asks for
            // `transparent: true` and none for false (or the cache sets it). Opaque caches
            // merge onto white RGB with paste — not implemented.
            let transparent = c.image.transparent.or_else(|| {
                let ts: Vec<Option<bool>> = srcs
                    .iter()
                    .map(|s| s.conf.params.iter().find(|(k, _)| k == "transparent").map(|(_, v)| v.eq_ignore_ascii_case("true")))
                    .collect();
                if ts.contains(&Some(false)) { Some(false) } else { ts.contains(&Some(true)).then_some(true) }
            });
            if transparent != Some(true) {
                warn!("cache {}: opaque caches are not supported; skipped", c.name);
                continue;
            }
            for g in &c.grids {
                let grid = cfg.grids[g].clone();
                let cg = CacheGrid {
                    cache: c.name.clone(),
                    grid: g.clone(),
                    file: FileCache::new(
                        cfg.cache_dir(&c.name, g),
                        cfg.globals.tile_lock_dir.clone(),
                        // MapProxy's TileLocker waits http.client_timeout, not tile_lock_timeout.
                        cfg.globals.client_timeout,
                        cfg.globals.link_single_color,
                    ),
                    meta: MetaGrid { grid, meta_size: c.meta_size, meta_buffer: c.meta_buffer },
                    sources: srcs.clone(),
                    image: c.image.clone(),
                    inflight: Default::default(),
                };
                caches.insert((c.name.clone(), g.clone()), Arc::new(cg));
            }
        }
        let renders = (max_renders > 0).then(|| tokio::sync::Semaphore::new(max_renders));
        let stores = Arc::new(tokio::sync::Semaphore::new(Self::store_parallel()?));
        Ok(TileManager { cfg, caches, renders, stores })
    }

    pub fn cache_grid(&self, cache: &str, grid: &str) -> Option<Arc<CacheGrid>> {
        self.caches.get(&(cache.to_string(), grid.to_string())).cloned()
    }

    /// Every cache × grid (the admin maps cache directories back to their grid).
    pub fn cache_grids(&self) -> impl Iterator<Item = &Arc<CacheGrid>> {
        self.caches.values()
    }

    /// A tile from the cache, created (with its whole metatile) if missing.
    pub async fn tile(&self, cg: &Arc<CacheGrid>, coord: TileCoord) -> Result<Tile> {
        if !cg.meta.grid.contains(coord) {
            bail!("tile {coord:?} out of range for grid {}", cg.grid);
        }
        let z = coord.2;
        let count = |result| crate::metrics::tile_request(&cg.cache, &cg.grid, z, result);
        if let Some(data) = cg.file.load(coord) {
            count("hit");
            return Ok(Tile { data, mtime: cg.file.mtime(coord) });
        }
        let meta = cg.meta.meta_tile(coord);
        let main = meta.main_tile().ok_or_else(|| anyhow!("empty metatile"))?;
        let flight = Flight::join(cg, main);
        let _rendering = flight.slot.lock().await;
        // Rendered by another request of this process while we waited.
        if let Some(data) = cg.file.load(coord) {
            count("coalesced");
            return Ok(Tile { data, mtime: cg.file.mtime(coord) });
        }
        let queued = std::time::Instant::now();
        let _permit = match &self.renders {
            Some(s) => Some(s.acquire().await?),
            None => None,
        };
        crate::metrics::render_queue_waited(queued.elapsed());
        let _in_flight = crate::metrics::render_in_flight();
        let lock_cg = cg.clone();
        let _lock = tokio::task::spawn_blocking(move || lock_cg.file.lock(main)).await??;
        // Another process may have created it while we waited for the lock.
        if let Some(data) = cg.file.load(coord) {
            count("coalesced");
            return Ok(Tile { data, mtime: cg.file.mtime(coord) });
        }
        count("miss");
        let (tiles, _) = self.create_meta(cg, &meta, true).await?;
        tiles
            .into_iter()
            .find(|(c, _)| *c == coord)
            .map(|(_, data)| Tile { data, mtime: Some(SystemTime::now()) })
            .ok_or_else(|| anyhow!("tile {coord:?} not in its metatile"))
    }

    /// Render a metatile and (if all sources succeeded and `store`) write all its tiles.
    /// Returns the encoded tiles and whether they were stored.
    pub async fn create_meta(&self, cg: &Arc<CacheGrid>, meta: &MetaTile, store: bool) -> Result<(Vec<(TileCoord, Vec<u8>)>, bool)> {
        let t0 = std::time::Instant::now();
        let r = self.render_meta(cg, meta, store).await;
        let (result, tiles) = match &r {
            Ok((t, true)) => ("stored", t.len()),
            Ok((t, false)) if store => ("not_cached", t.len()),
            Ok((t, false)) => ("not_stored", t.len()),
            Err(_) => ("error", 0),
        };
        crate::metrics::metatile(&cg.cache, &cg.grid, result, tiles, t0.elapsed());
        r
    }

    async fn render_meta(&self, cg: &Arc<CacheGrid>, meta: &MetaTile, store: bool) -> Result<(Vec<(TileCoord, Vec<u8>)>, bool)> {
        let t0 = std::time::Instant::now();
        let srs = &cg.meta.grid.srs;
        let size = meta.size;
        // All sources in flight at once; composited in config order as soon as each one's
        // predecessors are done, so only out-of-order images are held in memory.
        let mut stream: FuturesOrdered<_> = cg
            .sources
            .iter()
            .map(|s| async move { (s, s.get_map(meta.bbox, meta.size, srs).await) })
            .collect();
        let mut merger = Merger::new(size);
        let mut cacheable = true;
        while let Some((s, r)) = stream.next().await {
            match r.with_context(|| format!("source {}", s.conf.name))? {
                SourceImage::Skip => {}
                SourceImage::Transparent => {
                    cacheable = false;
                    merger.add_transparent();
                }
                SourceImage::Decoded(img, mode) => merger.add(img, mode),
                SourceImage::Empty => merger.add_empty(),
                SourceImage::Png { data, size: sub, place } => {
                    // Decode + composite on this worker without stalling the runtime.
                    let t = std::time::Instant::now();
                    tokio::task::block_in_place(|| merger.add_png(&data, sub, place))
                        .with_context(|| format!("source {}", s.conf.name))?;
                    crate::metrics::stage("decode_merge", t.elapsed());
                }
            }
        }
        let t_fetch = t0.elapsed();
        // Wall time per metatile (not per thread), queue waits included: where a metatile's
        // latency goes beyond the CPU stages (sources_wall + encode_wall + store_wall ≈ latency).
        crate::metrics::stage("sources_wall", t_fetch);
        let t_enc = std::time::Instant::now();
        let tile_size = cg.meta.grid.tile_size;
        let tiles: Vec<(TileCoord, (u32, u32))> = meta.tiles.iter().filter_map(|(c, off)| c.map(|c| (c, *off))).collect();
        let image = cg.image.clone();
        let encoded = tokio::task::spawn_blocking(move || -> Result<Vec<EncodedTile>> {
            let t = std::time::Instant::now();
            let merged = merger.finish();
            let parts: Vec<_> = tiles
                .iter()
                .map(|&(c, (x, y))| (c, merged.crop(x, y, tile_size.0, tile_size.1)))
                .collect();
            crate::metrics::stage("finish", t.elapsed());
            std::thread::scope(|s| {
                let handles: Vec<_> = parts
                    .iter()
                    .map(|(c, img)| {
                        let image = &image;
                        s.spawn(move || -> Result<_> { Ok((*c, encode(img, image)?, img.single_color())) })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().map_err(|_| anyhow!("encoder panicked"))?).collect()
            })
        })
        .await??;
        crate::metrics::stage("encode_wall", t_enc.elapsed());
        if store && cacheable {
            let t_store = std::time::Instant::now();
            let mut writes = tokio::task::JoinSet::new();
            for (c, d, sc) in &encoded {
                // Fair semaphore: metatiles queue FIFO for write slots.
                let permit = self.stores.clone().acquire_owned().await?;
                let (cg2, c, d, sc) = (cg.clone(), *c, d.clone(), *sc);
                writes.spawn_blocking(move || -> Result<()> {
                    let _p = permit;
                    let t = std::time::Instant::now();
                    let r = cg2.file.store(c, &d, sc);
                    // Per tile, summed: comparable with the old serial loop's per-metatile sum.
                    crate::metrics::stage("store", t.elapsed());
                    r
                });
            }
            // Every write runs to the end (blocking tasks can't be cancelled); first error wins.
            let mut first_err = None;
            while let Some(r) = writes.join_next().await {
                if let Err(e) = r.map_err(anyhow::Error::from).and_then(|r| r) {
                    first_err.get_or_insert(e);
                }
            }
            if let Some(e) = first_err {
                return Err(e);
            }
            crate::metrics::stage("store_wall", t_store.elapsed());
        } else if !cacheable {
            info!("metatile {:?} of {} not cached (source error)", meta.main_tile(), cg.cache);
        }
        debug!(
            "metatile {:?} {}x{} {}: fetch {:?}, total {:?}",
            meta.main_tile(),
            size.0,
            size.1,
            cg.cache,
            t_fetch,
            t0.elapsed()
        );
        Ok((encoded.into_iter().map(|(c, d, _)| (c, d)).collect(), store && cacheable))
    }
}

/// `LayerMerger.merge` for a transparent RGBA result, fed one layer at a time (bottom first).
struct Merger {
    size: (u32, u32),
    /// The first layer is kept as-is: a single layer of the right size is returned
    /// without compositing onto the canvas, as MapProxy does.
    first: Option<(Rgba, MergeMode)>,
    canvas: Option<Rgba>,
}

impl Merger {
    fn new(size: (u32, u32)) -> Self {
        Merger { size, first: None, canvas: None }
    }

    fn apply(canvas: &mut Rgba, img: &Rgba, mode: MergeMode) {
        match mode {
            MergeMode::Composite => canvas.alpha_composite(img),
            MergeMode::Paste => canvas.paste(img, 0, 0),
        }
    }

    /// A fully transparent layer (`on_error: transparent`): compositing it changes nothing,
    /// but it still counts as a layer for the single-layer shortcut.
    fn add_transparent(&mut self) {
        if self.canvas.is_none() {
            match self.first.take() {
                Some((f, fm)) => {
                    let mut c = Rgba::blank(self.size.0, self.size.1);
                    Self::apply(&mut c, &f, fm);
                    self.canvas = Some(c);
                }
                None => self.first = Some((Rgba::blank(self.size.0, self.size.1), MergeMode::Composite)),
            }
        }
    }

    /// A fully transparent layer the backend didn't send pixels for (`SourceImage::Empty`): the
    /// same result as decoding an all-zero RGBA image and `add`ing it — compositing alpha 0 is a
    /// no-op (`composite_px`), so only the first-layer slot needs the zero image itself (a
    /// metatile of only empty layers stays (0,0,0,0), not the (255,255,255,0) blank).
    fn add_empty(&mut self) {
        if self.canvas.is_some() {
            return;
        }
        match self.first.take() {
            Some((f, fm)) => {
                let mut c = Rgba::blank(self.size.0, self.size.1);
                Self::apply(&mut c, &f, fm);
                self.canvas = Some(c);
            }
            None => self.first = Some((Rgba::filled(self.size.0, self.size.1, [0, 0, 0, 0]), MergeMode::Composite)),
        }
    }

    fn add(&mut self, img: Rgba, mode: MergeMode) {
        if let Some(c) = &mut self.canvas {
            Self::apply(c, &img, mode);
        } else if let Some((f, fm)) = self.first.take() {
            let mut c = Rgba::blank(self.size.0, self.size.1);
            Self::apply(&mut c, &f, fm);
            Self::apply(&mut c, &img, mode);
            self.canvas = Some(c);
        } else {
            self.first = Some((img, mode));
        }
    }

    /// `add` of an encoded source: from the second layer on it is decoded straight into the
    /// canvas (`merge_png_into`); the first stays whole for the single-layer shortcut.
    fn add_png(&mut self, data: &[u8], size: (u32, u32), place: Option<(i64, i64)>) -> Result<()> {
        if self.canvas.is_none() {
            let Some((f, fm)) = self.first.take() else {
                let (img, mode) = SourceImage::decode(data, size, place, self.size)?;
                self.first = Some((img, mode));
                return Ok(());
            };
            let mut c = Rgba::blank(self.size.0, self.size.1);
            Self::apply(&mut c, &f, fm);
            self.canvas = Some(c);
        }
        crate::image::merge_png_into(self.canvas.as_mut().expect("canvas"), data, size, place)
    }

    fn finish(self) -> Rgba {
        match (self.canvas, self.first) {
            (Some(c), _) => c,
            (None, Some((f, _))) if (f.w, f.h) == self.size => f,
            (None, Some((f, fm))) => {
                let mut c = Rgba::blank(self.size.0, self.size.1);
                Self::apply(&mut c, &f, fm);
                c
            }
            (None, None) => Rgba::blank(self.size.0, self.size.1),
        }
    }
}

fn encode(img: &Rgba, opts: &ImageOpts) -> Result<Vec<u8>> {
    if let Some(colors) = opts.colors {
        // Caches here are transparent (checked in TileManager::new): MapProxy's alpha path.
        type Quant = fn(&Rgba, u32) -> (Vec<[u8; 3]>, Vec<u8>);
        let quant: Option<Quant> = match opts.quantizer.as_deref() {
            Some("mediancut") => Some(crate::image::quantize_mediancut_alpha),
            Some("mediancut_spot") => Some(crate::image::quantize_mediancut_spot_alpha),
            _ => None,
        };
        if let Some(q) = quant {
            let t = std::time::Instant::now();
            let (pal, idx) = q(img, colors);
            crate::metrics::stage("quantize", t.elapsed());
            let t = std::time::Instant::now();
            let png = crate::image::encode_png_paletted(img.w, img.h, &pal, &idx, true, crate::image::PNG_TILE);
            // lossless: re-encode what that file decodes to (incl. MapProxy's index-255 quirk), so
            // the pixels stay those of the MapProxy-compatible tile; 512² 2x tiles −5-15 %.
            let png = match png {
                Ok(p) if opts.lossless => {
                    crate::image::decode_png(&p).and_then(|(q, _)| crate::image::encode_png_lossless(&q, crate::image::PNG_BALANCED))
                }
                other => other,
            };
            crate::metrics::stage("png_encode", t.elapsed());
            return png;
        }
        // TODO(parity): Pillow's fastoctree (the default quantizer).
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| warn!("image.colors with the fastoctree quantizer is not implemented; writing RGBA"));
    }
    let t = std::time::Instant::now();
    // lossless at zlib 6: topo 1x −24-27 % at about today's encode CPU (level 4 RGBA, Adaptive).
    let png = if opts.lossless { crate::image::encode_png_lossless(img, crate::image::PNG_BALANCED) } else { encode_png_rgba(img, crate::image::PNG_TILE) };
    crate::metrics::stage("png_encode", t.elapsed());
    png
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{PNG_TILE, encode_png_rgba};

    fn layer(w: u32, h: u32, seed: u32) -> Rgba {
        let mut img = Rgba::filled(w, h, [0, 0, 0, 0]);
        let mut x = seed.wrapping_mul(2654435761) | 1;
        for p in img.px.as_chunks_mut::<4>().0 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            // Mix of transparent, semi-transparent and opaque pixels.
            *p = match x % 4 {
                0 => [0, 0, 0, 0],
                1 => [(x >> 8) as u8, (x >> 16) as u8, (x >> 24) as u8, 255],
                _ => [(x >> 8) as u8, (x >> 16) as u8, (x >> 24) as u8, (x >> 4) as u8],
            };
        }
        img
    }

    /// `lossless` changes bytes, never pixels: same decode as without it, for RGBA and both
    /// mediancut quantizers (2x path), on a noisy and on a flat-coloured image.
    #[test]
    fn lossless_option_keeps_pixels() {
        let mut flat = Rgba::filled(128, 96, [200, 220, 240, 255]);
        for p in flat.px.as_chunks_mut::<4>().0.iter_mut().step_by(37) {
            *p = [30, 90, 30, 255];
        }
        for img in [layer(128, 96, 7), flat] {
            for (colors, q) in [(None, None), (Some(256), Some("mediancut")), (Some(256), Some("mediancut_spot"))] {
                let base = ImageOpts { colors, quantizer: q.map(String::from), transparent: Some(true), lossless: false };
                let lossless = ImageOpts { lossless: true, ..base.clone() };
                let a = crate::image::decode_png(&encode(&img, &base).unwrap()).unwrap().0;
                let b = crate::image::decode_png(&encode(&img, &lossless).unwrap()).unwrap().0;
                assert!(a == b, "{q:?}: lossless changed pixels");
            }
        }
    }

    /// `add_empty` gives the same pixels as decoding an all-zero RGBA PNG through `add_png`,
    /// wherever the empty layers sit (first, middle, last, only).
    #[test]
    fn add_empty_matches_decoding_an_empty_png() {
        let (w, h) = (37, 23);
        let empty_png = encode_png_rgba(&Rgba::filled(w, h, [0, 0, 0, 0]), PNG_TILE).unwrap();
        let pngs: Vec<Vec<u8>> = (1..=2).map(|s| encode_png_rgba(&layer(w, h, s), PNG_TILE).unwrap()).collect();
        // 'E' empty, '1'/'2' drawn layers.
        for seq in ["E", "EE", "E1", "1E", "E1E", "1E2", "EE1", "12E", "EEE", "E12", "1EE"] {
            let (mut a, mut b) = (Merger::new((w, h)), Merger::new((w, h)));
            for c in seq.chars() {
                match c {
                    'E' => {
                        a.add_png(&empty_png, (w, h), None).unwrap();
                        b.add_empty();
                    }
                    d => {
                        let png = &pngs[d.to_digit(10).unwrap() as usize - 1];
                        a.add_png(png, (w, h), None).unwrap();
                        b.add_png(png, (w, h), None).unwrap();
                    }
                }
            }
            assert_eq!(a.finish().px, b.finish().px, "sequence {seq}");
        }
    }
}
