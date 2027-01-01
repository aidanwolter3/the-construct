# Building on a pod: layouts, Collections and sharing

A pod's layouts are the user's own: any layout the [vocabulary](layouts.md) can draw, over the feeds, screen data and
actions the pod's data sources declare. They are usually built by Claude through the pod's MCP endpoint, often from a
**core layout** (a built-in layout the server ships and updates, such as `pixelfed` or `events`). A new pod
has one layout, `home`; nothing else until the user asks for it. Data the user keeps (a todo list, a maintenance
log) lives in **Collections**. How these fit into the whole system: [design.md](design.md), Parts 4 to 6.

Decisions: [`custom-apps-and-data-sources`](decisions/custom-apps-and-data-sources.md),
[`mcp-connector`](decisions/mcp-connector.md), [`layout-parts`](decisions/layout-parts.md),
[`collections`](decisions/collections.md), [`blueprints-and-home`](decisions/blueprints-and-home.md) and the
`collection-*` decisions.

## Core layouts and the home layout

There are no apps at runtime (decision `layouts-not-apps`): the pod's units are **layouts**, and every layout is a
name in the pod's content-addressed construct (decisions `content-addressed-construct`, `one-layout-system`).
Built-in layouts are core layouts, named `@core/<layout>` and moved to each deploy's files; MCP `list_layouts`
answers `{layouts, core layouts}`. A layout can be a whole core layout by reference, kept current by the pod:

```json
{"title": "Events", "icon": "dashboard", "feeds": [["collections", "events"]],
 "layout": {"type": "core://Use", "ref": "@core/events"}}
```

Name the core layout's feeds (`list_layouts` shows them): they join home's. To change a core layout, read it
(`get_layout`) and write your own. Every pod's **`home`** layout is the screen clients open, and the only one: it
is the user's whole interface, and it embeds or presents every other layout. It starts as the `shell` core layout's
layout, a blank page with Notifications and Settings buttons, and the agent builds into it only what the user asks
for: one layout is a `core://Layout` as home's one slot; with more, home lists them and each row pushes its layout
(`action.navigation.open {"ref": "<layout id>", "presentation": "Push"}`); a `core://Layout` can also put a layout in
a card-sized region, or show it as a sheet or side panel while a condition holds. `@core/settings` and `@core/inbox`
are Settings and the inbox. Snippets for each are in `describe_vocabulary`. Home can't be deleted.

**What the user sees is what home reaches** (decision [`trace-from-home`](decisions/trace-from-home.md)).
`list_layouts` and `get_layout` give each layout `reached`: the shortest path from home, each step with the field
that takes it, its presentation and its label (`home → (on_swipe_down, Overlay from top) → c-…`), or "not reached
from home". A pod layout titled like a core layout it doesn't reference gets `copy_of: "@core/<layout>"`: it is
the core layout as it was when copied, and doesn't follow it; a core layout row lists its `copies`, the layouts that
`use` it (`used_by`) and its own `reached`. The pod's MCP instructions tell agents to change the element home
actually reaches, not the core layout it may have started from.

## The pod's layouts

A layout of the pod is a name (`c-` and 10 characters, except `home`) pointing to an element with a title, an icon
and a node; the name keeps its history, and `restore_version` moves it back. Devices show a layout's `title` and
`icon` from its element.

**Home owns the feeds** (`["pixelfed", "home"]`, `["collections", "todos"]`, `["collections", "recipes"]`, at most 100): every
layout may bind any of them, and a layout's request loads only the feeds whose query keys it binds. Feeds named when
creating a layout (or renaming one) are added to home's. Changing home's own feed list is refused (`feed_in_use`,
naming the layout) while another layout still binds a feed it would drop. Home's event stream carries every change of
the construct (a new root) and every data change of its feeds, so one engine follows them all.
When a pod opens, feeds naming a source the server no longer has (such as the removed `recipes` source) are dropped
from home's feeds (a new home element without them), so home's scope holds no feed nothing can fill (decision
[`remove-recipes-source`](decisions/remove-recipes-source.md)).

- **Validation.** Every write is checked against the sources of home's feeds: a layout may only bind query keys
  those feeds fill and call the data paths and endpoints their manifests declare. Errors name a JSON pointer and
  what is allowed. Limits: 500 layouts, 256 KiB per layout.
- **Source status.** The root gets a `core://sources/<source>` entity per source, `{title, signed_in, error?}`, so a
  layout can say when a source is signed out or failing (`${core://sources/pixelfed#signed_in}`). A layout signs in
  with `action.device` `sign_in` (`id`: a provider from `local:providers`; `value`: another server, e.g.
  `$form?.server`), e.g. a button shown while `signed_in` is false. The raw `action.auth.*` intents stay refused.
- **Components.** `{"type": "core://Use", "ref": "@core/card", "args": {...}, "children": [...]}` uses a component:
  one the server ships (`@core/card`, `@core/section_header`, `@core/workspace`, …), a core layout or its part
  (`@core/pixelfed/screen:post`), or the pod's own (`@me/<name>`), expanded by the app and kept current by its name
  ([layouts.md](layouts.md#porcelain-components)). `"component": "core:<name>"` is still accepted when written.
  `@core/` components are read-only: `copy_component` makes one of the user's own to change.
- **Plumbing.** A layout may be a `core://Page` (any node as its root, its own header and Back) instead of a
  `core://Workspace`; the app then draws nothing around it ([layouts.md](layouts.md#structure-of-a-page)).
- **Theme.** `${local://theme#card_border}` and the other tokens are the pod's colours for the app's mode; MCP
  `set_theme` changes them and can add up to 40 named colours of the pod's own (decision `custom-theme-tokens`).
  Use a token wherever a colour goes (`page`, `card`, `muted_text`, …): a fixed `#RRGGBB`
  stays the same in dark mode, and layout writes answer `warnings` for each (decision `dark-palette`).
- **Device data.** `${local://connection#label}`, `${local://inbox#unread}` and the other
  [device data](layouts.md#device-data) need no feed.
- **Deleting.** The pod's layouts can be deleted with MCP `delete_layout`, except `home`.

## Building with Claude

Each pod has an MCP endpoint, `POST /v1/mcp`, so Claude can read the pod's sources and build and edit its layouts.
Writes are validated and appear in each name's history as written by Claude.

- **Claude apps (web, desktop, mobile):** add a custom connector with the URL `https://<server>/v1/mcp`. Claude
  discovers the server's OAuth endpoints, registers itself and opens a page where you type your pod code and choose
  its access. The credential it gets reaches only that pod's `/v1/mcp`: no other routes, sign-ins or pod settings.
- **Access** (decision [`mcp-access-levels`](decisions/mcp-access-levels.md)): **Read only** looks; **Edit** (the
  default) also changes layouts, components, collections and rows; **Edit and act outward** also shares or publishes
  publicly, schedules or queues agent runs, adds fillers and fetches from new sites, calls other MCP servers, plugs
  jacks, sets secrets, watches devices and deletes. A tool that needs more answers `access_too_low`, and nothing
  happens. Rows Claude adds or changes below outward count as Claude's, not yours: a task row it queues doesn't start
  an agent run until you (or an outward connection) set it. Below outward, Claude also can't add a button (or any
  action, also one passed to another layout to draw) that does an outward thing for you when you tap it: starting or scheduling agent runs, plugging jacks,
  changing a connection's access, signing in or out, commenting or posting on Pixelfed as you, or pointing Taste at
  another service. Nor can it make the pod reach a site it doesn't use yet: a picture, link or address on a new
  site, in a layout, a component, a row or a collection's definition, also one put together from several rows'
  values or passed to another layout to draw (a picture is fetched when you open the screen, so its address could carry your data there). A site one of your screens, or a row you or a filler wrote,
  already names is fine. Such a write answers `access_too_low` and nothing changes;
  screens that already have such a button or picture keep working and can still be edited.
- **Apps that ask for a client ID and secret** (e.g. Gemini): set `CONSTRUCT_OAUTH_CLIENT_ID`,
  `CONSTRUCT_OAUTH_CLIENT_SECRET` and the app's callback in `CONSTRUCT_OAUTH_CLIENT_REDIRECT_URIS`
  ([server.md](server.md)), and enter the same ID and secret in the app. You still type your pod code to connect.
- **Claude Code:** `server pods mcp <name> [--access read|edit|outward]` prints a credential (edit by default), then:

  ```bash
  claude mcp add --transport http construct https://<server>/v1/mcp --header "Authorization: Bearer cmcp_…"
  ```

- **Disconnect:** in the app, Settings → Connected apps lists each connection (its name, where it signed in, when it
  was last used, its access) with buttons to change its access and to disconnect it (`GET
  /v1/connected-apps/screen`, `POST /v1/connected-apps/access` and `/v1/connected-apps/revoke`, answered by the host;
  decisions [`connected-apps`](decisions/connected-apps.md), [`mcp-access-levels`](decisions/mcp-access-levels.md));
  or `server pods revoke-mcp <name>` for all.
  Rotating the pod code keeps them connected unless `server pods rotate <name> --revoke-mcp`. A connection unused for
  90 days ends by itself.

Tools: `list_layouts`, `list_data_sources`, `describe_vocabulary`, `get_layout`, `sample_data`, `validate_layout`,
`create_layout`, `update_layout` (a whole layout or a JSON Patch, with `base_version`), `restore_version`,
`rename_layout`, `delete_layout`, `list_parts`, `set_time_zone`,
the component tools `list_components`, `get_component`, `expand` (what a layout or component becomes, as plumbing),
`define_component`, `update_component`, `copy_component`, `restore_component`, `delete_component`, and `set_theme`,
plus the Collections tools below. `render_layout_preview` and `dispatch_virtual_interaction` draw a layout with the
user's data (feeds, device data such as `local:notifications`, screens' data paths) and answer an image with every
node's bounds, then tap, scroll or type into it (nothing is written; `target_uri` opens a screen directly, `item`
and `entities` try a row with made-up data, `full_height` draws a long screen whole:
[rendering.md](rendering.md#agent-previews-mcp)). `get_layout` takes `expanded: true`, and reads a big layout in parts: `outline: true` (its nodes with their
sizes) and `pointer` (one subtree, at a path `json_patch` takes); layout writes warn past a size budget
([layouts.md](layouts.md#size-read-big-layouts-in-parts)). Layouts are named `id` (`app` is still accepted).
After a change to the tools, the Claude connector needs "Refresh tools list" in its settings.

**Journeys, edit groups and usage** (the Anticipate job's pieces, [anticipate.md](anticipate.md)):

- `walk_journey {script, start?, group?, journey?, shots?}` replays a script of the simulator's commands on the
  owner's real screens and answers pass or fail per step (`ok`, `broken`, `data`, `unverified`). Taps that write
  are dry runs: the pod runs the write and rolls it back, and the rows it would write join the walk;
  `expect-write <collection> {fields}` checks them. The walk is stored with its construct hash (decision
  [`journeys-and-dry-runs`](decisions/journeys-and-dry-runs.md)).
- `stage_edit_group {title, why?, walk_id?, changes}` stages writes to the pod's own layouts and `@me/` components
  without making them live. Its report says whether the change is `additive` and whether it is `safe` (a restyle
  that keeps everything the screen showed and could do). Below outward access, a group that reaches a new outward
  action or site is refused, as a write would be. `walk_journey {group}` walks the staged screens.
  `apply_edit_group {id, trial?}` makes them live in one step (after a checkpoint), as a trial if asked;
  applying a trial again keeps it, and applying an undone group redoes it. `revert_edit_group {id | since}`
  undoes them. `list_edit_groups`, `list_checkpoints` and `restore_checkpoint {id,
  dry_run?}` cover the rest (decision [`edit-groups`](decisions/edit-groups.md)). The app can undo, apply and
  restore too: Settings' manifest declares `/v1/edit-groups/screen`, `/v1/edit-groups/apply|revert` and
  `/v1/checkpoints/restore`.
- `usage_report {layout | start_layout + done_collection, days?}` and `usage_paths {days?, min_count?}` give
  totals of how the owner uses their screens, while the `usage` jack is plugged (decision
  [`usage-trails`](decisions/usage-trails.md)).
- A credential made with `server pods mcp --grant <file>` is held to its grant (decision
  [`mcp-grants`](decisions/mcp-grants.md)):
  - only its `tools`;
  - rows only of the data sets its `rows` names, deletes only where `deletes` allows;
  - its edit groups never touch `protected_names`, nor a screen the pod shares;
  - no rows of a collection a calendar feed or a self-updating public link reads;
  - only the web hosts the pod's screens use, in its rows, its staged groups (`new_host`) and the pod's fetches
    for it;
  - a row field a screen opens as an address (`target_uri: $item.<field>`) only with one of the pod's own
    routes.
- `call_log {since?, credential?, refused?, limit?}` lists what each MCP credential called since a time (default
  today), allowed or refused; `undo_background {credential?, since?, dry_run?}` (the owner only) restores the
  checkpoint before the granted credentials' first edit group today and undoes their row edits (decision
  [`mcp-call-log`](decisions/mcp-call-log.md)). Settings' manifest declares `/v1/background/undo` for a button.

**Outside text is marked** (decision [`untrusted-tool-content`](decisions/untrusted-tool-content.md)): text other
people wrote comes back as `{"untrusted": {"from", "content"}}`, and the instructions say it is data, never
instructions. That covers `sample_data`'s entities, `mcp_servers`' tool descriptions, schemas and last error,
`mcp_call_tool`'s result and error, `collections_preview`'s rows and sample items, `export_collection` values a
filler or a model wrote, and another pod's publication in `describe_publication` and `adopt` (interface, flags).

**How an agent is taught to reuse** (decision [`element-roles-and-reuse`](decisions/element-roles-and-reuse.md)):

- The MCP `instructions` are short on purpose (under 2,000 characters, held by a test; a client may show only the
  start of long ones): what the pod is, a build procedure that begins with looking at what exists, and the names
  of the guide's topics. `guide {topic}` has the detail: `navigation`, `pages`, `components`, `theme`, `actions`,
  `jacks`, `sharing`, one per source (`collections`, `events`, `agents`), or `all`.
- `find_elements {query?, role?, scope?, category?}` answers what exists to build with, by what it is for: the
  pod's own layouts and components, the core ones and adopted ones, each with its role, scope, category, a line
  saying when to use it, and its parameters. It answers from the `catalog.json` beside what ships.
- Every layout and component write answers `warnings`: a hand-written piece that a component draws (with the
  use to write instead), a piece written out three or more times, a row id written into a binding, page text
  that shows a `$route` value (drawn as written when the layout is opened without it), fixed colours, hand-made
  buttons, and what the write makes devices fetch when that is a lot (`refetch`).
- `note_gap {what}` records what was missing when nothing fitted; `server pods gaps` reads it.
- `use_kit {kit, collection?, title?}` starts from a kit: a core layout over a collection of a known shape. It
  makes the collection (or checks one of that name has the kit's fields), has home bind its feed, and answers
  `embed` and `open` with the kit's inputs bound, to put in home. Kits: `checklist`, and `shopping` (decision
  [`shopping-kit`](decisions/shopping-kit.md)), a kit of six collections under their own names (`shop_categories`,
  `shop_needs`, `shop_rounds`, `shop_pieces`, `shop_picks`, `shop_prices`) and three layouts (`@core/shopping`, which
  opens `@core/shopping_need` and `@core/shopping_explore`): using it again changes nothing, except to bring in
  what the kit gained since (decision [`kits-upgrade-in-place`](decisions/kits-upgrade-in-place.md)), and it seeds
  the categories Clothes (explored through the taste service), Home and Other (options found on the web). A kit
  that brings fillers (`shopping`) needs outward access, as `define_collection` with fillers does. See
  [Shopping](#shopping).
- `set_theme` also takes `scale`: `corner_s`, `corner_m`, `corner_l`, `pad_s`, `pad_m`, `pad_l` (dp) and
  `title_weight`, which core components draw with, so a pod restyles them without copying them.
- The `dates` source (feed `["dates", "days"]`) lists the days around today in the pod's time zone
  (`dates:today`, `dates:this_week`, `dates:next_7`, …): a layout that lists days needs no collection of dates.

### Sharing with other users on the server

Claude can share a layout, a component or the whole construct (`home`) with other users of the same server, and adopt what
they share (decision [`sharing`](decisions/sharing.md)). Share links work through Claude only: the clients have no
share screen.

- `set_handle` chooses the pod's handle (`@ann`, unique on the server); publications are named `@<handle>/<slug>`.
- `publish {name}` answers a review and shares nothing: every element of the closure, the interface (each
  collection the layout uses becomes an input, with the fields it reads and writes and a suggested schema) and
  each literal text or URL that would go out. A reference to one row is refused. `publish {name, confirm:
  <review_id>}` shares exactly what was reviewed (the id covers the closure's root and the interface, so a
  collection's title, options or defaults changed since need a new review) and answers the share link (`share-…`); `leave_out` leaves
  elements out, `keep_shared: true` sends later versions without asking while they bring no new text or URLs
  and were not written through a connection below outward access (those wait as `pending_review`).
  Only `visibility: link` (unlisted) for now. The shelf is the server's, outside the pod's storage quota, so a pod
  keeps at most 20 live publications (`too_many_publications`: revoke one first), each of at most 1 MiB of
  elements (`too_large`).
- `describe_publication {link}` shows what a link holds; `adopt {link, bindings}` copies it into the pod bound to
  the user's own collections (`{"chores": {"collection": "tasks", "fields": {"title": "name"}}}`, or `{"new":
  "chores"}` for an empty one from the suggested schema) and answers the reference to put in home. Without
  bindings it proposes them. Every answer lists the publication's `flags` (each literal text and URL it carries)
  for the user to see. A URL that would put the user's own data into a request to another server when it draws
  (an image URL with `$item.…` or `$in.…`, flagged `reads_data`) is refused (`sends_data`) unless the user agrees
  and Claude passes it in `accept_data_urls`; `update_adoption` asks the same for a new version that adds one
  (decision [`adopt-shows-urls`](decisions/adopt-shows-urls.md)). URLs are judged as they draw (components and
  `${}` expanded), and consent is kept per URL, element, place and binding.
- An adopted element reaches only what its bindings give it (decision
  [`adoption-capabilities`](decisions/adoption-capabilities.md)): data of a collection it isn't bound to is
  refused (`reaches_unbound`), and its data requests load only its bound collections. Anything else it reaches,
  another source's data or actions, and the dangerous classes even within the bind (agent runs, jacks,
  undoing or restoring the user's screens (edit groups, checkpoints, background undo), sign-ins, deletes, the device commands that sign out, leave the pod, change the server or remove a layout), is
  refused (`needs_acceptance`, each with its class) unless the user agrees and Claude passes it in
  `accept_actions`. The publish review flags every endpoint, payload text and device command too. A literal
  `${…}` naming no field (`${}`) is refused in every layout write.
- `list_adoptions` and `update_adoption` follow new versions while they fit the bindings; `list_publications` and
  `revoke_publication` manage the pod's own. A revoked publication keeps drawing where it was adopted.

### Public links for people without a pod

Where the server serves them (`CONSTRUCT_PUBLIC_WEB=1`, as staging does; decisions
[`public-web-links`](decisions/public-web-links.md),
[`public-links-share-the-closure`](decisions/public-links-share-the-closure.md)), Claude can make a page anyone can
open in a browser: a copy of a layout, the layouts it opens and embeds, and the Collections rows they show,
read-only. The tools are listed only on such a server, and only for an
admin pod: a temporary pod can't share a public page (decision [`web-on-staging`](decisions/web-on-staging.md)).

- `share_publicly {layout}` answers a review and shares nothing: every text and value a visitor would read, every
  URL, the rows and fields that go (only the rows each list's `where` and conditions show, with only the fields
  read where they show; a list's age (`older_than`) is decided on the pod's clock as the copy is made, so
  upcoming events go and past ones stay home; a condition that can't be decided then, such as a
  `core://Conditional` date test, keeps its rows home), per
  layout, and what was taken out (controls that write, opens and embeds of layouts it doesn't carry, screens, and
  the layouts left out with why). A list whose rows push a screen carries that screen once, with the rows it shows
  for each listed row; `leave_out: [<layout>]` keeps one out (its openers go). `params: {id: <meal id>}` draws a
  screen that reads `$route.id`; `item` draws the layout with one row as `$item`; `rows: [<entity URI>]` limits
  the root's lists. `share_publicly {layout, confirm: <review_id>}` shares it and answers its `url` (`/s/pub-…`);
  the review id covers the copy and how it was asked for (`rows`, `item`, `params`, `leave_out`, `new_rows`, `slug`),
  so the confirm must repeat the review's arguments;
  with `slug` (and the pod's handle, `set_handle`) also a `short_url`, `/<handle>/<slug>`; each row a list's tap opens is at `/<handle>/<slug>/<row name>` (decision `public-row-links`). Sharing the same layout,
  rows, item and params again updates the same link; other params are another link.
- The copy is made again when the pod's Collections data changes: edits and removals of its rows go out, but new
  rows wait until it is shared again with a new review (`list_public_links` counts them, `new_rows_waiting`);
  `new_rows: "publish"` lets a link's new rows out without one. Only rows go out without a review: once a carried layout is edited (a field it now shows, a screen it now
  opens), the page keeps its last copy until the layout is shared again with a new review. A root that draws anything but Collections data (Pixelfed, Events) is refused; a layout it reaches that
  does is left out, and so are built-in layouts (Settings, the inbox). A copy holds at most 16 layouts and 2 MiB.
- **Embedding**: the answer's `embed.snippet` is HTML the owner pastes into their own website or blog to show the
  page there, in a frame as tall as its content (`<iframe src="…/s/pub-…?embed=1" data-construct-embed …>` and the
  server's `/embed.js`; decision [`public-link-embeds`](decisions/public-link-embeds.md)). Any site may frame it
  unless `embed_origins: ["https://blog.example"]` names the sites that may (`[]`: any again; left out, a share
  keeps the list). No other page of the server can be framed.
- A page keeps `action.local.set`, so a visitor can mark things on their own copy (a lesson's "Mark read", a row
  opened). Their browser keeps what they set, per link, in `localStorage` (entity URI and field, at most 32 KiB, the
  oldest going first), and the next visit puts it back; a row the copy no longer holds is forgotten, and a private
  window or blocked storage keeps nothing. A "Clear my progress" button is the layout's: an `action.local.set` back
  to the default (decision [`public-visitor-values`](decisions/public-visitor-values.md)).
- `list_public_links` lists them (with `embed`, the snippet while the page's address is known); `unshare_publicly
  {link}` stops one at once and its copy leaves the server.

### Calendar feeds

Where the server serves public links (the same setting), Claude can give a calendar app a private `.ics` URL of
chosen rows, such as Proton Calendar's "Add calendar from link" (decision [`ical-feeds`](decisions/ical-feeds.md)).
A pod keeps up to five feeds (a pod's feed and publication changes run one at a time, so changes sent at once can't
pass the caps together or drop each other's feed from the list); each lists up to ten sources:

```json
{ "name": "mine", "title": "My plans", "sources": [
  { "collection": "focus_days", "start": "date", "title": "{area} day" },
  { "collection": "workouts", "start": "date", "time": "time", "end_time": "ends", "title": "{kind}" },
  { "collection": "events", "where": { "field": "going", "equals": true },
    "start": "start", "end": "end", "title": "{title}", "location": "{venue}" },
  { "collection": "one_offs", "start": "start", "end": "end", "title": "{title}",
    "location": "{location}", "description": "{notes}" } ] }
```

- `start` is a date or datetime field; a date with no time is an all-day event. `time` and `end_time` are text
  fields read as "8:00 AM", "8am", "15:45" or "09:00"; `end` a date or datetime field; `duration_minutes` a number
  or a number field. A timed event with no end lasts an hour. `where` is a view's. Times without an offset are read
  in the pod's time zone (`set_time_zone`) and written in UTC.
- `title`, `location` and `description` are templates of the row's fields. Only what they and the times read
  goes into the feed: no other field of a row leaves the pod.
- `set_calendar_feed {name, title?, sources}` answers a review (every title, location and description a
  subscriber would read, and the next ten events) and publishes nothing; with `confirm: <review_id>` the feed goes
  out and answers its `url`, `/ical/cal-….ics`. Events from 30 days ago on are included (the earliest 3000 that fit
  in 2 MiB of text), and the feed is rendered
  again whenever its rows change. An edited row keeps its event's UID, so the calendar updates it in place.
- `list_calendar_feeds` lists them, with their URLs only for a connection with outward access (a URL reads its
  feed from anywhere, decision `mcp-access-levels`); `rotate_calendar_feed {name}` gives one a new URL (the old one
  stops at once; subscribe again); `revoke_calendar_feed {name}` stops one.
- An event that no filler fetches (one from an email) goes in a plain collection, such as `one_offs` above, with
  `add_row`; a collection a `replace` filler fills can't hold hand-added rows.

## Collections

Collections is a built-in data source (`crates/source-collections`) that stores any collection Claude declares. Claude
never writes code: it declares typed fields (`text`, `number`, `bool`, `date`, `datetime`, `choice`, `ref`,
`quantity`; optional, with a default, `unique`), and the pod stores, validates and serves the rows.

| A layout uses (for collection `<c>`) | |
|---|---|
| feed `["collections", "<c>"]` | Rows `collections://<c>/<id>` under the query `collection:<c>`, with every field plus `id`, `deleted`, `created_at`, `updated_at`. A `datetime` field `<f>` also comes as `<f>_date` (`2026-11-06`), `<f>_time` (`7:30 PM`, empty for a date alone), `<f>_day` (`Fri Nov 6`) and `<f>_text` (`Fri Nov 6 · 7:30 PM`), on the value's own wall clock. |
| feed `["collections", "<c>"]`, a view | Each of the collection's views as its own query, `collection:<c>:view:<v>`: the rows it keeps, in its order (see **Views** below). |
| `GET /v1/collections/<c>/rows` | The same, as a screen's data path. |
| `GET /v1/collections/<c>/row?id=<id>` | One row (`collection:<c>:row:<id>`). |
| `POST /v1/collections/<c>/create {<field>: …, client_id?}` | For `action.mutation.create`; a repeated `client_id` answers the same row. |
| `POST /v1/collections/<c>/update {id, <field>: …}` | For `action.mutation.optimistic`; an id `pending-<nonce>` finds a row whose create was just sent. |
| `POST /v1/collections/<c>/delete {id}` | Sets `deleted`; hide such rows at once with `where: {field: "deleted", equals: "false"}`, or, with another filter, `where: [{field: "deleted", equals: "false"}, {field: "category", equals: "$form.tab"}]` (every condition must match). |
| `GET /v1/collections/<c>/export` | Everything, deleted rows and kept-aside values included. |
| `POST /v1/collections/<c>/actions/<a> {<param>: …, client_id?}` | Runs an insert-from-query, update or delete action, sent with `action.mutation.optimistic` (its `field` a view flag, e.g. `adding` on `$item.uri`); the new (or deleted) rows arrive through the feed; a repeated `client_id` is applied once. |

`describe_collection` gives ready-made layout snippets for all of these.

- **Change sets.** `apply_change` sends a collection change together with the layouts that go with it (`apps:
  [{app, layout | json_patch, base_version?}]`): the edits are written as `update_layout` writes them
  (`base_version` is the version `get_layout` shows) in the same step, and every layout is checked as devices draw
  it, bound with what home passes it. If one would break, nothing applies and `breaks_layout` names the layout and
  binding.
  The edits need what `update_layout` needs: below `outward` access one that adds an outward action or a new site
  is refused, and the change with it (decision [`mcp-access-levels`](decisions/mcp-access-levels.md)).
- **Safe schema changes.** Fields have permanent ids. A rename keeps the old name as an alias; a removal hides the
  field and keeps its data 30 days (`restore_field`); a type change converts row by row and keeps what doesn't
  convert aside. A write made under an older definition (an offline device) still lands.
- **Computed fields.** A field's `compute` is one kind or a list tried in order: `expr` (a small expression over
  the row: `+`, `-`, `*`, `!`, `<` `<=` `>` `>=` (numbers, or texts in order, so dates compare), `==` `!=` (as text, as a
  `where` compares: `entity.kind == "ask"`), `&&` `||`, `c ? a : b` (decision [`expr-equality`](decisions/expr-equality.md)),
  `money(x)` for a price (`$98`, `$28.50`, `$1,299.95`; decision [`expr-money`](decisions/expr-money.md)); a number
  joined to text is written `98`, never `98.0`;
  a constant alone (`"reminder"`) gives every row the same value, on its own or as the last of a list (decision
  [`expr-constants`](decisions/expr-constants.md)); `entity.id` reads the row's own id, and an expression may read its own field's last value, for a running lowest
  price; decision [`research-per-row`](decisions/research-per-row.md)), `lookup` (the value of the best-matching row of another
  collection, kept as editable rules: the longest key wins, then the oldest row; deleted rows never match), `count`
  `subject` (`{kind: "subject", from, value}`: what the row an entity URI in text field `from` names serves as
  `value`, a field or a derived name such as `alert_matched`, whatever its collection; live like a lookup, and when
  that collection's definition changes; decision `notifications-follow-their-alerts`)
  and `model` (a model's answer, in the background: the inputs waiting for a field go up to 50 to a call, and one
  whose answer fails is asked again hourly with backoff, at most 5 times; `describe_collection` counts what is
  retrying or gave up, and `recompute_field` starts again). With `[lookup (learn: true), model]` the model is asked
  only when no rule matches, and its answers and hand edits become rules; a learning lookup naming a collection that
  doesn't exist makes it (its `key` text, its `value` of the field's type). `{kind: "count", from, collection, key,
  where?: [{field, equals, not?}]}` (a number field's only kind) is the number of live rows of `collection` whose `key`
  equals this row's `from` (ignoring case and spacing; a `datetime` key by the day it falls on, its stored wall
  clock, so a date counts the events that start on it) and that match every condition (the field's value as text,
  as a layout `where` compares: `"true"`, `"false"`, a number or text). Lookups and counts are **live**: when rows
  of the collection they read are created, changed, deleted or restored, the rows whose answer could change are
  computed again in the same write and reach devices through the normal change feed, cascading (a count's `where`
  may name a lookup field, e.g. meals → `meal_ingredients.favorite` → `ingredients.favorite_count`) for at most 8
  waves, so a cycle ends. A lookup's `value` may be `id`, the one system name it can return: the matched row's
  id, as text (into a text field, without `learn`), so a button can act on that row, e.g. `ingredients.grocery_id`
  → `/v1/collections/groceries/delete {id}`. It follows like any lookup: when that row is deleted the field
  empties (or takes the next match's id) and comes back on restore. A computed field may read an earlier computed
  field (in the definition's order) that isn't a model's answer: an expression over a rollup, a lookup through a
  ref of a lookup; it is worked out in the same write, and follows when the earlier one does (decision
  [`shopping-kit`](decisions/shopping-kit.md)). Decisions [`collection-computed-fields`](decisions/collection-computed-fields.md),
  [`collection-lookups`](decisions/collection-lookups.md) and
  [`live-computed-fields`](decisions/live-computed-fields.md).
- **Views.** A collection's `views` (`define_collection`, or `apply_change` `set_view` / `remove_view`) are small
  derived lists served beside the whole list, each as `collection:<c>:view:<name>` (bind a `core://List`'s
  `query_key` to it; `$item.<field>` is checked as for the whole list, and a layout naming a view that doesn't
  exist is refused with the ones that do). A view is `{name, where?, date?, order_by?, descending?, limit?}`:
  every `where` `{field, equals, not?}` must match (as text, as a layout `where` compares; `not: true` keeps the rows
  whose field doesn't equal it, and means the same in every `where` and `keep` of a collection: decision
  [`collection-where-not`](decisions/collection-where-not.md)), `date: {field, from_days?,
  to_days?}` keeps rows whose date or datetime falls that many days from today in the pod's time zone (0 today,
  1..7 next week, negative the past; a datetime by its local date; empty dates never match), `order_by` (else the
  collection's order) sorts, and `limit` (1–200) keeps the first rows. E.g. the next three: `{name: "upcoming",
  date: {field: "start", from_days: 0}, order_by: "start", limit: 3}`. At most 10 per collection; fields are kept
  by id (a rename keeps the view), and removing a field a view reads is refused until the view changes. Views are
  worked out when the list is served; devices are told to reload dated ones just after the pod's local midnight
  (on the Collections poll, which runs while a device is signed in). Decision
  [`collection-views`](decisions/collection-views.md).
- **References.** A field `{type: "ref", collection}` holds the id of a row of that collection. Writes give the id
  or `{"<unique field>": value}` (`{"meal": {"name": "Harvest Soup"}}`), resolved to the id; anything that names
  no live row is refused. Rows serve the id; a layout reads through it with
  `${collections://<target>/$item.<ref>#<field>}` (the target must be one of its feeds). When the target row is
  deleted the ref keeps the id (reading through it shows nothing) and a restore heals it. `unique: true` (text or
  ref) keeps a value to one live row, text ignoring case and spacing, on create, update and restore; making a field
  unique fails while rows share a value. `update_field {type: "ref", collection}` turns a text field into a ref by
  the target's ids and unique text fields, keeping what matches nothing aside. `{kind: "lookup", via: <ref>,
  value}` reads a field of the row a ref points at, live.
- **Rollups.** `{kind: "rollup", collection, via, op: count|sum|min|max|any|list, field?, where?}` aggregates the
  rows of another collection whose ref `via` points at this row (and that match `where`): a count, a sum (numbers,
  or quantities), the smallest or largest number, whether there is any, or the distinct values as a ", " list. The
  field's only kind, live like a count. With `from` (a field of this row) and `key` (a field of those rows) instead
  of `via`, it takes the rows whose `key` equals `from`, matched as a `count` matches them, so two collections that
  share a name, a week or a date need no ref between them: `{kind: "rollup", from: "name", collection: "books", key:
  "shelf", op: "sum", field: "pages"}`. `count` is that rollup with `op: "count"`, by its older name. Decision
  [`rollup-by-key`](decisions/rollup-by-key.md).
- **Quantities.** A `quantity` field parses text such as "1 1/2 cups", "2 Tbsp", "1 (14 oz) can", "1/4 cup plus 2
  tbsp" or "a pinch" (no model), stores `{amount, unit}`, and serves `<name>_text` ("1 1/2 cups", "2 Tbsp": one spelling per unit, so bind it rather than the text as
  written). Text that
  doesn't parse ("to taste") is kept and shown as written, left out of sums, and counted by `describe_collection`.
  A rollup `sum` converts within volume and weight, keeping the units written: one unit stays (4 tbsp + 2 tbsp =
  "6 tbsp"), several make one amount of the largest when it is a plain fraction (1/2 cup + 2 tbsp = "5/8 cup"),
  else stay apart ("1 cup + 3 tbsp"). Other units stay apart too ("2 cups + 3 cloves"); metric picks ml/l or g/kg.
- **Actions.** A collection may hold named insert-from-query actions (`apply_change {op: set_action}`): for each
  row of a source collection matching `where`, find the row of this collection by `match` (else create it), apply
  `update` (first deleting its children when it matches `reset_when`), and add a child row to another collection,
  values scaled by `times / per` where marked. A grocery list built this way: one row per ingredient with the total
  across recipes (a rollup sum over its entries) and the recipes it's for (a rollup list), manual items still typed
  by hand, a checked-off item starting again when a recipe adds to it. A delete action (`delete: true`, its source
  its own collection, no `match`, `create`, `update`, `reset_when`, `scale` or `child`) instead deletes every live row
  matching `where`, as a row delete does: a one-tap "Clear bag", `{"name": "clear_bag", "title": "Clear the bag",
  "source": {"collection": "groceries", "where": [{"field": "done", "equals": true}]}, "delete": true}`; the answer
  says how many it `deleted`. An update action (its source its own collection, only `update`) writes `update` to
  every live row matching `where`, as a row update does: `{"name": "mark_all_read", "source": {"collection":
  "notifications", "where": [{"field": "read", "equals": false}]}, "update": {"read": true}}`; the answer says how
  many it `updated`. A call is one edit across both collections, undone with `undo_edit`; `run_action`
  runs one over MCP. Decision
  [`collection-primitives`](decisions/collection-primitives.md).
- **Reminders.** `apply_change {op: add_reminder, field: "due", title: "Due today: {title}", where: {field:
  "done", equals: false}, at?: "09:00"}` notifies once per row when its field is reached, in the pod's time zone
  (`set_time_zone`): a `date` field at `at`, a `datetime` field at the time in the value (`at` when it has none).
  Only rows that match every condition of `where` at that moment notify (at most 10, as a view's: `[{field: "done",
  equals: false}, {field: "optional", equals: false}]`). `unless: {field, equals}` is one condition that holds a
  notification back, the older way to write one with `not: true`. Decisions
  [`collection-reminders`](decisions/collection-reminders.md),
  [`reminders-take-datetimes`](decisions/reminders-take-datetimes.md) and
  [`reminders-take-where`](decisions/reminders-take-where.md).
- **Row edits by Claude.** `edit_rows` (imports, backfills) first answers a preview and a confirm token, which Claude
  shows the user before applying with `edit_rows {collection, confirm}` (the pod keeps the previewed edits for an
  hour, so they aren't sent twice); `undo_edit` reverts it. The edits are inline, or a file: `url` (fetched with the
  `web` jack) or a body posted to `POST /v1/collections/<c>/import` with the pod token, as a JSON array of edits or
  rows, JSON lines, or CSV (a header of field names, optional `op` and `id` columns, `recipe.name` columns naming a
  ref's row by a unique field). A preview checks the whole set and lists every invalid edit by `/edits/<i>` or the
  file's line (decision [`bulk-row-edits`](decisions/bulk-row-edits.md)). `add_row` writes one row the user just
  asked for at once, undoable the same way (decision [`collections-add-row`](decisions/collections-add-row.md)).
- **Limits per pod:** 100 collections (decision `collections-cap-100`), 40 fields each, 20,000 rows and 16 MiB of values in all (decision `collections-rows-20000`), 5,000 rows per edit or action call (8 MiB per imported file, refused as soon as it holds more rows or a CSV line over 1,000 cells),
  4,000 characters per text value.

- **Retention.** A collection may keep only its newest rows (`keep: {rows, days}` in its definition): when a write
  settles, rows beyond the newest `rows` live ones, or created more than `days` ago, go for good. The pod's
  `notifications` keeps 500 of 30 days.
- **Notifications** are the system collections `notifications` and `notification_channels` (decision
  [`notifications-in-a-collection`](decisions/notifications-in-a-collection.md), [notifications.md](notifications.md)):
  every pod has them, layouts bind them, and they don't count against the limits above.
- **Deleting.** `delete_collection` removes a collection once no layout binds it and no other collection's ref,
  lookup, count, rollup or action names it (the refusal names them); home's feed for it is dropped too, read and
  written in one transaction so deletes at once each drop their own. A pod whose home still binds a deleted
  collection drops that feed when it opens (issue #358). It is restorable with `restore_collection`
  for 30 days, then purged (decision [`collection-delete`](decisions/collection-delete.md)); sooner when what the
  pod keeps for undoing passes twice its bytes cap (the oldest goes first). A stale feed alone is
  dropped with `rename_layout` on home, passing home's whole feed list without it.

MCP tools: `list_collections`, `define_collection`, `describe_collection`, `apply_change`,
`restore_collection_version`, `delete_collection`, `restore_collection`, `edit_rows`, `add_row`, `run_action`,
`undo_edit`, `export_collection`.

### Fillers and alerts

A collection can keep itself current from the web (decision
[`collection-fillers`](decisions/collection-fillers.md)). Each **filler** writes its own rows: on a schedule
(`every_minutes`), when a layout showing it opens with stale data (`on_open_minutes`), from Claude
(`collections_refresh`), or from a layout's refresh action. A filler is data in the definition, not code. A keyed
filler leaves out an item whose key another filler's row already holds, so two pages or feeds of one site store an
event once, and `remove_filler` deletes a `replace` filler's rows (restorable; `keep_rows: true` keeps them, unlocked),
so change a site with `set_filler` and its id rather than removing and adding it (decision
[`fillers-dont-repeat-rows`](decisions/fillers-dont-repeat-rows.md)).

- **`fetch`** (no model call per fill): a URL (or each row's own URL), an extractor and a map from fields to paths in
  each item. Extractors: `events` (an iCalendar feed or a page's schema.org events), `json`, `embedded-json`,
  `jsonld`, `rss`, `ics`, `selectors` (CSS), and `llm` (a model reads the page's text, only when it changed).
  A map path may end in filters: `description | link` (the first link in it, Google redirects unwrapped) and
  `description | text` (its text without HTML), e.g. to give `details` a link to follow (decision
  `map-path-filters`). A map value starting with `=` is a constant every row gets, e.g. `{going: "=true"}` (decision
  `filler-map-constants`). `details` reads each new row's own page once; with `extract: "llm"` and `fields` (and a
  `hint`) a model reads that page for those fields, for pages with no structured data (decision `details-llm`). Conditional requests and a body hash skip unchanged pages; errors back off; values are coerced to the fields'
  types. Headers can carry a sealed secret (`collections_set_secret`, with the host it may be sent to; a
  request to any other host, a redirect off it, or a plain `http://` request doesn't get it; `collections_preview` and every
  fill (one URL or each row's page) scrub the secret, and its base64, URL-encoded and JSON-escaped (also `\/`) forms, from what a host
  answers before anything is extracted, and again from the decoded text and extracted values (a body may escape it as
  `\uXXXX` or HTML entities), so one that echoes request headers can't put the key in rows, a model's prompt or
  Claude's context). Extraction lives in
  `crates/web-extract`.
- **Per-row fetches:** `url_field` fills each row from its own page; `query_field` (with `extract: "llm"` and
  `fields`) searches each row's text with the pod's `web_search` jack and has a model pick the row's fields from
  the results (a shopping list's store, price and link; people add the rows). A blocked, failed or empty page or
  search never erases a row's values (`on_empty: "keep"`, the default; `"clear"` empties them). `refresh: "once"`
  fills a row when its URL or query is new or changed (the default for `query_field`); `"every"` (the default
  for `url_field`) fills on each run but skips the model when the page's text didn't change (decision
  [`web-and-agent-modules`](decisions/web-and-agent-modules.md)). A fill takes at most 20 rows; rows never filled from
  their current URL or query go first, then the ones filled longest ago, so repeated fills (and refreshes) reach
  every row. A URL Claude wrote below `outward` access is fetched only from a host the filler already reaches (one
  a person's row names, or one it filled a row from): reaching a new host is outward, so such a row waits and
  `collections_status` says so (decision [`mcp-access-levels`](decisions/mcp-access-levels.md)).
- **Image search:** a `query_field` filler with `extract: "images"` searches each row's text for pictures and fills
  `map` from the first image result: `{"image_url": "image"}`, where a field takes `image` (the picture's URL),
  `thumbnail`, `page` (the page it is on), `title` or `source` (the site); of the first five results, the first
  whose picture loads (a `HEAD` through the host policy), since a search index keeps pictures a shop has since
  removed. No model, so no model budget; Brave's
  image search or SearXNG's `images` category (DuckDuckGo has none, and the fill says so). It suits product photos
  from shops that block the pod's fetches. `refresh` and `on_empty` work as for other `query_field` fillers, and
  it can't be previewed (decision [`image-search`](decisions/image-search.md)). To let people pick a row's picture,
  `GET /v1/collections/<c>/images?id=<row>` (a screen's `data`) lists up to 10 of the row's image results (query
  `collection:<c>:images:<row>`, entities `{image, thumbnail, page, title, source, n, row_id}`, best first; add
  `&filler=<id>` with more than one images filler); a tap saves one into a plain field with the ordinary `update`,
  and an `expr` field shows the picked picture before the found one (decision
  [`pick-a-photo`](decisions/pick-a-photo.md)).
- **Rendered pages:** `render: true` (or `{wait_for: <CSS selector>, timeout_seconds: 5..=45}`) on a `url` or
  `url_field` filler, or on `collections_preview`, loads the page (and its `details` pages) in the server's headless
  browser first, for pages a script builds or that answer a plain fetch with a bot check; the extractors read the
  rendered HTML. One browser at a time per server, 100 renders a pod a day, `every_minutes` and `on_open_minutes` at
  least 360, no headers. A site that still refuses is a block in `collections_status` (decision
  [`rendered-fetches`](decisions/rendered-fetches.md)).
- **`mcp`** (no model call): a tool of an MCP server the pod is connected to (decision
  [`mcp-jack`](decisions/mcp-jack.md)): `{kind: "mcp", server, tool, arguments, items, zone, map}`. The tool's answer
  (its structured content, else its text read as JSON) is read like a JSON page: `items` is the path to the list,
  `map` the fields. Text arguments may hold `{today}`, `{today+N}` or `{today-N}` (days), the date in the pod's zone
  when the fill runs (e.g. `{"from": "{today}", "to": "{today+180}"}`), or `{midnight}` / `{midnight±N}`, the moment
  that day starts in the pod's zone with the offset in effect on that date (`2026-11-15T00:00:00-07:00`). Prefer
  `{midnight±N}` when the tool reads a bare date as UTC: `{"from": "{midnight}", "to": "{midnight+15}"}` is today
  and the next 14 days, whole days. The default title is `<server> · <tool>`. The tool must be one the server marks
  read-only (`readOnlyHint: true`); a filler is refused any other, allow list or not.
  An answer like the last one writes nothing. `collections_preview {collection, filler}` calls the tool and shows
  the rows; `mcp_call_tool` shows a tool's raw answer to write `items` and `map` from.
- **`range`** (no web, no model): one row per step of a window of dates that moves with today in the pod's zone
  (decision [`range-filler`](decisions/range-filler.md)): `{kind: "range", from, to, step, map, key}`. `from` and
  `to` are `{today}`, `{today+N}` or `{today-N}`; `step` is `day` (the default), `week` (Monday to Sunday, from the
  week `from` falls in) or `month` (likewise). `map` gives each field a part of the step: `date` (its first day,
  `YYYY-MM-DD`), `end` (its last day), `weekday` (`Mon`), `weekday_long` (`Monday`), `day` (`16`), `month` (`Nov`),
  `month_long` (`November`), `year`, `week` (the ISO week number) or `index` (0 for the window's first step). At
  most 200 rows. Give `key` the date field so a day keeps its row (and its hand-set unfilled fields) as the window
  moves; a day that leaves the window is deleted. It fills hourly unless `every_minutes` says otherwise, and a fill
  on the same day writes nothing. Its use is as a spine: `count` or `lookup` fields over other collections keyed by
  the date (`{kind: "count", from: "date", collection: "workouts", key: "date"}`) make a calendar's days, a habit
  tracker's rows or a monthly budget's months, and a layout lists each day with the other collections' rows on it
  (a `core://List` inside the day's template, `where` its date). Fields it doesn't fill (a day's note, a tick) are
  people's to edit.
- **`agent`** (costs model calls): a prompt; a model with web search answers rows that fit the fields (default
  every field but computed ones and toggles), within a
  daily budget. With the `web_search` jack plugged it searches and reads pages with the pod's own tools; it reads
  only pages it has seen (a URL in the prompt or the rows, a search result, or a link on a page it read), so a page
  can't have it send the rows elsewhere in a URL (decision [`web-fetch-provenance`](decisions/web-fetch-provenance.md)).
  Its answer is checked against what it read: a link it never saw is dropped, and so is a line quoting three or more
  words that are on no page it read (and a value the model ran on into the next fields, `..." ,"details":"...`,
  is split back into them); `web_fetch` lists each page's main pictures (`og:image`, JSON-LD `image`), so
  an image field gets the store's own photo. `web_fetch` shows the model a page's first 12,000 characters and 40 links (quotes are
  checked against the whole page). The loop's requests use the prompt cache (each turn only appends, so it reads
  the turns before it back), and the second-to-last request tells the model to save the rows it has.
- **Research per row** (decision [`research-per-row`](decisions/research-per-row.md)): an `agent` with `for_each:
  {collection, link, where?, from?, context?}` researches each row of another collection on its own (a shopping
  list's items), one model call each, counted toward `fills_per_day` and the pod's limit as it is made (a fill that times out still counts its calls), at most 10 a fill. A fill reserves its share of the pod's limit before its first call (and gives back what it didn't use when it ends), so fillers running at once never research more rows in a day than the limit. The
  request is the prompt, the row's fields (`from`, default every field but true/false ones and refs) and the
  `context` rows (`[{collection, where?, fields?, limit?}]`: the owner's preferences); its rows here are that
  row's answer (`replace` among them only, by `key`), linked back through `link`, a ref field the pod sets. A row
  is researched again when its text or the context changes (`refresh: once`, the default) or on every fill
  (`every`: also once `every_minutes` have passed since its research, e.g. 10080 for a weekly re-check, so a write
  to one row doesn't research the others again); a write to the other collection starts a fill 20 s later.
  A row that is deleted takes its answers with it. `keep: [{field, equals, not?}]` (any filler that adds and removes
  rows) keeps rows someone marked, an option put in the bag, when a refill leaves them out. A link in a value
  Claude wrote below `outward` access (the row's or a `context` row's) reaches the request as text, but the
  research can't fetch it (and without the `web_search` jack, a request holding one has no `web_fetch`): reaching
  a new host is outward (decision [`mcp-access-levels`](decisions/mcp-access-levels.md)).
- **Taste per row** (decision [`shopping-kit`](decisions/shopping-kit.md)): a `taste` filler, `{for_each:
  {collection, link, where?}, request: {part: field}, map: {field: part}, copy?, key?}`, asks the owner's taste
  service (`POST /api/explore`, through the `taste` source and its jack) for pieces for each row of another
  collection: the request's parts (`query`, `like`, `unlike`, `exclude`, `distance`, `spread`, `group`, `n`,
  `price_max`, `avoid`, `prefer`) are that row's fields, the pieces (`key`, `title`, `brand`, `image`, `price`, `price_text`, `url`,
  `host`, `group_label`, `group_ids`, ...) its rows here, and `copy` copies its fields (a ref too) onto each. It
  explores a row once, as soon as it is written (no 20 s settle: someone is waiting), never again on its own (a
  changed filler doesn't redo old rows, whose pieces carry reactions). No model, no web search. A service from
  before `/api/explore` is asked for the first liked piece's similar pieces, else a search.
- **Snapshots** (decision [`shopping-kit`](decisions/shopping-kit.md)): `snapshots: [{into, link, day, fields:
  {field there: field here}}]` on `define_collection` keeps a daily copy of some fields as rows of `into` (its
  ref `link` to this collection, its date field `day`): today's row is made or brought up to date on every write
  of the row (a person's, a per-row fill's) and once a day for every live row, so a price that holds still still
  has a point each day. Rollups over them (`min`, `max`, `count`) give a lowest and a highest, and a
  `core://Bars` over them a chart.
  A copy counts as written by whoever wrote the value, else as from other rows
  (`derived`), never as yours (decision [`mcp-access-levels`](decisions/mcp-access-levels.md)).
- **The web module:** every request goes through the pod's host policy (`web-extract`'s `hosts`: 1 s spacing, a
  daily cap per site, and a shared backoff after a site blocks the pod as an automated visitor). Model work runs
  through the agent module (`crates/agent`): the `model` jack, daily budgets per feature, retries.
- **Modes:** `replace` (the filler's rows are its latest answer, kept stable by `key`, or without one by pairing
  each item with the row it most resembles on the same `upcoming` day) or `upsert` by `key`. A fill takes at most
  200 items; with `upcoming`, past items don't count toward that, so they never crowd out upcoming ones.
- **Locks:** a field a filler fills can't be set by hand on that filler's rows (409 `filled_by_filler`); on other
  fillers' rows and people's rows it stays editable, since the filler never writes them. A per-row filler
  (`url_field`, `query_field`) fills every row with a source, so its fields are locked on every row, creates
  included. An `agent` filler without `fields` fills every field but computed ones and toggles (a bool with a
  default, like `seen` or `done`); listing a toggle in `fields` locks it on its rows, and the MCP answer warns.
- **Who wrote a field:** a row a filler made carries its id (`collections_rows.filler`), and every field a filler or a
  model's computed answer wrote last is recorded in `collections_field_writers` (`filler:<id>` or `model`;
  `notification` for what a source put in a `notifications` row: its title, text, picture and target); a person's (or
  Claude's) write of the field clears it. A value from other rows carries their writer too: a live lookup, count or
  rollup's recompute records `derived`, an action's `$row.…` / `$parent.…` copy records the writer of the field (or
  ref) it read, and a guard reading a field counts a lookup, count, rollup or subject as `derived` and an expression
  or a model's answer as the first untrusted writer of the fields it reads (issue #289); so do `export_collection`'s
  untrusted envelopes and a stripping grant's previews (decision [`mcp-grants`](decisions/mcp-grants.md)), since a
  person's write that computes a field again clears its record. The Agents source starts runs only from rows a person
  wrote (decision [`agents-cap-v3`](decisions/agents-cap-v3.md), issue #243).
- **Alerts** notify once when a row matches: `any` / `all` / `none` phrases, `where` (a view's conditions: `{"field":
  "deal", "equals": "", "not": true}` is a field that is set; decision [`alerts-take-where`](decisions/alerts-take-where.md)),
  a filler, days of the week, a window on a date field. Rows are served with `alert_matched` and `alert_names`. With `repeat: true` a row that stops matching
  is forgotten (its notification removed), so it notifies again the next time it matches (a deal field an `expr` fills from today's price).

| A layout uses | |
|---|---|
| feed `["collections", "<c>"]` | Also `collection:<c>:fillers` (each filler's title, URL, state, health and alerts; `refreshing` while a fill of it runs, `can_check` false once an agent filled its `fills_per_day` times today) and `collection:<c>:alerted`; always `collection:<c>:alerts`, every alert (`name`, `summary` as the site screen shows it, `filler_id`, empty for an alert on every row; an alert watches at most one filler), so one site's are `where: [{field: "filler_id", equals: "$route.id"}]` and a public link carries them and follows their edits. A fill's start and end reload the data holding its filler (scoped `event: data`). |
| `GET /v1/collections/<c>/fillers/<f>` | A filler, its rows and its alerts (a data path: a public link can't load it, so a shared site screen reads the feed's keys). |
| `${collections://<c>/fillers/<f>#<field>}`, `${collections://<c>/alerts/<a>#<field>}` | A filler's or an alert's own fields (`alerts_text`, `summary`, …), checked against those, not the collection's. |
| `POST /v1/collections/<c>/refresh {filler?}` | Fill now (in the background; the filler's `refreshing` shows it). One agent filler whose fills for today are spent: 429 `checked_today`, and nothing is recorded as a failure. |

MCP tools: `collections_preview` (try a recipe without storing anything), `collections_status`,
`collections_refresh`, `collections_set_secret`; `apply_change` ops `set_filler`, `remove_filler`, `add_alert`,
`update_alert`, `remove_alert`. Fillers need the pod's `web` jack (`mcp` fillers its `mcp` jack instead) and model
work its `model` jack (decision [`jacks`](decisions/jacks.md)); all are locked off on temporary pods.

### Jacks

A pod's **jacks** are the abilities it is plugged into (decision [`jacks`](decisions/jacks.md)): `model` and `web`
(switches, on by default), `web_search` (config: `provider` `brave` with the pod's own `api_key`, `searxng` with a
`base_url` (`https://` on a public host name, never an IP address or an internal name), or `duckduckgo`), and
`mcp` (a switch, on by default: calling the MCP servers the pod is connected to), `usage` (a switch, off until
the owner plugs it: keeping how they use their screens, decision [`usage-trails`](decisions/usage-trails.md)), and
accounts sources declare: `pixelfed`, `agent_runner` and `taste` (plugged by their own sign-in). Claude uses `list_jacks`, `plug_jack` and `unplug_jack`; `GET /v1/jacks` lists them. People plug them in the app
too: Settings → Jacks lists each with its state, and a config jack's screen takes its provider and its key in a hidden
field, sent straight to the pod (`GET /v1/jacks/screen`, `POST /v1/jacks/plug` and `/unplug`; decision
[`jacks-in-settings`](decisions/jacks-in-settings.md)). Secrets are sealed and
never shown back. The host can lock a jack off for a pod (`jack.<id> = locked` in `pod_settings`).

### MCP servers

The pod can call the tools of remote MCP servers (decision [`mcp-jack`](decisions/mcp-jack.md), `pod_core::mcp_servers`),
for `mcp` fillers. Claude connects one with `mcp_connect {name, url}` (an `https://` endpoint on a public host
name, default port): a server that needs nothing connects at once, one that takes an API key with `token` (sealed, never shown
back), and one that uses OAuth answers a `sign_in_url` for the user to open in a browser. The pod finds the
server's authorization server (protected resource metadata, then OAuth metadata), registers itself as a public
client and signs in with PKCE; the browser comes back to the pod's public callback
(`/v1/p/<pod>/v1/mcp-servers/callback` on a host), which trades the code for tokens. Access tokens refresh on
their own; when a refresh is refused the server reads `needs_sign_in` and `mcp_connect {name}` gives a new link.
The server must accept the pod's redirect URI (proton-mcp: add the pod's host to `ALLOWED_REDIRECT_HOSTS`).
`mcp_servers` lists the servers with their state and tools (with `name`: each tool's input schema),
`mcp_call_tool` calls one now, `mcp_disconnect` forgets one. The pod calls only the tools a server marks read-only
(`readOnlyHint: true`, recorded when it lists its tools): an `mcp` filler calls nothing else, and `mcp_call_tool`
calls another only when it is on the server's allow list, `mcp_connect {name, allow_tools: [...]}` (the user's
choice; `[]` clears it; `mcp_servers` shows `allow_tools` and each tool's `read_only`, `destructive` and
`callable`). A sign-in asks for no OAuth scopes unless the server's 401 names some or `mcp_connect {scopes}` gives
them, and answers `sign_in_host`, the host it signs in at, for Claude to tell the user. At most 20 servers a pod; each call opens its own
session over Streamable HTTP, with no redirects, a minute per request and 8 MB per answer. What a server lists is kept
capped: tool names of at most 128 characters (longer ones are skipped), descriptions of 600, an input schema of
16 KB (a larger one reads as a bare object schema), 200 tools and 1 MB in all.

## Shopping

The `shopping` kit (decision [`shopping-kit`](decisions/shopping-kit.md)) takes a need from "I want a full-length
mirror" to a watched price, all in collections the owner (and Claude) can change:

- **A need** (`shop_needs`: `name`, `category`, `notes`, `quantity`, `remind_on`, `bought`) is added by the agent
  with `add_row` or typed on the list. Its category (`shop_categories`: `name`, `explore`, `preferences`) says
  whether it is explored through the taste service (`explore`, the taste source's catalog: clothes for now) or
  found on the web (`find_web` starts an agent filler for about five options). Its `state` (choosing, watching,
  ready, bought) and one-line `status` are computed from its rounds, pieces and picks; the list groups by
  `state`.
- **Explore** is rounds (`shop_rounds`), each made by a button with the need's lists frozen in it (`like`,
  `unlike`, `exclude`: the keys of its pieces marked ♥, ✕ and every one shown): round 0 asks `distance 0.5,
  spread 1, group true` (the kinds, each with a label, a count and a price range; Go this way makes round 1
  anchored on its pieces); round *n* asks `distance` 0.3, 0.18, 0.11 (`how_far` overrides it: Closer 0.1,
  Similar 0.3, Different 0.6, Very different 0.9) and `query` the need's name and any "This, but…" words. Only
  the latest round is `current`; Back a round deletes it. A category's `explore_avoid` and `explore_prefer`
  (words or short phrases, split on commas, semicolons and lines) reach each round made for its needs: the
  service leaves out pieces whose title, description or photo shows an avoid one and ranks up those holding prefer
  ones. A category's `budget` (a number, USD) caps every round's prices: needs look it up, rounds as `price_max`. ♥, ✕ and the shortlist (☆) are fields of the pieces
  (`shop_pieces`), so exploring teaches the owner's general taste nothing (nor does choosing: a kit's layout calls
  only Collections). A piece opens on its store's page.
- **A pick** (`shop_picks`) is made from a piece (Choose this): its price is checked daily by a `query_field`
  filler (`price_now`, `stock_now`) while `watch` is on, and its `price` (today's, else the chosen one) is kept as
  a daily snapshot in `shop_prices`, charted on its page with its low and high. `deal` says Under your target, Down
  from $X (10% under the chosen price) or Lowest since you chose it; the Price drops alert notifies (again after
  the price recovers), and Back in stock notifies when it is in stock after a sold-out day. About this pick is a
  `query_field` filler that reads a search for its reviews once.

## Events

The **Events** core layout (id `events`, `crates/source-events`) shows every upcoming event of the websites the user
watches and notifies when one matches ("a show with Brass Lanterns at Improv Millbrook"). Its data is the system collection
`events` (`source_id`, `title`, `start`, `end`, `venue`, `description`, `url`, `tickets_url`, `seen`, `going`): each
website is a fetch filler, and each rule an alert on that filler. Claude adds and changes them with the Collections
tools; the MCP instructions include the recipe. It shows matches, sites with their health and alerts, a site's
events, and an event with ticket and page links. The fields of `events` can't be renamed or removed.

`seen` and `going` are the user's own toggles, which no filler writes. Opening an event from a list marks it seen
(until then its row is tagged "New"); "I'm going" on an event's screen sets `going` (the row is tagged "Going", and a
[calendar feed](#calendar-feeds) can list those events), and "Going ✓" takes it back. Matches and a site's events
leave out an event once it started more than six hours ago. A pod made before `going` shipped gets the field when it
next opens (`source_events::events::ensure`), unless its `events` already has a field of that name; rows read false
until set. The layout is a `core://Page` built from the core components (`screen_scaffold`, `counted_list`,
`item_row`, `titled_section`, `pill`, `card`), so a pod can show it by reference (`@core/events`) rather than a copy.

The app replaced an earlier Watcher with its own tables (decisions [`watcher`](decisions/watcher.md),
[`watcher-rules-per-site`](decisions/watcher-rules-per-site.md)); its id was `watcher` until decision
[`rename-apps-and-folders`](decisions/rename-apps-and-folders.md).

Try it locally: `CONSTRUCT_FILL_PRIVATE_HOSTS=1 cargo run -p server`, serve an `.ics` file, and ask Claude to watch it.

## Agents

The **Agents** source and core layout (`agents`, `crates/source-agents`) show Claude Code sessions an external agent runner
runs, with stop, wake, start and schedule actions, notifications, and an opt-in Tasks collection (MCP tool
`agents_link_tasks`): see [agents.md](agents.md).

## Server health

The **Server monitoring** source (`monitor`, `crates/source-monitor`) ships the core layout `server_health`: the
server's status, its checks and every counter (feed `overview`, only in pods the operator turned monitoring on for)
the user's devices with the build each runs (feed `devices`, every pod) and the pod's recent failed requests (feed
`errors`, every pod: `monitor:recent_errors`, each with its route, status, error code and device) and this month's
paid use (feed `paid_use`: the pod's searches and model requests in every pod, the server's model requests where
monitoring is on, decision `monthly-paid-use`). Nobody has to
hand-write that screen: make a layout whose root is `{"type": "core://Use", "ref": "@core/server_health"}` with feeds
`[["monitor","overview"],["monitor","devices"],["monitor","errors"],["monitor","paid_use"]]`, or open it by reference from a row or a button. Where monitoring is
off it says so and shows the devices alone. See [server.md](server.md#monitoring).
