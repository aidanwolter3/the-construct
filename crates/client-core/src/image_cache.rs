//! Downloaded images on the device (issue #499, decision `image-caches`):
//! the bytes as the pod sent them (not the decoded pixels), one file per
//! url in `<storage_path>/images/` next to `cache.db`, named by the url's
//! SHA-256. The renderer's fetcher (`construct_render::remote`) reads here
//! before the network, so a screen of pictures seen before draws on the
//! next launch, offline too, without asking the pod.
//!
//! Capped at [`DEVICE_CACHE_BYTES`], the least recently drawn going first
//! (a file's modification time is its last use). A copy older than
//! [`MAX_AGE`] is fetched again, and still drawn when that fails. Leaving a
//! pod clears it, with the rest of the pod's cache
//! (`ConstructEngine::forget_session`).

use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{BufRead, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The most a pod's kept images take on the device.
pub const DEVICE_CACHE_BYTES: u64 = 200 << 20;
/// A kept image older than this is fetched again (a site may change the
/// picture at a url).
pub const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// The folder in the engine's storage.
pub const IMAGES_DIR: &str = "images";

/// A pod's images on this device.
pub struct ImageCache {
    dir: PathBuf,
    cap: u64,
    index: Mutex<Option<Index>>,
}

#[derive(Default)]
struct Index {
    /// By file name: bytes on disk and last use (unix ms).
    entries: HashMap<String, (u64, u64)>,
    used: u64,
}

/// A kept image: its bytes and how old it is.
pub struct Kept {
    pub bytes: Vec<u8>,
    pub age: Duration,
}

impl Kept {
    /// Whether it is still drawn without asking the pod.
    pub fn fresh(&self) -> bool {
        self.age < MAX_AGE
    }
}

impl ImageCache {
    /// A cache in `dir` (created when first written) of at most `cap` bytes.
    pub fn open(dir: impl Into<PathBuf>, cap: u64) -> ImageCache {
        ImageCache {
            dir: dir.into(),
            cap,
            index: Mutex::new(None),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Bytes kept.
    pub fn bytes(&self) -> u64 {
        self.with_index(|_, i| i.used)
    }

    /// Images kept.
    pub fn len(&self) -> usize {
        self.with_index(|_, i| i.entries.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn with_index<T>(&self, f: impl FnOnce(&ImageCache, &mut Index) -> T) -> T {
        let mut g = self.index.lock().unwrap_or_else(|p| p.into_inner());
        let index = g.get_or_insert_with(|| self.load());
        f(self, index)
    }

    fn load(&self) -> Index {
        let mut index = Index::default();
        let Ok(dir) = std::fs::read_dir(&self.dir) else {
            return index;
        };
        for e in dir.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(md) = e.metadata() else { continue };
            if !is_key(&name) {
                // Half-written (`.tmp`) or not ours.
                let _ = std::fs::remove_file(e.path());
                continue;
            }
            let used = md.modified().map(unix_ms).unwrap_or(0);
            index.used += md.len();
            index.entries.insert(name, (md.len(), used));
        }
        index
    }

    /// The kept image at `url`, marked as just drawn.
    pub fn get(&self, url: &str) -> Option<Kept> {
        let key = key(url);
        self.with_index(|c, i| {
            i.entries.get(&key)?;
            let path = c.dir.join(&key);
            let Some((kept_url, fetched, bytes)) = read_entry(&path) else {
                c.remove(i, &key);
                return None;
            };
            if kept_url != url {
                return None;
            }
            let now = SystemTime::now();
            if let Ok(f) = std::fs::File::options().write(true).open(&path) {
                let _ = f.set_modified(now);
            }
            if let Some(e) = i.entries.get_mut(&key) {
                e.1 = unix_ms(now);
            }
            let age = now
                .duration_since(UNIX_EPOCH + Duration::from_secs(fetched))
                .unwrap_or_default();
            Some(Kept { bytes, age })
        })
    }

    /// Keeps `bytes` for `url`, the least recently drawn going first to
    /// fit the cap. One larger than a quarter of the cap isn't kept.
    pub fn put(&self, url: &str, bytes: &[u8]) -> bool {
        let key = key(url);
        let fetched = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let mut file = format!("{url}\n{fetched}\n").into_bytes();
        file.extend_from_slice(bytes);
        let size = file.len() as u64;
        self.with_index(|c, i| {
            c.remove(i, &key);
            if size > c.cap / 4 {
                return false;
            }
            c.trim(i, c.cap.saturating_sub(size));
            if write_new(&c.dir, &key, &file).is_err() {
                return false;
            }
            i.used += size;
            i.entries.insert(key, (size, unix_ms(SystemTime::now())));
            true
        })
    }

    /// Forgets every kept image (leaving the pod).
    pub fn clear(&self) {
        let mut g = self.index.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(e) = std::fs::remove_dir_all(&self.dir)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("[ConstructEngine] forgetting the kept images: {e}");
        }
        *g = Some(Index::default());
    }

    fn trim(&self, i: &mut Index, room: u64) {
        while i.used > room {
            let Some(oldest) = i
                .entries
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.remove(i, &oldest);
        }
    }

    fn remove(&self, i: &mut Index, key: &str) {
        if let Some((bytes, _)) = i.entries.remove(key) {
            i.used = i.used.saturating_sub(bytes);
        }
        let _ = std::fs::remove_file(self.dir.join(key));
    }
}

/// A file's url, when it was fetched (unix seconds) and the image's bytes.
fn read_entry(path: &Path) -> Option<(String, u64, Vec<u8>)> {
    let mut r = std::io::BufReader::new(std::fs::File::open(path).ok()?);
    let mut url = String::new();
    r.read_line(&mut url).ok()?;
    let mut fetched = String::new();
    r.read_line(&mut fetched).ok()?;
    let mut bytes = Vec::new();
    r.read_to_end(&mut bytes).ok()?;
    Some((
        url.strip_suffix('\n')?.to_owned(),
        fetched.trim_end().parse().ok()?,
        bytes,
    ))
}

fn key(url: &str) -> String {
    Sha256::digest(url.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn is_key(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Writes `dir/name` whole or not at all.
fn write_new(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{name}.tmp"));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, dir.join(name)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

fn unix_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kept_images_survive_a_restart_within_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(IMAGES_DIR);
        let one = 1000;
        let cap = 4 * (one as u64 + 100);
        let c = ImageCache::open(&path, cap);
        let url =
            |i: usize| format!("https://pod.example/v1/image?url=https%3A%2F%2Fa.example%2F{i}");
        for i in 0..4 {
            assert!(c.put(&url(i), &vec![i as u8; one]));
            std::thread::sleep(Duration::from_millis(5));
        }
        // Drawing 0 makes 1 the least recently drawn.
        let k = c.get(&url(0)).unwrap();
        assert_eq!((k.bytes.len(), k.bytes[0]), (one, 0));
        assert!(k.fresh());
        std::thread::sleep(Duration::from_millis(5));
        assert!(c.put(&url(4), &vec![4; one]));
        assert!(c.get(&url(1)).is_none());
        assert!(c.bytes() <= cap);
        // Larger than a quarter of the cap: not kept.
        assert!(!c.put(&url(9), &vec![0; cap as usize / 4 + 1]));
        // A new launch reads the folder.
        let again = ImageCache::open(&path, cap);
        assert_eq!(again.len(), c.len());
        assert_eq!(again.get(&url(4)).unwrap().bytes, vec![4; one]);
        // Leaving the pod clears it.
        again.clear();
        assert!(again.is_empty());
        assert!(!path.exists());
        assert!(again.put(&url(0), b"x"));
        assert_eq!(again.get(&url(0)).unwrap().bytes, b"x");
    }
}
