//! Another site's image, fetched by the pod for a client (issue #443): the
//! native clients' `GET /v1/image?url=<url>` (a signed-in session) and the
//! web client's `/web/image` (`pod_host::web`) both answer through
//! [`proxy`]. A layout can name any image URL, from a scraped page or an
//! adopted layout; fetched here, the device never reaches its own network
//! (LAN, loopback) for one, nor shows the site its address.
//!
//! Only `http(s)` to public hosts on their default port (names that resolve to private addresses
//! are refused at connect time, [`crate::net::OutboundClient`]), only raster
//! images, at most [`MAX_IMAGE_BYTES`].
//!
//! Answers are kept on disk per pod ([`ImageCache`], decision
//! `image-caches`): `<pod dir>/image_cache/`, one file per url (named by
//! the url's SHA-256) and its validators beside it. A kept image is served
//! without asking its site for [`CACHE_TTL`]; after that it is asked again
//! with `If-None-Match` / `If-Modified-Since`, and a 304 keeps it another
//! [`CACHE_TTL`]. The cache is capped ([`ImageCache::open`]'s `cap`), the
//! least recently served going first, and counts toward the pod's storage
//! quota: before an image is kept, and whenever one is served, older ones
//! go until the database and the cache together fit the quota, so the
//! cache gives way to the pod's own data and never refuses a write.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{RawQuery, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::{Pod, json_error};

/// The native clients' route.
pub const IMAGE_PATH: &str = "/v1/image";
/// Largest image passed on.
pub const MAX_IMAGE_BYTES: usize = 10 << 20;
/// Opened on its own, a passed-on image runs nothing.
const IMAGE_CSP: &str = "default-src 'none'; sandbox";
/// How long a kept image is served without asking its site again.
pub const CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// An admin pod's image cache at most (the host's choice; less when the
/// pod's database leaves less of its storage quota).
pub const POD_CACHE_BYTES: u64 = 128 << 20;
/// A temporary pod's image cache at most.
pub const TEMPORARY_POD_CACHE_BYTES: u64 = 2 << 20;
/// An image larger than this, or than a quarter of the cap, isn't kept (it
/// would push out many others).
const CACHE_ONE_MAX: u64 = 4 << 20;
/// What an entry's validators file costs at least (counted in the cap).
const ENTRY_OVERHEAD: u64 = 256;
/// The cache's folder in a pod's directory.
pub const CACHE_DIR: &str = "image_cache";

/// A pod's kept images, on disk ([`CACHE_DIR`]); the index (sizes and last
/// use) is in memory, read from the folder when first used.
pub struct ImageCache {
    dir: PathBuf,
    cap: u64,
    /// The pod's whole storage quota: the database and this cache together.
    quota: Option<u64>,
    index: Mutex<Option<Index>>,
}

#[derive(Default)]
struct Index {
    /// By file name (the url's hash): bytes on disk, last served (unix ms).
    entries: HashMap<String, (u64, u64)>,
    used: u64,
}

/// What is kept beside an image's bytes.
#[derive(Clone, Serialize, Deserialize)]
struct Meta {
    url: String,
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_modified: Option<String>,
    /// When the site last answered for it (unix seconds).
    fetched: u64,
}

impl ImageCache {
    /// A cache in `dir` (created when first written) holding at most `cap`
    /// bytes, files of validators included.
    pub fn open(dir: impl Into<PathBuf>, cap: u64) -> ImageCache {
        ImageCache {
            dir: dir.into(),
            cap,
            quota: None,
            index: Mutex::new(None),
        }
    }

    /// The pod's storage quota, which the database and the cache share
    /// (decision `pod-storage-limits`).
    pub fn with_quota(mut self, quota: Option<u64>) -> ImageCache {
        self.quota = quota;
        self
    }

    /// The most the cache may hold while the database takes `db_bytes`.
    pub fn room(&self, db_bytes: u64) -> u64 {
        match self.quota {
            Some(q) => self.cap.min(q.saturating_sub(db_bytes)),
            None => self.cap,
        }
    }

    /// Bytes kept (validators included).
    pub fn bytes(&self) -> u64 {
        self.with_index(|_, i| i.used)
    }

    /// Images kept.
    pub fn len(&self) -> usize {
        self.with_index(|_, i| i.entries.len())
    }

    /// Whether none are.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn with_index<T>(&self, f: impl FnOnce(&ImageCache, &mut Index) -> T) -> T {
        let mut g = self.index.lock().unwrap_or_else(|p| p.into_inner());
        let index = g.get_or_insert_with(|| self.load());
        f(self, index)
    }

    /// The folder's images, last served as their files were last touched;
    /// half-written and stray files are removed.
    fn load(&self) -> Index {
        let mut index = Index::default();
        let Ok(dir) = std::fs::read_dir(&self.dir) else {
            return index;
        };
        let mut sizes: HashMap<String, (u64, u64)> = HashMap::new();
        let mut metas = std::collections::HashSet::new();
        let mut strays = Vec::new();
        for e in dir.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(md) = e.metadata() else { continue };
            if let Some(key) = name.strip_suffix(".meta").filter(|k| is_key(k)) {
                metas.insert(key.to_owned());
                sizes.entry(key.to_owned()).or_default().0 += md.len().max(ENTRY_OVERHEAD);
            } else if is_key(&name) {
                let used = md.modified().map(unix_ms).unwrap_or(0);
                let s = sizes.entry(name).or_default();
                s.0 += md.len();
                s.1 = used;
            } else {
                strays.push(e.path());
            }
        }
        for p in strays {
            let _ = std::fs::remove_file(p);
        }
        for (key, (bytes, used)) in sizes {
            if metas.contains(&key) && self.dir.join(&key).is_file() {
                index.used += bytes;
                index.entries.insert(key, (bytes, used));
            } else {
                let _ = std::fs::remove_file(self.dir.join(&key));
                let _ = std::fs::remove_file(self.dir.join(format!("{key}.meta")));
            }
        }
        index
    }

    /// The kept image at `url` and what was kept with it, marked as just
    /// served.
    fn get(&self, url: &str) -> Option<(Meta, Bytes)> {
        let key = key(url);
        self.with_index(|c, i| {
            i.entries.get(&key)?;
            let read = || -> Option<(Meta, Vec<u8>)> {
                let meta: Meta =
                    serde_json::from_slice(&std::fs::read(c.dir.join(format!("{key}.meta"))).ok()?)
                        .ok()?;
                let bytes = std::fs::read(c.dir.join(&key)).ok()?;
                (meta.url == url).then_some((meta, bytes))
            };
            let Some((meta, bytes)) = read() else {
                c.remove(i, &key);
                return None;
            };
            let now = SystemTime::now();
            if let Ok(f) = std::fs::File::options().write(true).open(c.dir.join(&key)) {
                let _ = f.set_modified(now);
            }
            if let Some(e) = i.entries.get_mut(&key) {
                e.1 = unix_ms(now);
            }
            Some((meta, Bytes::from(bytes)))
        })
    }

    /// Keeps `bytes` (with `meta`), the least recently served going first
    /// until everything fits `room` ([`Self::room`]). Not kept: larger than
    /// a quarter of the room or [`CACHE_ONE_MAX`], or the disk refused it.
    fn put(&self, meta: &Meta, bytes: &[u8], room: u64) -> bool {
        let key = key(&meta.url);
        let Ok(meta_json) = serde_json::to_vec(meta) else {
            return false;
        };
        let size = bytes.len() as u64 + (meta_json.len() as u64).max(ENTRY_OVERHEAD);
        self.with_index(|c, i| {
            c.remove(i, &key);
            if size > CACHE_ONE_MAX.min(room / 4) {
                c.trim(i, room);
                return false;
            }
            c.trim(i, room.saturating_sub(size));
            if write_new(&c.dir, &key, bytes).is_err()
                || write_new(&c.dir, &format!("{key}.meta"), &meta_json).is_err()
            {
                c.remove(i, &key);
                return false;
            }
            i.used += size;
            i.entries.insert(key, (size, unix_ms(SystemTime::now())));
            true
        })
    }

    /// Notes that the site still vouches for a kept image (a 304).
    fn refresh(&self, meta: &Meta) {
        let key = key(&meta.url);
        let Ok(json) = serde_json::to_vec(meta) else {
            return;
        };
        self.with_index(|c, i| {
            if i.entries.contains_key(&key) {
                let _ = write_new(&c.dir, &format!("{key}.meta"), &json);
            }
        });
    }

    /// Drops the least recently served images until the cache holds at
    /// most `room` bytes.
    pub fn shrink_to(&self, room: u64) {
        self.with_index(|c, i| c.trim(i, room));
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
        let _ = std::fs::remove_file(self.dir.join(format!("{key}.meta")));
    }
}

/// A cache file's name: the url's SHA-256, in hex.
fn key(url: &str) -> String {
    crate::util::hex(&Sha256::digest(url.as_bytes()))
}

fn is_key(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Writes `dir/name` whole or not at all (a temporary file, renamed).
fn write_new(dir: &std::path::Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    crate::util::create_private_dir(dir)?;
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

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub(crate) fn router() -> Router<Pod> {
    Router::new().route(IMAGE_PATH, get(image))
}

/// `GET /v1/image?url=<url>`: a signed-in session only (the pod fetches for
/// its own clients, not for anyone).
async fn image(State(pod): State<Pod>, headers: HeaderMap, RawQuery(q): RawQuery) -> Response {
    match pod.caller(&headers).await {
        Ok(c) if c.session().is_some() => {}
        Ok(_) => {
            return json_error(
                StatusCode::UNAUTHORIZED,
                json!({ "error": "session_required" }),
            );
        }
        Err(e) => return e.into_response(),
    }
    let Some(url) = url_param(q) else {
        return json_error(StatusCode::BAD_REQUEST, json!({ "error": "invalid_url" }));
    };
    proxy(Some(pod), url).await
}

/// The `url` parameter of a query, parsed.
pub fn url_param(q: Option<String>) -> Option<reqwest::Url> {
    reqwest::Url::parse(&format!("http://q/?{}", q.unwrap_or_default()))
        .ok()
        .and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k == "url")
                .map(|(_, v)| v.into_owned())
        })
        .and_then(|u| reqwest::Url::parse(&u).ok())
}

/// The proxies' one client (public websites, bodies capped at
/// [`MAX_IMAGE_BYTES`]).
fn client() -> &'static crate::net::OutboundClient {
    static CLIENT: std::sync::OnceLock<crate::net::OutboundClient> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        crate::net::OutboundClient::builder(Duration::from_secs(15))
            .web()
            .body_cap(MAX_IMAGE_BYTES)
            .build()
    })
}

/// A public `http(s)` image, passed on: public hosts on their default port
/// only (names that resolve to private addresses are refused at connect
/// time), images only, at most [`MAX_IMAGE_BYTES`]. Kept in `pod`'s
/// [`ImageCache`] when it has one.
pub async fn proxy(pod: Option<Pod>, url: reqwest::Url) -> Response {
    let cache = match pod.and_then(|p| p.image_cache().cloned().map(|c| (p, c))) {
        Some((pod, cache)) => {
            // The room the database leaves (a lock on the store: off the
            // async threads).
            let c = cache.clone();
            let room = tokio::task::spawn_blocking(move || match pod.disk_guard() {
                // A volume nearly full keeps nothing new.
                Some(g) if g.too_low_for(0) => 0,
                _ => c.room(pod.store().bytes_used().unwrap_or(0)),
            })
            .await
            .unwrap_or(0);
            Some((cache, room))
        }
        None => None,
    };
    fetch(cache, client(), url, unix_secs()).await
}

/// [`proxy`]'s work: from `cache` (with the room it may fill) while fresh,
/// else from the site through `client` (revalidating a kept copy), at
/// `now` (unix seconds).
async fn fetch(
    cache: Option<(Arc<ImageCache>, u64)>,
    client: &crate::net::OutboundClient,
    url: reqwest::Url,
    now: u64,
) -> Response {
    if !client.allows(&url) {
        return json_error(
            StatusCode::BAD_REQUEST,
            json!({ "error": "not_a_public_url" }),
        );
    }
    let key = url.to_string();
    let kept = match &cache {
        Some((c, room)) => {
            let (c, room, key) = (c.clone(), *room, key.clone());
            tokio::task::spawn_blocking(move || {
                // The database may have grown into the cache's share.
                c.shrink_to(room);
                c.get(&key)
            })
            .await
            .ok()
            .flatten()
        }
        None => None,
    };
    if let Some((meta, bytes)) = &kept
        && now.saturating_sub(meta.fetched) < CACHE_TTL.as_secs()
    {
        return image_response(&meta.kind, bytes.clone());
    }
    let mut req = client.get(url);
    if let Some((meta, _)) = &kept {
        if let Some(etag) = &meta.etag {
            req = req.header(header::IF_NONE_MATCH, etag.as_str());
        }
        if let Some(lm) = &meta.last_modified {
            req = req.header(header::IF_MODIFIED_SINCE, lm.as_str());
        }
    }
    let resp = match req.send().await {
        Ok(r) => r,
        // The site is down: what was kept still draws.
        Err(_) => {
            return match kept {
                Some((meta, bytes)) => image_response(&meta.kind, bytes),
                None => json_error(StatusCode::BAD_GATEWAY, json!({ "error": "fetch_failed" })),
            };
        }
    };
    if resp.status() == StatusCode::NOT_MODIFIED
        && let Some((mut meta, bytes)) = kept
    {
        meta.fetched = now;
        if let Some((c, _)) = cache {
            let m = meta.clone();
            let _ = tokio::task::spawn_blocking(move || c.refresh(&m)).await;
        }
        return image_response(&meta.kind, bytes);
    }
    let header_of = |name| {
        resp.headers()
            .get(name)
            .and_then(|v: &HeaderValue| v.to_str().ok())
            .map(str::to_owned)
    };
    let kind = header_of(header::CONTENT_TYPE).unwrap_or_default();
    let etag = header_of(header::ETAG);
    let last_modified = header_of(header::LAST_MODIFIED);
    if !resp.status().is_success() || !is_raster_image(&kind) {
        return json_error(StatusCode::BAD_GATEWAY, json!({ "error": "not_an_image" }));
    }
    match resp.bytes().await {
        Ok(bytes) => {
            let bytes = Bytes::from(bytes);
            if let Some((c, room)) = cache {
                let meta = Meta {
                    url: key,
                    kind: kind.clone(),
                    etag,
                    last_modified,
                    fetched: now,
                };
                let b = bytes.clone();
                let _ = tokio::task::spawn_blocking(move || c.put(&meta, &b, room)).await;
            }
            image_response(&kind, bytes)
        }
        Err(e) if e.is_too_large() => {
            json_error(StatusCode::BAD_GATEWAY, json!({ "error": "too_large" }))
        }
        Err(_) => json_error(StatusCode::BAD_GATEWAY, json!({ "error": "fetch_failed" })),
    }
}

/// An image type the proxy passes on: not SVG, a document that runs scripts
/// when opened on this site (and the clients' decoder can't draw it).
fn is_raster_image(kind: &str) -> bool {
    let kind = kind.trim().to_ascii_lowercase();
    kind.starts_with("image/") && !kind.starts_with("image/svg")
}

/// Another site's image as this site serves it: never read as anything but
/// its type, and opened on its own it runs nothing.
fn image_response(kind: &str, bytes: impl Into<Body>) -> Response {
    let mut r = Response::new(bytes.into());
    let h = r.headers_mut();
    if let Ok(v) = HeaderValue::from_str(kind) {
        h.insert(header::CONTENT_TYPE, v);
    }
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(IMAGE_CSP),
    );
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_proxy_passes_raster_images_only() {
        for kind in ["image/png", "image/jpeg", "image/webp", "image/gif"] {
            assert!(is_raster_image(kind), "{kind}");
        }
        for kind in [
            "image/svg+xml",
            "Image/SVG+XML; charset=utf-8",
            " image/svg+xml",
            "text/html",
            "",
        ] {
            assert!(!is_raster_image(kind), "{kind}");
        }
    }

    fn meta(url: &str) -> Meta {
        Meta {
            url: url.into(),
            kind: "image/png".into(),
            etag: None,
            last_modified: None,
            fetched: 0,
        }
    }

    /// The cache keeps images on disk within its room, the least recently
    /// served going first, and reads its folder again when reopened.
    #[test]
    fn the_cache_keeps_images_on_disk_within_its_room() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CACHE_DIR);
        let one = 100_000;
        let room = 4 * (one as u64 + ENTRY_OVERHEAD) + 100;
        let c = ImageCache::open(&path, POD_CACHE_BYTES);
        let url = |i: usize| format!("https://a.example/{i}.png");
        for i in 0..4 {
            assert!(c.put(&meta(&url(i)), &vec![i as u8; one], room));
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(c.len(), 4);
        // Serving 0 makes 1 the least recently served.
        let (m, b) = c.get(&url(0)).unwrap();
        assert_eq!((m.url.as_str(), b.len(), b[0]), (url(0).as_str(), one, 0));
        std::thread::sleep(Duration::from_millis(2));
        assert!(c.put(&meta(&url(4)), &vec![4; one], room));
        assert!(c.get(&url(1)).is_none());
        assert!(c.get(&url(0)).is_some() && c.get(&url(4)).is_some());
        assert!(c.bytes() <= room, "{}", c.bytes());
        // Too large for its room: not kept.
        assert!(!c.put(&meta(&url(9)), &vec![0; one], 4 * one as u64 - 1));
        assert!(c.get(&url(9)).is_none());
        // Reopened (a new server process): the same images.
        let again = ImageCache::open(&path, POD_CACHE_BYTES);
        assert_eq!(again.len(), c.len());
        assert_eq!(again.bytes(), c.bytes());
        assert!(again.get(&url(4)).is_some());
        // The database grew: the cache gives way.
        again.shrink_to(0);
        assert!(again.is_empty());
        assert_eq!(std::fs::read_dir(&path).unwrap().count(), 0);
    }

    /// The cache's share of the quota is what the database leaves.
    #[test]
    fn the_cache_counts_toward_the_storage_quota() {
        let c = ImageCache::open("/nonexistent", 100).with_quota(Some(1000));
        assert_eq!(c.room(0), 100);
        assert_eq!(c.room(950), 50);
        assert_eq!(c.room(5000), 0);
        assert_eq!(ImageCache::open("/nonexistent", 100).room(5000), 100);
    }

    /// An origin on loopback that counts its requests and answers 304 to a
    /// matching `If-None-Match`.
    async fn origin() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let app = Router::new().route(
            "/a.png",
            get(move |headers: HeaderMap| {
                let h = h.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    if headers
                        .get(header::IF_NONE_MATCH)
                        .is_some_and(|v| v == "\"v1\"")
                    {
                        return StatusCode::NOT_MODIFIED.into_response();
                    }
                    (
                        [
                            (header::CONTENT_TYPE, "image/png"),
                            (header::ETAG, "\"v1\""),
                        ],
                        vec![7u8; 1000],
                    )
                        .into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/a.png"), hits)
    }

    /// Issue #499: a second request within the TTL makes no request to the
    /// image's site; after it, the kept copy is revalidated (a 304 keeps
    /// it), and while the site is down the kept copy still draws.
    #[tokio::test]
    async fn a_second_request_within_the_ttl_asks_no_origin() {
        use std::sync::atomic::Ordering;
        let (url, hits) = origin().await;
        let url = reqwest::Url::parse(&url).unwrap();
        let client = crate::net::OutboundClient::builder(Duration::from_secs(5))
            .private(true)
            .build();
        let dir = tempfile::tempdir().unwrap();
        let cache = Arc::new(ImageCache::open(
            dir.path().join(CACHE_DIR),
            POD_CACHE_BYTES,
        ));
        let get = |now: u64| {
            fetch(
                Some((cache.clone(), POD_CACHE_BYTES)),
                &client,
                url.clone(),
                now,
            )
        };
        let body = |r: Response| async move {
            assert_eq!(r.status(), StatusCode::OK);
            assert_eq!(r.headers()[header::CONTENT_TYPE], "image/png");
            axum::body::to_bytes(r.into_body(), usize::MAX)
                .await
                .unwrap()
        };
        let t0 = 1_000_000;
        assert_eq!(body(get(t0).await).await.len(), 1000);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(cache.len(), 1);
        // Within the TTL: from the cache only.
        assert_eq!(
            body(get(t0 + CACHE_TTL.as_secs() - 1).await).await.len(),
            1000
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        // After it: asked with the ETag, answered 304, kept another TTL.
        let t1 = t0 + CACHE_TTL.as_secs() + 1;
        assert_eq!(body(get(t1).await).await.len(), 1000);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(body(get(t1 + 10).await).await.len(), 1000);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        // Without a cache, every request reaches the site.
        let r = fetch(None, &client, url.clone(), t1).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        // The site is gone: a stale copy still draws.
        let gone = reqwest::Url::parse("http://127.0.0.1:9/a.png").unwrap();
        let m = Meta {
            url: gone.to_string(),
            ..meta("")
        };
        cache.put(&m, &[1, 2, 3], POD_CACHE_BYTES);
        let r = fetch(
            Some((cache.clone(), POD_CACHE_BYTES)),
            &client,
            gone,
            CACHE_TTL.as_secs() * 10,
        )
        .await;
        assert_eq!(body(r).await.as_ref(), &[1, 2, 3]);
    }

    /// An image one pod fetched is not a hit for another: each answers from
    /// its own cache, so a fast answer tells a pod's user nothing about what
    /// other pods on the server viewed.
    #[tokio::test]
    async fn one_pods_cached_image_is_not_a_hit_for_another() {
        use std::sync::atomic::Ordering;
        let (url, hits) = origin().await;
        let url = reqwest::Url::parse(&url).unwrap();
        let client = crate::net::OutboundClient::builder(Duration::from_secs(5))
            .private(true)
            .build();
        let dir = tempfile::tempdir().unwrap();
        let open = |pod: &str| {
            Arc::new(ImageCache::open(
                dir.path().join(pod).join(CACHE_DIR),
                POD_CACHE_BYTES,
            ))
        };
        let (a, b) = (open("a"), open("b"));
        let t0 = 1_000_000;
        for (cache, asked) in [(&a, 1), (&a, 1), (&b, 2), (&b, 2)] {
            let r = fetch(
                Some((cache.clone(), POD_CACHE_BYTES)),
                &client,
                url.clone(),
                t0,
            )
            .await;
            assert_eq!(r.status(), StatusCode::OK);
            assert_eq!(hits.load(Ordering::SeqCst), asked);
        }
        assert_eq!((a.len(), b.len()), (1, 1));
    }

    #[test]
    fn a_proxied_image_runs_nothing_opened_on_its_own() {
        let r = image_response("image/png", vec![1, 2, 3]);
        let h = r.headers();
        assert_eq!(h[header::CONTENT_TYPE], "image/png");
        assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        let csp = h[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
        assert!(csp.contains("default-src 'none'"), "{csp}");
        assert!(csp.contains("sandbox"), "{csp}");
    }

    #[tokio::test]
    async fn private_hosts_are_not_fetched() {
        for url in [
            "http://192.168.1.1/a.png",
            "http://127.0.0.1:8081/a.png",
            "http://localhost/a.png",
            "http://[::1]/a.png",
            "http://router.lan/a.png",
            "file:///etc/passwd",
        ] {
            let r = proxy(None, reqwest::Url::parse(url).unwrap()).await;
            assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{url}");
        }
    }
}
