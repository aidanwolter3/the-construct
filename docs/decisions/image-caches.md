# Images are kept on disk: per pod on the server, per pod on the device

Date: 2026-12-06. Related: issue #499, issue #443 (the image proxy), [image-search](image-search.md),
[pod-storage-limits](pod-storage-limits.md), [images-never-blink](images-never-blink.md).

A screen full of pictures cost a full set of downloads on every launch: the device kept decoded images in memory
only (`ImageStore`, 160 MiB), and the pod's proxy (`/v1/image`, `/web/image`) kept what it fetched for an hour in one
server-wide memory cache of 64 MiB, lost on every deploy. Its `Cache-Control: private, max-age=3600` helped only
the browser; the native clients have no HTTP cache. The Design School's lesson screens, ten images each, were
downloaded twice per launch: by the pod from the site, and by the device from the pod.

Considered: keeping the image bytes as rows in the pod's database (counted toward its quota by SQLite itself, but a
full cache would then crowd out the pod's own writes, and every image served would be a write); keeping the
decoded pixels on the device (several times the bytes of a JPEG); an HTTP cache on the device (the pod's answers
name an hour, and its proxy URLs carry no validators of their own). Chosen:

- **The pod keeps images in files, per pod.** `<pod dir>/image_cache/`, one file per URL named by its SHA-256 and a
  `.meta` file beside it (the URL, the type, `ETag` and `Last-Modified`, when the site last answered). The index
  (sizes, last use) is in memory, read from the folder on first use; a file's modification time is its last use,
  so the order survives a restart. Serving an image writes nothing to the database. The host opens each pod's
  cache (`ImageCache`, `AppState::with_image_cache`); `/v1/image`, `/web/image` and a public link's
  `/s/<link>/image` (the owner's pod) all use it. The server-wide memory cache is gone: shared by every pod on a
  server, it told a pod's user by timing what other pods had viewed; now one pod's images are never a hit for another.
- **Fresh for 24 hours, then revalidated.** Within `CACHE_TTL` a kept image is served without asking its site.
  After it, the pod asks with `If-None-Match` / `If-Modified-Since`; a 304 keeps the copy another 24 hours, a new
  image replaces it, and while the site can't be reached the kept copy is still served.
- **Capped, least recently served first, and counted toward the storage quota.** At most 128 MiB for an admin pod
  and 2 MiB for a temporary one (`POD_CACHE_BYTES`, `TEMPORARY_POD_CACHE_BYTES`), and never more than the pod's
  storage quota leaves beside its database (`ImageCache::room`: quota − the database's size). Before an image is
  kept, and whenever one is served, the least recently served go until the cache fits; so the cache gives way to
  the pod's own data and never makes a write fail. One image larger than a quarter of the room (4 MiB at most) is
  passed on but not kept. Nothing new is kept while the data volume is under the low-disk guard. The database's
  own limit (`max_page_count`) is unchanged, so between image requests the database may grow into the cache's
  share; the next request shrinks the cache. A pod's folder goes with the pod.
- **The device keeps the bytes, per pod, next to `cache.db`.** `<storage>/images/` (the engine's
  `client_core::image_cache::ImageCache`), one file per image URL (the URL as the layout names it, not the proxy
  URL), holding the URL, when it was downloaded and the bytes as the pod sent them. At most 200 MiB per pod
  (`DEVICE_CACHE_BYTES`), the least recently drawn going first; one larger than a quarter of that isn't kept. The
  renderer's fetcher (`remote::fetch_images`) reads it before the network: a copy younger than a week draws
  without asking the pod; an older one is downloaded again and still drawn if that fails, so a cold start offline
  shows the pictures. Only what decodes is kept; staged photos (`file://`) are not.
- **Leaving a pod clears the device's copy**, with the rest of its cache: `ConstructEngine::forget_session` (Leave
  pod, sign-out) and a sign-in that replaces the session with another pod's. Removing a pod from the device's list
  already deletes its whole folder.

Consequences: a second launch draws a screen of already-seen images with no requests to `/v1/image`, and a second
request to the pod for the same image within a day doesn't reach the site (`image_proxy` tests
`a_second_request_within_the_ttl_asks_no_origin`, `remote` test `kept_images_draw_without_asking_the_pod`). A
picture that changes at the same URL can show its old version for up to a day on the pod and a week on a device.
The device part needs new desktop and Android builds; the web client is unchanged (the browser's own HTTP cache
honours the pod's `Cache-Control`).
