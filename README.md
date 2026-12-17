# rMapproxy

The MapProxy features [tnt-mapproxy](https://github.com/kartverket/tnt-mapproxy) uses,
rewritten in Rust: WMTS tiles rendered from WMS sources (rGIS) into MapProxy's file cache,
plus seeding. Same pixels and the same files on disk as MapProxy 7.0, so it can replace
MapProxy behind tnt-mapproxy's nginx frontend without wiping the cache. Scope and parity
rules: [SCOPE.md](SCOPE.md).

## Usage

```sh
cargo build --release
rmapproxy check -f mapproxy.yaml                                   # load config, list layers/caches/dirs
rmapproxy serve -f mapproxy.yaml --bind 0.0.0.0:8080               # WMTS KVP (/service) + REST (/wmts/1.0.0/...)
rmapproxy seed  -f mapproxy.yaml -s seed.yaml --seed task1,task2 -c 16
rmapproxy tile  -f mapproxy.yaml --cache topo_cache --grid norway_25833 13/4079/3539 -o t.png
```

It reads tnt-mapproxy's *rendered* config (`mapproxy.yaml` + `rendered/` as written by its
`entrypoint.sh`, including `rendered/hidpi.yaml`). `RUST_LOG=rmapproxy=debug` logs every
source URL and per-metatile timings.

`RMAPPROXY_MAX_RENDERS` (default 32, 0 = unbounded) caps the metatiles `serve` renders on
demand at once; requests for tiles of a metatile already being rendered wait for it.
`RMAPPROXY_STORE_PARALLEL` (default 32) caps tile files written at once per process; a
metatile's tiles are written in parallel within that cap (on NFS each write is ~4 round trips).
`RMAPPROXY_METRICS_ADDR` (default off) serves Prometheus `GET /metrics` from `serve` and
`seed-worker` on its own port, so metrics stay off the public service port.
`RMAPPROXY_AFFINITY_HEADER` (default off) adds `<header>: <source>|<cx>|<cy>` to every source
GetMap, the bbox centre in `RMAPPROXY_AFFINITY_CELL_M` cells (default 5000 m). A mesh that hashes
on it (Istio `consistentHash.httpHeaderName`) sends one layer's requests for one area to the same
backend pod, keeping its data caches warm, while a layer still spreads over many pods.
Cache `image.encoding_options.lossless: true` (rMapproxy only, default off) writes each tile in the
smallest exact PNG form instead of MapProxy's RGBA: a palette PNG when the tile has ≤256 RGBA values
(tRNS keeps every alpha), RGB when it is opaque, else RGBA; rows unfiltered, zlib 6. With `colors` it
re-encodes what the quantised file decodes to. Pixels stay identical (checked by decoding back:
`lossless_on_samples`, an ignored test over a tile dir); topo tiles shrink 24-27 % (1x) and 5-15 % (2x
palette) at about the same encode CPU. Files differ from MapProxy's bytes, hence opt-in.
`POST /_admin/estimate` prices seed jobs per (cache, level) from finished distributed jobs: each
history entry keeps `levels` (metatiles and worker seconds per cache/grid/level) and `wall_seconds`;
`src/costmodel.rs` turns them into wall seconds per metatile as achieved (incl. the parallelism the
work reached), adds `RMAPPROXY_ADMIN_RAMP_SECS` (default 0: time to reach full speed) once, and
returns `seconds` with a `seconds_low`–`seconds_high` range, wider when levels are priced from a
neighbouring level. Without such history it falls back to the old tiles/s average (`basis`).
`/_admin` sends no CORS headers and refuses non-GET requests from other sites. With
`RMAPPROXY_WORKER_TOKEN` set on the admin and the workers, `/_admin/work/*` requires it as a
bearer token. `RMAPPROXY_ADMIN_PASSWORD` (default unset: open) puts a login in front of the GUI and
its API: one shared password, 12 h sessions in memory (`src/login.rs`). With it set,
`/_admin/work/*` is refused unless `RMAPPROXY_WORKER_TOKEN` is set too.

## Status (2026-10-26)

Verified against MapProxy 7.0 (tnt-mapproxy image) on the same rendered config and the
same local rGIS, Oslo box, `-c 4`, 4 dedicated cores:

| | MapProxy 7.0 | rMapproxy |
|---|---|---|
| `topo_cache` z6–13, 816 tiles | reference | **817 / 817 files pixel-identical** |
| — wall / CPU | 107.9 s / 121.5 s | 13.7–16.5 s / 36 s |
| `topo_cache_2x` z6–12 (mediancut PNG8), 200 tiles | reference | **200 / 200 pixel-identical, same PLTE/tRNS** |
| — wall / CPU | 79.5 s / 146.6 s | 14.8 s / 40 s |
| Peak RSS (`-c 4` / `-c 16`) | 249 MB / – | 166–216 MB / 386–509 MB |

Why it's faster: the 33 sources of a metatile are fetched concurrently (MapProxy: one
after another), compositing is a table-driven port of Pillow's integer `alpha_composite`
with exact fast paths, tiles are encoded in parallel. Source responses stay encoded until
their turn in the merge, so memory stays at about one decoded layer per metatile.

Done: config subset (base includes, merge keys, grids incl. `base:`), grid/metatile
geometry, coverages (bbox + GeoJSON polygons, strict/shapely intersect semantics, MapProxy's
`union`/`intersection`/`difference` of inline coverages),
resolution ranges, coverage sub-requests, `on_error` transparent/uncached, Pillow-exact
merge, Pillow's median-cut quantizer (Quant.c port, incl. MapProxy's 1-bit alpha handling),
`tc` file cache with atomic writes, single-colour hardlinks and MapProxy-compatible flock
files, WMTS GetTile KVP + REST + GetCapabilities, CORS/cache headers, seeding (TileWalker
order, coverage, levels, refresh_before / overwrite-all, `-c`), `--cleanup` (incl. complete
extent; a level whose coverage extent has >20k metatiles is cleaned by walking the files that exist,
skipping 1000-tile dirs that miss the coverage, so `difference: [grid, norway]` sweeps stay cheap;
single-colour hardlinks are aged by their dir's mtime, not the colour file's), `--progress-file` (pickle readable by tnt-mapproxy's admin) + `--continue`. Invoked
as `mapproxy-seed` it behaves as the seed command. Static musl `Dockerfile` (rustls).
`serve --admin [--seed-conf seed.yaml] [--admin-assets DIR]` adds the cache-admin API on
`/_admin/*` (`src/admin.rs`: seed/cleanup jobs as child processes with stop/continue, estimates,
other seeders' progress files, cache statistics, legends, history); the GUI lives in
tnt-rmapproxy's `admin/`. A seed job can be distributed: the admin splits it into chunks
(≤16×16 metatiles of one level that touch the coverage) and `rmapproxy seed-worker --admin URL`
pods lease, render and report them (`src/work.rs`; leases expire after 2 min, SIGTERM hands the
chunk back). A chunk with only slow metatiles left in flight does not idle its worker: it leases
the next one (≤ 4 per worker) into the freed permits of the job's shared `concurrency` (so
in-flight metatiles per worker stay ≤ `concurrency`). Heartbeats (15 s) and the hand-back carry the chunk's finished prefix, so the next lease
skips it: a worker scaled down or killed mid-chunk loses at most its in-flight metatiles and ~15 s. Verified: the chunked job writes exactly the tile set of `rmapproxy seed` for the
same tasks (3 237/3 237 files, byte-identical, incl. a polygon coverage).
`bbox` tasks take `grids`: `"all"` (every grid of the cache) or a list; default is the grids of the
seed.yaml task with the same caches. `POST /_admin/jobs` with `mode: "refresh"` and `delete_from`
(order-wide or per task) re-renders levels below it and deletes the rest of each `bbox` task: one
seed job (`distributed: true` sends it to the workers) and one cleanup job in the admin pod, both
validated before either starts; `GET /_admin/orders/{id}` gives their combined state. Levels are
each grid's own (webmercator z is ~1.6 coarser than UTM z at 65°N); use a task per grid to differ.
Standing jobs: seed.yaml `x-schedule: {<name>: {title, weekday?, every_weeks?, at: 'HH:MM' UTC,
clusters?: [glob], start_paused?, job: <POST body>}}` (inert for mapproxy-seed) run from the admin,
validated at startup; state in `.rmapproxy-admin/schedule.json`; `GET /_admin/schedules` (with each
entry's job body and `here`), `POST /_admin/schedules/{name}/run|pause|resume`.
A new entry first runs at its next due time (`start_paused: true`: only after a resume); a run still
going at the next due time skips it. `clusters` globs (`*`) match `TOPO_CLUSTER`: other clusters list
the entry but never run it, so one seed.yaml can carry prod-only schedules.
Cache statistics include tile ages per level (oldest, older than 7/30/90 days) inside/outside the
seed.yaml coverage `RMAPPROXY_ADMIN_HOME_COVERAGE` (default `norway`; outside = not wholly inside).
The scan (at start, every `RMAPPROXY_ADMIN_STATS_INTERVAL` s, after each job) stats every file; on
NFS that metadata load slows seeding and serving several-fold. Automatic scans therefore wait while
seed/cleanup jobs run (this admin's, or a progress file fresher than 15 min) and a running scan
pauses until they finish; `POST /_admin/stats/refresh` (manual) does neither. State JSON:
`stats_waiting`, `stats_paused`, `stats.paused_seconds`.

2026-10-26, against MapProxy 7.0 with a deterministic fake WMS (RGBA, paletted+tRNS, opaque
RGB, polygon coverage sub-queries):

| | rMapproxy vs MapProxy 7.0 |
|---|---|
| Reprojected seeding, `utm32n` + `utm35n` z2–13 | **2 741 / 2 741 tiles pixel-identical**, same tile set |
| WMS GetMap (PNG): tile passthrough, crop, bilinear EXTENT, MESH to 4326/3857, 1.3.0 axis order, bgcolor, multi-layer, extent clipping | **17 / 17 pixel-identical**, same RGB/RGBA mode |
| WMS GetCapabilities 1.1.1 / 1.3.0 | same document except GetFeatureInfo (not offered) and last-digit float noise |

Note: MapProxy's mediancut path marks transparent pixels as palette index 255, which lies
outside the written palette/tRNS (or gets truncated to a lower bit depth), so those pixels
decode as opaque black. rMapproxy reproduces that byte for byte (parity); fixing it would
change tiles relative to MapProxy.

## Not yet

1. `fastoctree` quantizer (MapProxy's default; no tnt cache uses it since the per-layer
   `qgis_*_cache` caches were removed): written as RGBA with a warning.
2. WMS GetFeatureInfo / GetLegendGraphic / `tiled=true` (WMS-C); JPEG is encoded with
   `jpeg-encoder` (not byte-identical to Pillow's libjpeg); the `/demo` UI.
3. Seeding: multiple coverages per task (use `union`).

Deployment: [kartverket/tnt-rmapproxy](https://github.com/kartverket/tnt-rmapproxy) builds a
pinned commit of this repository with tnt-mapproxy's configuration.
