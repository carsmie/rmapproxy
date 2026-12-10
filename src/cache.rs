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
}

impl FileCache {
    pub fn new(dir: PathBuf, lock_dir: PathBuf, lock_timeout: f64, link_single_color: bool) -> FileCache {
        let lock_id: String = Md5::digest(dir.to_string_lossy().as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        FileCache { dir, lock_dir, lock_id, lock_timeout: Duration::from_secs_f64(lock_timeout), link_single_color }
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
    pub fn store(&self, coord: TileCoord, data: &[u8], single_color: Option<[u8; 4]>) -> Result<()> {
        let loc = self.tile_path(coord);
        ensure_parent(&loc)?;
        match single_color.filter(|_| self.link_single_color) {
            Some(c) => {
                let hex: String = c.iter().map(|v| format!("{v:02x}")).collect();
                let real = self.dir.join("single_color_tiles").join(format!("{hex}.png"));
                if !real.exists() {
                    ensure_parent(&real)?;
                    write_atomic(&real, data)?;
                }
                if loc.symlink_metadata().is_ok() {
                    let _ = fs::remove_file(&loc);
                }
                match fs::hard_link(&real, &loc) {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
                    // EMLINK: the colour file is at the fs link limit (~65000 on ext4). MapProxy
                    // fails the tile here; a plain copy gives the same bytes.
                    Err(e) if e.raw_os_error() == Some(libc::EMLINK) => write_atomic(&loc, data),
                    Err(e) => Err(e).with_context(|| format!("linking {}", loc.display())),
                }
            }
            None => {
                if loc.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
                    let _ = fs::remove_file(&loc);
                }
                write_atomic(&loc, data)
            }
        }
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

fn ensure_parent(p: &Path) -> Result<()> {
    if let Some(d) = p.parent() {
        fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
    }
    Ok(())
}

/// `util/fs.py::write_atomic`: random temp name in the same dir, then rename.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = PathBuf::from(format!("{}.tmp-{}", path.display(), rand::random_range(0..=99_999_999u32)));
    let res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(data)?;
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
}
