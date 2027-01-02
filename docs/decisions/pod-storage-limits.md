# Pods get upload quotas, a low-disk guard and stricter temporary-pod rate limits

Date: 2026-11-03. Related: D46, D49, security audit #31 (M2 and the rate-limit Info item).

Anyone can make a temporary pod on staging (D46), and each could hold about 800 MB of unclaimed uploads
(40 per session × 20 MB, D49) for a day on a 1 GB volume. Once the volume is full every pod's SQLite writes fail,
sign-ins and sessions included. Creation was limited per IPv4 address or IPv6 /64, but a /48 holds 65536 /64s,
and the limiter forgot the oldest key once it tracked 10 000, so cycling through addresses reset one's own count.

Decision:

- **Upload quota per pod.** All of a pod's uploads together stay under a quota: 500 MiB for an admin pod
  (`CONSTRUCT_POD_UPLOAD_QUOTA_BYTES`), 25 MiB for a temporary pod (`CONSTRUCT_TEMP_POD_UPLOAD_QUOTA_BYTES`). The
  host sets it on each pod it opens, by the pod's kind; `pod-core` only enforces the number it is given
  (`AppState::with_upload_quota_bytes`) and stays app- and kind-agnostic. Over the quota: 507
  `upload_quota_exceeded`. No new table or column: the quota is a `SUM(size)` over the existing `uploads` table.
- **Low-disk guard.** While the data volume has less than `CONSTRUCT_MIN_FREE_DISK_BYTES` free (100 MiB), uploads
  get 507 `low_disk_space` and `POST /v1/pods/temporary` gets 503 `low_disk_space`. The quotas bound one pod; the
  guard bounds them all, since 50 temporary pods × 25 MiB plus admin pods can still exceed the volume.
- 507 is a 5xx, so clients' outboxes retry it with backoff, as they do 429 `too_many_uploads`: space frees as
  posts finish (released uploads are deleted) and the sweeper removes unclaimed ones. No client change.
- **Temporary pod creation** is limited per IPv4 address or /64 (5 an hour) and also per /48 (10 an hour). A
  request over the /48 limit doesn't count against its /64, so one /48 adds a bounded number of keys.
- **The limiter never drops a live window.** When its table is full it first forgets ended windows; if every
  slot is still live, a new key is refused (fails closed). Filling the table now takes about 1000 /48s or
  10 000 IPv4 addresses, and only blocks new keys until windows end.
- **The `/v1/pods/open` limit stays on that route only.** Any route takes `Bearer cpod_…`, so the limit doesn't
  stop guessing, and doesn't need to: a code is 256 random bits. Limiting failed bearers everywhere would add
  nothing against guessing and would let one client behind a shared address (CGNAT) lock its neighbours out of
  their pods. The limit only keeps the code screen from being used to hammer `host.db`.

Not done here: the SSE stream cap per token (separate change), and an IPv4 /24 level (too many people share one).

**Update (2026-11-06, issue #158): a storage quota per pod.** The other per-pod tables turned out not to be small:
layout versions (50 layouts × 500 versions × 256 KiB, deleted layouts not counted), component versions (200 × 100 × 64
KiB) and collections' undo data could each hold gigabytes, bounded only by the write rate. Rather than a quota per
table, each pod's whole database is held to a size: 768 MiB for an admin pod (`CONSTRUCT_POD_STORAGE_QUOTA_BYTES`), 16
MiB for a temporary pod (`CONSTRUCT_TEMP_POD_STORAGE_QUOTA_BYTES`). It is SQLite's own `max_page_count`, set by the host
on each pod it opens (`Store::set_max_bytes`), so every table counts, uploads included (they are rows), and deletes free
pages for later writes. A write past it fails with `SQLITE_FULL`, which `pod_core::blocking` answers with 507
`pod_storage_full` (clients' outboxes retry 507s with backoff, as for the upload quota). The upload quotas stay as a
sub-limit, so photos can't crowd out an admin pod's layouts and data entirely. Numbers: an admin pod's 500 MiB of
uploads plus room for everything else, under the 1 GB volume; a temporary pod is for trying things, and 16 MiB is far
more than a tried layout and a few collections use (it is below the 25 MiB temporary upload quota, which now rarely
binds). A pod whose database is already larger keeps its size as the limit (SQLite won't shrink it), and its writes that
need new pages are refused until something is deleted. The low-disk guard still covers only uploads and new temporary
pods; with every pod capped, the 50 temporary pods together hold at most 800 MiB, which the 1 GB volume holds next to a
few admin pods' everyday data.

**Update (2026-11-21, issue #445): a total for temporary pods.** 800 MiB on a 1 GB volume left too little: about ten
addresses could take every temporary slot, fill them, and push free space under `CONSTRUCT_MIN_FREE_DISK_BYTES`, which
refuses uploads and OAuth registrations for everyone. Temporary pods now have a total
(`CONSTRUCT_TEMP_POD_TOTAL_BYTES`, 400 MiB): a new one is made only while the live ones, each counted at its storage
quota (the most it can grow to), stay under it, so the total holds however they grow. The quotas are smaller to keep 50
slots: 8 MiB of database (a fresh pod with a tried layout and a few collections uses far less) and 6 MiB of uploads.
Event streams got their cap too, at the host: per address, per pod, for temporary pods together and in total
(`docs/server.md`, "Event streams").

**Update (2026-12-06, security audit): the limiter no longer fails closed, and temporary pods count per IPv4 /24.**
Refusing new keys when the table is full handed out a lockout: about 10 000 IPv4 addresses (or 200 IPv6 /48s) keeping
the pod-code table full turned every new caller away from `/v1/pods/open`, `/web/session`, `/web/site` and the OAuth
consent form. Now a new key takes the slot of the key with the fewest hits (the oldest of those). A key at its limit
has the most hits, so it is dropped only once every other key has as many, and cycling through new addresses still
doesn't reset one's own count. Failing open costs little: a pod code is 256 random bits. Temporary pod creation also
counts per IPv4 /24 (10 an hour, as per /48), since ten addresses could take all 50 pods for a day. The /24 level stays
off the pod-code and registration limits, where too many people share one.

**Update (2026-12-11): 500 layouts a pod.** The cap of 50 layouts (`pod_core::layouts::Caps`, temporary pods
included) filled up on an everyday admin pod. It is now 500. The storage quota above is what bounds a pod's layout
versions, not the layout count, so the per-table estimate grows but no pod can hold more than its quota.

**Update (2026-12-25, security audit): a layout patch is held to limits as it is applied.** `update_layout`'s
`json_patch` was applied whole before the layout's size and depth were checked, and `copy` can put the document into
itself: about 25 operations, under 2 KB, would have held more memory than the server has, and any temporary pod could
send them. D25's old layout agent had such limits; the tool that replaced it lost them. A patch now has at most 1,000
operations, copies at most four times the largest layout (1 MiB) and puts nothing deeper than twice a layout's depth,
each checked before the operation copies or moves anything (`pod_core::mcp::apply_patch`). Considered: checking the
document's size after every operation, as D25 did, which reads the whole document each time and only after it grew.

**Update (2026-12-27, security audit): what reads every screen reads one at a time.** A layout bound two ways is two
layouts to the checks that read the pod's screens as devices draw them, and they were all expanded into one list before
any was read. Home may bind any literal, so one layout linked from 400 buttons, each with another `bind` value, made a
single `list_collections` hold over 1 GB, more than the server has, and any temporary pod could do it.
`construct::write::each_live_layout` now hands over one layout and drops it before the next, queues each layout and
binding once, and remembers at most 10,000 of them and 16 MiB of their bindings. Considered: refusing a home that binds
a layout more than some number of ways, which would still leave the stored ones, and legitimate homes near the limit.

**Update (2026-12-29, security audit): what a caller names isn't kept as sent.** Request timing counted an MCP call
under the tool name the caller gave, real or not, until the next summary: about 500 calls with 2 MB names within a
minute would have held the server's whole memory, from any temporary pod, and the summary then logged them while every
pod's store waited. A made-up tool now counts as `mcp unknown`, a kind is clipped to one line of 120 characters, a
summary keeps at most 1,000 kinds (the rest are `other`), and it is logged after its lock is let go. Likewise a pod
kept the last ping of up to 1,000 devices whole, up to 33 KB of feature names each; it now keeps a hash.

**Update (2026-12-30, security audit): an expansion is held to a depth, and pays for every copy.** A component's
children are spliced into templates that are children themselves, so two small components could draw thousands of
levels, and reading that as a `UiNode` recurses per level: one `expand` call from any temporary pod overflowed the
stack, which ends the server and not only the request. `construct_elements::materialize` now refuses more than 800
JSON levels (`MAX_EXPANDED_DEPTH`; the renderer refuses a layout over 256 nodes deep, and a node in its parent's
children is two levels), checked as children are spliced and on the result. A `core://Match` by a binding also charged
its value once but held a copy per case, so 2,000 cases and a 1.5 MB argument were 3 GB: each copy now counts toward the
expansion's work. Considered: larger stacks or growing them, which only moves the depth that ends the server.

**Update (2026-12-31, security audit): so does what the check on writes below outward keeps.** That check draws every
layout the inputs of a moved name are passed on to, and it remembered each one with all it binds, for the name as it is
and for its earlier versions together. A layout that passes its input on from 490 buttons, linked from home with 95
different texts, made two saves of home hold 300 MB, and each version it looked back on added more, from any temporary
pod. `construct::adopted::Walk` now keeps each different binding once, at most 16 MiB in all, and lets go of what
earlier elements left before the next one. A write that needs more is refused. Considered: counting repeated buttons
towards the limit of 500 instances, which would refuse long screens whose buttons all open the same thing.

**Update (2027-01-01, security audit): a pod keeps a number of devices.** A device's id is whatever a request's
`x-construct-device` says, and every new one was kept for 60 days. The Server health screen looks for the device that
replaced each one (decision `replaced-devices-are-one`), which takes time that grows with the cube of how many there are:
2,000 with one name, made in a minute or two, took 20 seconds of the server's only CPU each time the screen's data was
asked for, and a temporary pod's storage holds several times as many. A pod now keeps the 200 devices seen last
(`pod_core::devices::MAX_DEVICES`), with their days, and at most 20 builds of a device's day; a pod that has more loses
the rest the next time it cleans up. Considered: a faster fold alone, which leaves every other reader of the list with
thousands of made-up rows; and refusing new devices at the limit, which would hide the owner's next real one.

**Update (2027-01-02, security audit): a lookup's patterns are held to a size together.** Each `regex` rule of a lookup
(decision [collection-lookups](collection-lookups.md)) had its limits, but all of a lookup's rules are compiled and held
while a write is computed, and their number was only the pod's row cap. `(\w)1` takes about 420 KB once used, so
5,000 rows a temporary pod adds in one `edit_rows` came to 2 GB, more than the server has. The patterns of one
collection's lookups now take at most 16 MiB together (`lookup::MAX_REGEX_BYTES`), shared evenly by its regex lookups and
measured as compiled; the newest rules past it are skipped and reported. Considered: a number of rules, which would be
either too few for plain words or too many for patterns like that one.
