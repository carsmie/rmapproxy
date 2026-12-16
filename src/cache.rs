//! MapProxy's file cache (`cache/file.py`, `cache/path.py`): `tc` layout, atomic writes,
//! single-colour hardlinks, flock files named like MapProxy's, so both (and nginx) share one cache
//! directory.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use md5::{Digest, Md5};

use crate::grid::TileCoord;

pub struct FileCache {
    pub dir: PathBuf,
    lock_dir: PathBuf,
    /// md5 of the cache dir string (`FileCache.lock_cache_id`).
    lock_id: String,
    lock_timeout: Duration,
    link_single_color: bool,
    /// Colour files known to exist: one stat per colour per process instead of per tile.
    colors: parking_lot::Mutex<std::collections::HashSet<[u8; 4]>>,
}

impl FileCache {
    pub fn new(dir: PathBuf, lock_dir: PathBuf, lock_timeout: f64, link_single_color: bool) -> FileCache {
        let lock_id: String = Md5::digest(dir.to_string_lossy().as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        FileCache { dir, lock_dir, lock_id, lock_timeout: Duration::from_secs_f64(lock_timeout), link_single_color, colors: Default::default() }
    }

    /// `tile_location_tc`: `<dir>/zz/xxx/xxx/xxx/yyy/yyy/yyy.png`.
    pub fn tile_path(&self, (x, y, z): TileCoord) -> PathBuf {
        self.dir.join(format!(
            "{:02}/{:03}/{:03}/{:03}/{:03}/{:03}/{:03}.png",
            z,
            x / 1_000_000,
            (x / 1000) % 1000,
            x % 1000,
            y / 1_000_000,
            (y / 1000) % 1000,
            y % 1000
        ))
    }

    pub fn load(&self, coord: TileCoord) -> Option<Vec<u8>> {
        fs::read(self.tile_path(coord)).ok()
    }

    pub fn mtime(&self, coord: TileCoord) -> Option<std::time::SystemTime> {
        fs::metadata(self.tile_path(coord)).and_then(|m| m.modified()).ok()
    }

    /// `store_tile`: write the encoded tile, or hardlink it to
    /// `single_color_tiles/<rrggbbaa>.png` when single-colour linking is on.
    /// NFS round trips matter here (each is a Filestore op, ~25 ms under seed load): no
    /// per-tile mkdir/stat/remove, both paths end in a rename that atomically replaces whatever
    /// is at `loc` (file, hardlink or symlink — rename never follows the link).
    pub fn store(&self, coord: TileCoord, data: &[u8], single_color: Option<[u8; 4]>) -> Result<()> {
        let loc = self.tile_path(coord);
        match single_color.filter(|_| self.link_single_color) {
            Some(c) => self.store_linked(&loc, c, data),
            None => write_atomic(&loc, data),
        }
    }

    /// Hardlink under a temp name, then rename over the tile: 2 ops (was stat colour file +
    /// lookup tile + remove + link, and not atomic for readers in between).
    fn store_linked(&self, loc: &Path, c: [u8; 4], data: &[u8]) -> Result<()> {
        let hex: String = c.iter().map(|v| format!("{v:02x}")).collect();
        let real = self.dir.join("single_color_tiles").join(format!("{hex}.png"));
        if !self.colors.lock().contains(&c) {
            if !real.exists() {
                write_atomic(&real, data)?;
            }
            self.colors.lock().insert(c);
        }
        let tmp = tmp_path(loc);
        let mut linked = in_dir(&tmp, || fs::hard_link(&real, &tmp));
        // ENOENT after in_dir made the tile dir = the colour file is gone (cleanup): rewrite it.
        if linked.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
            self.colors.lock().remove(&c);
            write_atomic(&real, data)?;
            self.colors.lock().insert(c);
            linked = fs::hard_link(&real, &tmp);
        }
        match linked {
            Ok(()) => {}
            // EMLINK: the colour file is at the fs link limit (~65000 on ext4). MapProxy fails
            // the tile here; a plain copy gives the same bytes.
            Err(e) if e.raw_os_error() == Some(libc::EMLINK) => return write_atomic(loc, data),
            Err(e) => return Err(e).with_context(|| format!("linking {}", loc.display())),
        }
        fs::rename(&tmp, loc).or_else(|e| {
            let _ = fs::remove_file(&tmp);
            Err(e).with_context(|| format!("linking {}", loc.display()))
        })
    }

    /// Exclusive lock for a metatile (`TileCacheBase.lock`), blocking up to the lock timeout.
    pub fn lock(&self, main_tile: TileCoord) -> Result<TileLock> {
        let (x, y, z) = main_tile;
        let path = self.lock_dir.join(format!("{}-{x}-{y}-{z}.lck", self.lock_id));
        fs::create_dir_all(&self.lock_dir).ok();
        let deadline = Instant::now() + self.lock_timeout;
        loop {
            // Each holder unlinks its file on drop, so between our open and flock the file can be
            // deleted (NFS: ESTALE on flock, ENOENT/ESTALE on open) or replaced by a new one that
            // another process locks. Both mean "just released": retry until we hold the file that
            // is still at `path`.
            let f = match OpenOptions::new().create(true).append(true).read(true).open(&path) {
                Ok(f) => f,
                Err(e) if retry_lock(&e) => {
                    if Instant::now() >= deadline {
                        bail!("lock timeout {}", path.display());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(e) => return Err(e).with_context(|| format!("opening lock {}", path.display())),
            };
            // zc.lockfile: flock(LOCK_EX | LOCK_NB), pid written for debugging.
            let err = if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                match same_file(&f, &path) {
                    Ok(true) => {
                        let _ = (&f).write_all(format!(" {}\n", std::process::id()).as_bytes());
                        return Ok(TileLock { path, _file: f });
                    }
                    // Locked a file the previous holder already unlinked.
                    Ok(false) => std::io::Error::from_raw_os_error(libc::ENOENT),
                    Err(e) => e,
                }
            } else {
                std::io::Error::last_os_error()
            };
            // EWOULDBLOCK = held by another process. An unreachable NFS lock manager fails every
            // flock (ENOLCK); waiting would time out every metatile, so render unlocked: `nolock`
            // NFS never coordinated across nodes anyway, and tiles are written by atomic rename.
            match err.raw_os_error() {
                _ if retry_lock(&err) => {}
                Some(libc::ENOLCK) | Some(libc::EOPNOTSUPP) | Some(libc::ENOSYS) => {
                    static WARNED: std::sync::Once = std::sync::Once::new();
                    WARNED.call_once(|| tracing::warn!("tile locks unavailable in {} ({err}); rendering without locks", self.lock_dir.display()));
                    return Ok(TileLock { path, _file: f });
                }
                _ => return Err(err).with_context(|| format!("locking {}", path.display())),
            }
            if Instant::now() >= deadline {
                bail!("lock timeout {}", path.display());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Lock attempt errors that mean "held or just released": wait and reopen. ESTALE/ENOENT come
/// from NFS when the holder unlinked the file we opened (another client's delete).
fn retry_lock(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::EWOULDBLOCK) | Some(libc::EINTR) | Some(libc::ESTALE) | Some(libc::ENOENT))
}

/// Whether `f` is still the file at `path` (same device + inode), i.e. not unlinked or replaced.
fn same_file(f: &File, path: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let (a, b) = (f.metadata()?, fs::metadata(path)?);
    Ok(a.dev() == b.dev() && a.ino() == b.ino())
}

/// Held metatile lock; removed on drop (`REMOVE_ON_UNLOCK` on POSIX).
pub struct TileLock {
    path: PathBuf,
    _file: File,
}

impl Drop for TileLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Run `op` (which creates an entry next to `p`); on ENOENT create `p`'s directory and retry
/// once. Tile dirs nearly always exist, so this saves create_dir_all's stat (an NFS GETATTR,
/// never cached: our own writes keep changing the dir) on every tile.
fn in_dir<T>(p: &Path, mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    match op() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(d) = p.parent() {
                fs::create_dir_all(d)?;
            }
            op()
        }
        r => r,
    }
}

/// Unique sibling temp name (64 random bits: no O_EXCL needed, see `write_atomic`).
fn tmp_path(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.tmp-{:016x}", path.display(), rand::random::<u64>()))
}

/// `util/fs.py::write_atomic`: random temp name in the same dir, then rename. Plain O_CREAT,
/// not O_EXCL: an NFSv4.1 exclusive create parks its verifier in the file times, so the client
/// follows every create with a SETATTR (≈1 extra op per tile in prod). The 64-bit name makes a
/// clash with a live temp file practically impossible.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = tmp_path(path);
    let res = (|| -> std::io::Result<()> {
        let mut f = in_dir(&tmp, || OpenOptions::new().write(true).create(true).truncate(false).open(&tmp))?;
        f.write_all(data)?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tc_layout_and_lock_name() {
        let c = FileCache::new("/tmp/cache".into(), "/tmp/locks".into(), 1.0, true);
        assert_eq!(c.tile_path((3, 4, 2)), PathBuf::from("/tmp/cache/02/000/000/003/000/000/004.png"));
        assert_eq!(
            c.tile_path((1_234_567, 89, 17)),
            PathBuf::from("/tmp/cache/17/001/234/567/000/000/089.png")
        );
        // md5("/tmp/cache"), as hashlib computes it.
        assert_eq!(c.lock_id, "0b6b5180c13288c5671bddf969c8f8c6");
    }

    /// Holders unlink the lock file on drop. A waiter that opened the old file and flocks it after
    /// the unlink must not count as holding the lock while another process holds the new file.
    #[test]
    fn lock_excludes_across_unlink_on_drop() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = std::env::temp_dir().join(format!("rmp-lock-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let c = Arc::new(FileCache::new(dir.join("cache"), dir.join("locks"), 30.0, false));
        let inside = Arc::new(AtomicUsize::new(0));
        let max = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (c, inside, max) = (c.clone(), inside.clone(), max.clone());
                std::thread::spawn(move || {
                    for _ in 0..300 {
                        let _l = c.lock((1, 2, 3)).expect("lock");
                        let n = inside.fetch_add(1, Ordering::SeqCst) + 1;
                        max.fetch_max(n, Ordering::SeqCst);
                        std::thread::yield_now();
                        inside.fetch_sub(1, Ordering::SeqCst);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(max.load(Ordering::SeqCst), 1, "two holders of one metatile lock at once");
    }

    #[test]
    fn stale_and_vanished_lock_files_are_retried() {
        for e in [libc::ESTALE, libc::ENOENT, libc::EWOULDBLOCK, libc::EINTR] {
            assert!(retry_lock(&std::io::Error::from_raw_os_error(e)), "errno {e}");
        }
        for e in [libc::EACCES, libc::EIO, libc::ENOSPC] {
            assert!(!retry_lock(&std::io::Error::from_raw_os_error(e)), "errno {e}");
        }
    }
    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rmp-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    /// Files under `d` whose name contains ".tmp-" (leftovers of interrupted writes).
    fn temps(d: &Path) -> Vec<PathBuf> {
        let mut out = vec![];
        for e in fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(temps(&p));
            } else if p.to_string_lossy().contains(".tmp-") {
                out.push(p);
            }
        }
        out
    }

    /// Plain tiles: missing dirs are made, and rename replaces a file, a single-colour hardlink
    /// and a symlink alike (the symlink's target is left alone).
    #[test]
    fn store_replaces_file_link_and_symlink() {
        use std::os::unix::fs::MetadataExt;
        let dir = scratch("store-plain");
        let c = FileCache::new(dir.join("cache"), dir.join("locks"), 1.0, false);
        let p = c.tile_path((1, 2, 3));
        c.store((1, 2, 3), b"one", None).unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"one");
        c.store((1, 2, 3), b"two", None).unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"two");
        let other = dir.join("other.png");
        fs::write(&other, b"shared").unwrap();
        fs::remove_file(&p).unwrap();
        fs::hard_link(&other, &p).unwrap();
        c.store((1, 2, 3), b"three", None).unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"three");
        assert_eq!(fs::read(&other).unwrap(), b"shared");
        assert_eq!(fs::metadata(&p).unwrap().nlink(), 1);
        fs::remove_file(&p).unwrap();
        std::os::unix::fs::symlink(&other, &p).unwrap();
        c.store((1, 2, 3), b"four", None).unwrap();
        assert!(!p.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&p).unwrap(), b"four");
        assert_eq!(fs::read(&other).unwrap(), b"shared");
        assert!(temps(&dir).is_empty(), "{:?}", temps(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Single-colour tiles: linked to the colour file (also over an existing tile), and a colour
    /// file removed behind the process's back (cleanup) is written again.
    #[test]
    fn store_links_single_colour_and_recovers_lost_colour_file() {
        use std::os::unix::fs::MetadataExt;
        let dir = scratch("store-link");
        let c = FileCache::new(dir.join("cache"), dir.join("locks"), 1.0, true);
        let blue = [0, 0, 255, 255];
        let colour = dir.join("cache/single_color_tiles/0000ffff.png");
        let ino = |p: &Path| fs::metadata(p).unwrap().ino();
        c.store((1, 2, 3), b"blue", Some(blue)).unwrap();
        assert_eq!(ino(&c.tile_path((1, 2, 3))), ino(&colour));
        // Over an existing plain tile (refresh) and into a new tile dir.
        c.store((5, 6, 3), b"old", None).unwrap();
        c.store((5, 6, 3), b"blue", Some(blue)).unwrap();
        assert_eq!(ino(&c.tile_path((5, 6, 3))), ino(&colour));
        c.store((7_000, 6, 3), b"blue", Some(blue)).unwrap();
        assert_eq!(ino(&c.tile_path((7_000, 6, 3))), ino(&colour));
        // The process still believes the colour file exists.
        fs::remove_file(&colour).unwrap();
        c.store((1, 2, 3), b"blue", Some(blue)).unwrap();
        assert_eq!(fs::read(&colour).unwrap(), b"blue");
        assert_eq!(ino(&c.tile_path((1, 2, 3))), ino(&colour));
        assert!(temps(&dir).is_empty(), "{:?}", temps(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A failed rename leaves no temp file behind.
    #[test]
    fn write_atomic_cleans_up_on_failure() {
        let dir = scratch("store-fail");
        let target = dir.join("a/b.png");
        fs::create_dir_all(&target).unwrap();
        assert!(write_atomic(&target, b"x").is_err());
        assert!(temps(&dir).is_empty(), "{:?}", temps(&dir));
        let _ = fs::remove_dir_all(&dir);
    }
    /// The pre-2026-12-16 store (stat dir, lookup tile, O_EXCL create + SETATTR on NFS, remove
    /// before link): reference for `store_syscalls` only.
    fn legacy_store(c: &FileCache, coord: TileCoord, data: &[u8], sc: Option<[u8; 4]>) {
        let loc = c.tile_path(coord);
        fs::create_dir_all(loc.parent().unwrap()).unwrap();
        let write = |p: &Path| {
            let tmp = PathBuf::from(format!("{}.tmp-{}", p.display(), rand::random_range(0..=99_999_999u32)));
            let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp).unwrap();
            f.write_all(data).unwrap();
            drop(f);
            fs::rename(&tmp, p).unwrap();
        };
        match sc {
            Some(c4) => {
                let hex: String = c4.iter().map(|v| format!("{v:02x}")).collect();
                let real = c.dir.join("single_color_tiles").join(format!("{hex}.png"));
                if !real.exists() {
                    fs::create_dir_all(real.parent().unwrap()).unwrap();
                    write(&real);
                }
                if loc.symlink_metadata().is_ok() {
                    let _ = fs::remove_file(&loc);
                }
                fs::hard_link(&real, &loc).unwrap();
            }
            None => {
                if loc.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
                    let _ = fs::remove_file(&loc);
                }
                write(&loc);
            }
        }
    }

    /// Syscall counting harness: 100 4x4 metatiles stored twice (new, then refresh), plain or
    /// single-colour (RMP_SC=1), old or new code (RMP_LEGACY=1). Run under `perf trace -s`.
    #[test]
    #[ignore]
    fn store_syscalls() {
        let legacy = std::env::var("RMP_LEGACY").is_ok();
        let sc = std::env::var("RMP_SC").is_ok().then_some([0, 0, 255, 255]);
        let dir = scratch(if legacy { "bench-old" } else { "bench-new" });
        let c = FileCache::new(dir.join("cache"), dir.join("locks"), 1.0, true);
        let data = vec![7u8; 60_000];
        for _round in 0..2 {
            for m in 0..100 {
                for (dx, dy) in (0..4).flat_map(|x| (0..4).map(move |y| (x, y))) {
                    let t = (m * 4 + dx, dy, 15);
                    if legacy { legacy_store(&c, t, &data, sc) } else { c.store(t, &data, sc).unwrap() }
                }
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
