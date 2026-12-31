//! The Collections data source (decision `collections`, issue #54): data a
//! user's custom apps store in the pod itself, such as a todo list.
//!
//! Claude never writes a data source. It *declares* data over MCP: a
//! collection is a name and typed fields (`todos {title: text, done: bool,
//! due: date?}`), and this one built-in source stores and serves any
//! collection the same way. There is no stored code: no triggers or upstream
//! calls. A collection may have reminders ([`remind`], decision
//! `collection-reminders`): rules that notify when a row's date is reached.
//! A field may be computed from the row's other fields ([`compute`],
//! decision `collection-computed-fields`): by a small expression, by rules
//! kept in another collection ([`lookup`], decision `collection-lookups`),
//! or by a model's answer to a prompt about them, tried in order. A
//! collection may have a filler ([`filler`], [`fill`], decision
//! `collection-fillers`) that keeps its rows current from the web: a
//! declarative fetch recipe or an agent with web search.
//!
//! What layouts use (the same for every collection `<c>`):
//!
//! | | |
//! |---|---|
//! | feed `["collections", "<c>"]` | its rows under `collection:<c>` |
//! | `GET /v1/collections/<c>/rows` | the same, as a data path |
//! | `POST /v1/collections/<c>/create {<field>: value, client_id?}` | a new row (`action.mutation.create`; a repeated `client_id` answers the same row) |
//! | `POST /v1/collections/<c>/update {id, <field>: value, deleted?}` | change fields (`action.mutation.optimistic`) |
//! | `POST /v1/collections/<c>/delete {id}` | delete a row (soft: restorable for 30 days) |
//! | `GET /v1/collections/<c>/export` | everything, for keeping a copy |
//! | `POST /v1/collections/<c>/refresh {filler?}` | fill a filled collection now (in the background; one filler or every one) |
//! | `GET /v1/collections/<c>/fillers/<f>` | one filler's screen: `collection:<c>:filler:<f>` (itself), `…:rows`, `…:alerts` |
//! | `GET /v1/collections/<c>/row?id=<id>` | one row as a one-item list `collection:<c>:row:<id>` |
//! | `POST /v1/collections/<c>/actions/<a> {<param>: value, client_id?}` | run an insert-from-query action ([`actions`]) as one undoable edit |
//! | `POST /v1/collections/<c>/import?format=&note=` (a JSON, JSON lines or CSV file) | preview its row edits ([`import`]) and keep them for `edit_rows {collection, confirm}`; changes nothing |
//!
//! With fillers, the feed also fills `collection:<c>:fillers` (each filler's
//! title, URL and health); with alerts, `collection:<c>:alerted` (the rows
//! an alert matches); and always `collection:<c>:alerts`, every alert
//! (name, summary, `filler_id`), so a public link can show them.
//!
//! Rows are entities `collections://<c>/<id>` with every field by name,
//! plus `id`, `deleted` (always `false` when served: a layout's list hides
//! a row at once with `where: {field: "deleted", equals: "false"}` while
//! the delete is on its way), `created_at` and `updated_at`.
//!
//! Writes are lenient across definition versions: a name resolves through
//! aliases (old names), a removed field's value is ignored, and only a
//! value of the wrong type is refused, so a todo typed offline before a
//! change still arrives. The MCP tools ([`mcp`]) define and change
//! collections (atomically with the apps that show them) and edit rows.

pub mod actions;
pub mod agent;
pub mod alerts;
pub mod bindings;
pub mod calendar;
pub mod changes;
pub mod compute;
pub mod db;
pub mod explore;
pub mod expr;
pub mod fill;
pub mod filler;
pub mod follow;
pub mod images;
pub mod import;
pub mod inbox;
pub mod kits;
pub mod lookup;
mod mcp;
pub mod model;
pub mod quantity;
pub mod refs;
pub mod remind;
pub mod share;
pub mod snapshots;
pub mod subject;
#[cfg(any(test, feature = "test-seed"))]
pub mod test_seed;
pub mod views;

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use pod_core::layouts::LayoutSource;
use pod_core::store::{Step, Store};
use pod_core::validate::LayoutError;
use pod_core::{
    BoxFuture, Catalog, CoreLayoutInfo, EntityDoc, FeedSpec, Hydration, PathSpec, Pod, PollCtx,
    PollOutcome, RequestCtx, Source, SourceManifest,
};
use protocol::NotificationChannel;
use serde_json::{Map, Value, json};

use crate::db::Row;
use crate::model::{Definition, Write};

/// The adapter name: the prefix of its tables and routes, and the source id.
pub const NAME: &str = "collections";

/// Removed fields, deleted rows, values kept aside and undo records are
/// kept this long, then purged.
pub const KEEP_SECS: i64 = 30 * 86_400;

/// Limits per pod (temporary pods get the same).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    /// Collections.
    pub collections: usize,
    /// Live fields per collection.
    pub fields: usize,
    /// Live rows across the pod's collections.
    pub rows: usize,
    /// Bytes of the live rows' values across the pod.
    pub bytes: usize,
    /// Rows one `edit_rows` may touch.
    pub edit_rows: usize,
    /// Characters of one text value.
    pub text_chars: usize,
    /// Rows one fill may write.
    pub fill_items: usize,
    /// Pages one `url_field` fill fetches.
    pub fill_urls: usize,
    /// Agent fills per day across the pod (the operator's ceiling; one
    /// filler's `fills_per_day` is at most this).
    pub agent_fills_per_day: u32,
}

impl Default for Caps {
    fn default() -> Self {
        Self {
            collections: 100,
            fields: 40,
            rows: 20_000,
            bytes: 16 * 1024 * 1024,
            // One import's preview is kept in memory for an hour; a larger
            // import is several calls.
            edit_rows: 5_000,
            text_chars: 4_000,
            fill_items: 200,
            fill_urls: 20,
            agent_fills_per_day: 20,
        }
    }
}

/// What layouts may use of Collections. The routes and query keys name the
/// collection; the capability check covers every collection, and the
/// adapter's own check ([`Source::check_custom_layout`]) that the
/// collection exists and has the fields a layout binds.
pub const MANIFEST: SourceManifest = SourceManifest {
    title: "Collections",
    sign_in: None,
    entity_schemes: &["collections"],
    feeds: &[FeedSpec {
        name: "{collection}",
        query_keys: &[
            "collection:{collection}",
            "collection:{collection}:fillers",
            "collection:{collection}:alerted",
            "collection:{collection}:alerts",
            "collection:{collection}:view:{view}",
        ],
        doc: "The rows of one collection, in its order (list the collection's name as the feed: [\"collections\", \"todos\"]); each of its views (define_collection views, apply_change set_view) as collection:<name>:view:<view>, the rows it keeps in its order; its fillers as collection:<name>:fillers and its alerts as collection:<name>:alerts (each alert's name, summary and filler_id: one site's with where: [{field: \"filler_id\", equals: \"$route.id\"}]; a public link carries them).",
    }],
    data_paths: &[
        PathSpec {
            pattern: "/v1/collections/{collection}/rows",
            query_keys: &[
                "collection:{collection}",
                "collection:{collection}:fillers",
                "collection:{collection}:alerted",
                "collection:{collection}:alerts",
                "collection:{collection}:view:{view}",
            ],
            doc: "The rows of one collection (for a screen's data), with its views.",
        },
        PathSpec {
            pattern: "/v1/collections/{collection}/fillers/{filler}",
            query_keys: &[
                "collection:{collection}:filler:{filler}",
                "collection:{collection}:filler:{filler}:rows",
                "collection:{collection}:filler:{filler}:alerts",
            ],
            doc: "One filler (a site) as a one-item list with its health, its rows and its alerts.",
        },
        PathSpec {
            pattern: "/v1/collections/{collection}/row?id={id}",
            query_keys: &["collection:{collection}:row:{id}"],
            doc: "One row as a one-item list (a row's own screen).",
        },
        PathSpec {
            pattern: "/v1/collections/{collection}/images?id={id}",
            query_keys: &["collection:{collection}:images:{id}"],
            doc: "A row's image results (decision pick-a-photo): up to 10 pictures the collection's images filler finds for the row's query, best first, each {image, thumbnail, page, title, source, n, row_id}; a picked one is saved with an ordinary update (e.g. payload {id: \"$item.row_id\", my_photo: \"$item.image\"}). Add &filler=<id> when the collection has more than one images filler.",
        },
    ],
    actions: &[
        PathSpec {
            pattern: "/v1/collections/{collection}/create",
            query_keys: &[],
            doc: "Add a row: payload {<field>: value, client_id: \"$nonce\"} (action.mutation.create).",
        },
        PathSpec {
            pattern: "/v1/collections/{collection}/update",
            query_keys: &[],
            doc: "Change a row's fields: payload {id: \"$item.id\", <field>: \"$value\"} (action.mutation.optimistic).",
        },
        PathSpec {
            pattern: "/v1/collections/{collection}/delete",
            query_keys: &[],
            doc: "Delete a row: payload {id: \"$item.id\"}, as a mutation of field \"deleted\" to true (hide it with the List's where: {field: \"deleted\", equals: \"false\"}).",
        },
        PathSpec {
            pattern: "/v1/collections/{collection}/actions/{action}",
            query_keys: &[],
            doc: "Run an insert-from-query action of the collection (describe_collection lists them): payload {<param>: value, client_id: \"$nonce\"}, sent with action.mutation.optimistic (entity_uri and field: any view flag, e.g. \"$item.uri\" and \"adding\"); the rows arrive through the feed.",
        },
        PathSpec {
            pattern: "/v1/collections/{collection}/refresh",
            query_keys: &[],
            doc: "Fill a collection's fillers now (a \"Refresh\" button): payload {} for every filler or {filler: id} for one; the rows update when the fill ends.",
        },
    ],
    // What the MCP tools add_row, edit_rows and run_action already do.
    mcp_actions: &[
        "/v1/collections/{collection}/create",
        "/v1/collections/{collection}/update",
        "/v1/collections/{collection}/delete",
        "/v1/collections/{collection}/actions/{action}",
    ],
    entities: &[EntityDoc {
        uri: "collections://{collection}/{id}",
        doc: "A row of a collection: every field by name (see describe_collection), and the system fields; a ref field holds the id of the row it points at (read through it with ${collections://<target>/$item.<ref>#<field>}); a quantity field also as <name>_text (1 1/2 cups); a datetime field also as <name>_date (YYYY-MM-DD), <name>_time (7:30 PM) and <name>_text (Fri Nov 6 · 7:30 PM); with fillers filler_id and filler_title; with alerts alert_matched and alert_names. A filler is collections://{collection}/fillers/{id} (title, kind, url, state, detail, failing, alerts_text; refreshing: a fill of it is running, and clients are told when one starts and ends; can_check: false once an agent filled its fills_per_day times today, when POST /v1/collections/{collection}/refresh {filler} answers 429 checked_today), an alert collections://{collection}/alerts/{id} (name, summary, filler_id), listed under collection:{collection}:alerts.",
        fields: &[
            (
                "id",
                "the row id (a pending create's is \"pending-<nonce>\")",
            ),
            (
                "deleted",
                "always false when served; set to true by a delete",
            ),
            ("created_at", "RFC 3339"),
            ("updated_at", "RFC 3339"),
            (
                "<field>",
                "each field of the collection, by its name (and old names)",
            ),
        ],
    }],
    dev: false,
};

/// The Collections adapter: no apps of its own; custom apps use it.
#[derive(Debug)]
pub struct CollectionsAdapter {
    caps: Caps,
    /// What answers `model`-computed fields (none: they keep their
    /// default).
    model: Option<Arc<dyn compute::FieldModel>>,
    /// What answers `agent` fillers (none: they report themselves
    /// unavailable).
    agent: Option<Arc<dyn agent::FillAgent>>,
    /// What answers `taste` fillers (none: they report the taste source
    /// missing).
    explorer: Option<Arc<dyn explore::Explorer>>,
    /// Fetch fillers may read private hosts (tests; the server sets it from
    /// `CONSTRUCT_FILL_PRIVATE_HOSTS=1`).
    allow_private_hosts: bool,
    fetch_client: pod_core::net::OutboundClient,
    /// For fetches that carry a secret: redirects stay on the same host,
    /// since a custom header (unlike `Authorization`) would follow them.
    secret_fetch_client: pod_core::net::OutboundClient,
    /// The server's headless browser for rendered fillers (none: they
    /// report it).
    browser: Option<Arc<web_extract::render::Browser>>,
}

impl Default for CollectionsAdapter {
    fn default() -> Self {
        Self {
            caps: Caps::default(),
            model: None,
            agent: None,
            explorer: None,
            allow_private_hosts: false,
            fetch_client: fetch_client(false, false),
            secret_fetch_client: fetch_client(false, true),
            browser: None,
        }
    }
}

/// The HTTP client of fetch fillers: public hosts only unless allowed.
/// `same_host`: follow redirects only on the first request's host (for
/// requests that carry a secret header).
fn fetch_client(allow_private: bool, same_host: bool) -> pod_core::net::OutboundClient {
    let b = pod_core::net::OutboundClient::builder(web_extract::fetch::FETCH_TIMEOUT)
        .private(allow_private)
        .web()
        .body_cap(web_extract::fetch::MAX_BODY);
    let b = if same_host {
        b.redirect_if(|target, previous| {
            let first = previous.first().and_then(|u| u.host_str());
            if first != target.host_str() {
                tracing::warn!(
                    "a redirect to another host was not followed: the request carries a secret"
                );
                return false;
            }
            true
        })
    } else {
        b
    };
    b.build()
}

impl CollectionsAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    /// With `agent` answering `agent` fillers
    /// ([`agent::MessagesAgent::from_env`] in the server; a fake in tests).
    pub fn with_agent(mut self, agent: Option<Arc<dyn agent::FillAgent>>) -> Self {
        self.agent = agent;
        self
    }

    /// With `explorer` answering `taste` fillers (the `taste` source's, in
    /// the server; a fake in tests).
    pub fn with_explorer(mut self, explorer: Option<Arc<dyn explore::Explorer>>) -> Self {
        self.explorer = explorer;
        self
    }

    pub fn explorer(&self) -> Option<&Arc<dyn explore::Explorer>> {
        self.explorer.as_ref()
    }

    /// Let fetch fillers read private hosts (tests, or the operator's
    /// `CONSTRUCT_FILL_PRIVATE_HOSTS=1`).
    pub fn with_private_hosts(mut self, allow: bool) -> Self {
        self.allow_private_hosts = allow;
        self.fetch_client = fetch_client(allow, false);
        self.secret_fetch_client = fetch_client(allow, true);
        self
    }

    /// With `browser` rendering fillers' pages (`render`;
    /// [`web_extract::render::Browser::from_env`] in the server).
    pub fn with_browser(mut self, browser: Option<web_extract::render::Browser>) -> Self {
        self.browser = browser.map(Arc::new);
        self
    }

    pub fn browser(&self) -> Option<&web_extract::render::Browser> {
        self.browser.as_deref()
    }

    pub fn allow_private_hosts(&self) -> bool {
        self.allow_private_hosts
    }

    pub fn fetch_client(&self) -> &pod_core::net::OutboundClient {
        &self.fetch_client
    }

    /// The client for a request that carries a secret header: redirects
    /// stay on the host the secret is bound to.
    pub fn secret_fetch_client(&self) -> &pod_core::net::OutboundClient {
        &self.secret_fetch_client
    }

    pub fn agent(&self) -> Option<&Arc<dyn agent::FillAgent>> {
        self.agent.as_ref()
    }

    /// With other limits (tests).
    pub fn with_caps(caps: Caps) -> Self {
        Self {
            caps,
            ..Self::default()
        }
    }

    /// With `model` answering `model`-computed fields
    /// ([`compute::MessagesModel::from_env`] in the server; a fake in tests).
    pub fn with_model(mut self, model: Option<Arc<dyn compute::FieldModel>>) -> Self {
        self.model = model;
        self
    }

    pub fn caps(&self) -> Caps {
        self.caps
    }
}

/// The adapter of `pod` (it is always there when its routes run).
fn adapter(pod: &Pod) -> &CollectionsAdapter {
    pod.adapter::<CollectionsAdapter>()
        .expect("the pod has the Collections adapter")
}

impl Source for CollectionsAdapter {
    fn name(&self) -> &'static str {
        NAME
    }

    /// A feed names a collection; a deleted one's feed leaves home when the
    /// pod opens (issue #358).
    fn has_feed(&self, conn: &rusqlite::Connection, feed: &str) -> bool {
        !matches!(db::latest_def(conn, feed), Ok(None))
    }

    fn core_layouts(&self) -> Vec<CoreLayoutInfo> {
        kits::layouts()
    }

    fn layout_files(&self) -> &'static [LayoutSource] {
        kits::layout_files()
    }

    fn element_catalog(&self) -> &'static str {
        include_str!("../catalog.json")
    }

    fn router(&self) -> Router<Pod> {
        Router::new()
            .route("/v1/collections/{collection}/rows", get(rows_route))
            .route("/v1/collections/{collection}/create", post(create_route))
            .route("/v1/collections/{collection}/update", post(update_route))
            .route("/v1/collections/{collection}/delete", post(delete_route))
            .route("/v1/collections/{collection}/export", get(export_route))
            .route("/v1/collections/{collection}/refresh", post(refresh_route))
            .route(
                "/v1/collections/{collection}/fillers/{filler}",
                get(filler_route),
            )
            .route("/v1/collections/{collection}/row", get(row_screen_route))
            .route("/v1/collections/{collection}/images", get(images_route))
            .route(
                "/v1/collections/{collection}/actions/{action}",
                post(action_route),
            )
            .route(
                "/v1/collections/{collection}/import",
                post(import_route).layer(DefaultBodyLimit::max(import::MAX_BYTES)),
            )
    }

    fn migrations(&self) -> &'static [Step] {
        db::MIGRATIONS
    }

    fn on_open(&self, store: &pod_core::store::Store) -> Result<(), String> {
        fill::reseal_secrets(store)
            .map(|_| ())
            .map_err(|e| format!("sealing stored secrets: {e}"))
    }

    fn manifest(&self) -> SourceManifest {
        MANIFEST
    }

    fn feed<'a>(
        &'a self,
        pod: &'a Pod,
        feed: &'a str,
        _req: &'a RequestCtx,
    ) -> BoxFuture<'a, Hydration> {
        Box::pin(async move {
            let name = feed.to_owned();
            let now = pod_core::util::now_secs();
            let filling = fill::filling(pod, &name);
            let found = pod
                .blocking(move |s| {
                    inbox::prepare_for(s, &name)?;
                    s.with_conn(|c| match db::latest_def(c, &name)? {
                        Some((_, def)) => {
                            // Opening an app fills a stale collection.
                            let due = fill::due_on_open(&def, &fill::states(c, &def)?, now);
                            Ok(Some((db::bundle(c, &def, &filling)?, due)))
                        }
                        None => Ok(None),
                    })
                })
                .await;
            match found {
                Ok(Some((bundle, due))) => {
                    for f in due {
                        fill::spawn(pod, feed, Some(&f), false);
                    }
                    Hydration::Data(bundle)
                }
                Ok(None) => Hydration::Error(not_found(feed)),
                Err(e) => Hydration::Error(e.into_response()),
            }
        })
    }

    fn resume<'a>(&'a self, pod: &'a Pod) -> BoxFuture<'a, ()> {
        // The hourly purge and retry of failed model answers, holding the
        // pod only while they run (a host drops temporary pods).
        let weak = Arc::downgrade(pod);
        tokio::spawn(async move {
            loop {
                let Some(pod) = weak.upgrade() else { return };
                let purged = pod
                    .blocking(|s| {
                        s.transaction(|tx| db::purge(tx, pod_core::util::now_secs(), KEEP_SECS))
                    })
                    .await;
                if let Ok(p) = purged
                    && p != db::Purged::default()
                {
                    tracing::info!(?p, "old collection data purged");
                }
                // Model answers that failed, asked again when due (issue
                // #230): on the pod's start and hourly after.
                compute::retry_failed(&pod, pod_core::util::now_secs()).await;
                // Subject computes whose answer changes with time alone (an
                // alert's window of days), hourly.
                subject::refresh(&pod).await;
                drop(pod);
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            }
        });
        // Every pod has its notification collections (decision
        // `notifications-in-a-collection`), so layouts can bind them.
        let pod = Arc::clone(pod);
        Box::pin(async move {
            let p = pod.clone();
            let _ = pod
                .blocking(move |s| {
                    inbox::prepare(s)?;
                    // The channels' rows carry what sources declare now.
                    p.channel_states()?;
                    // Rows stored before the pod knew where they open.
                    p.fill_notification_layouts().map(|_| ())
                })
                .await
                .inspect_err(|e| {
                    tracing::error!(status = ?e.0, "the notification collections could not be prepared");
                });
        })
    }

    fn notifies_layouts(&self) -> bool {
        true
    }

    fn notification_store(&self) -> Option<Arc<dyn pod_core::NotificationStore>> {
        Some(Arc::new(inbox::InboxStore))
    }

    fn layout_notification_channels(
        &self,
        store: &Store,
        catalog: &Catalog,
    ) -> Vec<NotificationChannel> {
        let mut out = remind::channels(store, catalog);
        out.extend(alerts::channels(store, catalog));
        out
    }

    fn poll_interval(&self) -> Option<std::time::Duration> {
        Some(remind::MAX_WAIT)
    }

    fn poll_notifications<'a>(
        &'a self,
        pod: &'a Pod,
        _ctx: &'a PollCtx,
    ) -> BoxFuture<'a, PollOutcome> {
        Box::pin(async move {
            let next = remind::run(pod, pod_core::util::now_secs()).await;
            // Scheduled fills run in the background (an agent can take
            // longer than the poll may).
            let p = pod.clone();
            tokio::spawn(async move { fill::run_due(&p).await });
            let scheduled = pod
                .blocking(|s| s.with_conn(fill::any_scheduled))
                .await
                .unwrap_or(false);
            let next = if scheduled {
                next.min(remind::MAX_WAIT)
            } else {
                next
            };
            // Views with a date window change at the pod's midnight.
            let next = match views::refresh_at_midnight(pod, pod_core::util::now_secs()).await {
                Some(midnight) => next.min(midnight),
                None => next,
            };
            PollOutcome {
                next_in: Some(next),
                ..Default::default()
            }
        })
    }

    fn check_custom_layout(
        &self,
        conn: &rusqlite::Connection,
        feeds: &[String],
        layout: &Value,
    ) -> Result<(), LayoutError> {
        let defs = db::all_defs(conn).map_err(|e| LayoutError {
            pointer: String::new(),
            message: format!("collections could not be read: {e}"),
            allowed: Vec::new(),
        })?;
        let defs: HashMap<String, Definition> =
            defs.into_iter().map(|(_, d)| (d.name.clone(), d)).collect();
        bindings::check(layout, feeds, &defs)
    }

    /// A public link may carry rows (decision `public-web-links`): the
    /// owner's own data, reviewed before it goes.
    fn public_data(&self) -> pod_core::public_copy::PublicData {
        pod_core::public_copy::PublicData {
            uris: vec!["collections://"],
            queries: vec!["collection:"],
        }
    }

    /// Calendar feeds of rows (decision `ical-feeds`).
    fn calendar_events<'a>(
        &'a self,
        pod: &'a Pod,
        sources: &'a [Value],
    ) -> Option<BoxFuture<'a, Result<Vec<pod_core::ical::Event>, Value>>> {
        Some(Box::pin(calendar::events(pod, sources)))
    }

    /// An adopted element reaches a collection only when its adoption
    /// binds it (decision `adoption-capabilities`).
    fn adopted_scope(&self, feeds: &[String], value: &str) -> Option<bool> {
        Some(share::named_collection(value).is_some_and(|c| feeds.iter().any(|f| f == c)))
    }

    fn share_inputs(
        &self,
        conn: &rusqlite::Connection,
        node: &mut Value,
    ) -> Result<Vec<pod_core::construct::share::DataInput>, LayoutError> {
        let defs = db::defs_by_name(conn).map_err(|e| LayoutError {
            pointer: String::new(),
            message: format!("collections could not be read: {e}"),
            allowed: Vec::new(),
        })?;
        let defs: HashMap<String, Definition> = defs.into_iter().collect();
        share::share_inputs(node, &defs)
    }

    fn data_sets(&self, conn: &rusqlite::Connection) -> Vec<pod_core::construct::share::DataSet> {
        db::all_defs(conn)
            .map(|d| share::data_sets(&d))
            .unwrap_or_default()
    }

    /// A row's fields whose last writer (`db::writer_beyond`) isn't the owner
    /// or in `keep`, with their aliases and texts; a filler's `detail` (what
    /// a fill met on its pages); nothing of an alert. Anything else (a row's
    /// image results) is others' whole.
    fn others_fields(
        &self,
        conn: &rusqlite::Connection,
        uri: &str,
        keep: &std::collections::BTreeSet<String>,
    ) -> Option<Vec<String>> {
        let rest = uri.strip_prefix("collections://")?;
        let (collection, rest) = rest.split_once('/')?;
        match rest.split_once('/') {
            Some(("fillers", _)) => return Some(vec!["detail".into()]),
            Some(("alerts", _)) => return Some(Vec::new()),
            Some(_) => return None,
            None => {}
        }
        let (_, def) = db::latest_def(conn, collection).ok()??;
        let writers = db::row_writers(conn, collection, rest).ok()?;
        let values = db::row(conn, collection, rest)
            .ok()
            .flatten()
            .map(|r| r.values)
            .unwrap_or_default();
        let kept = |w: &str| keep.contains(w);
        let mut out = Vec::new();
        // Through a computed field's sources too: a person's write that
        // recomputes it clears its own record (`db::writer_of`); a lookup
        // through the row it matched (`lookup::drawn_writer`).
        for f in &def.fields {
            let other = lookup::drawn_writer(conn, &def, &values, &writers, &f.id, &kept)
                .unwrap_or_else(|_| Some(db::WRITER_DERIVED.to_owned()));
            if other.is_none() {
                continue;
            }
            for n in std::iter::once(&f.name).chain(&f.aliases) {
                out.push(n.clone());
                if f.kind == model::Kind::Quantity {
                    out.push(format!("{n}_text"));
                }
            }
        }
        Some(out)
    }

    fn mcp_tools(&self) -> Vec<Value> {
        mcp::tools()
    }

    fn dry_runs(&self, path: &str) -> bool {
        // Row writes and actions run their write path in a rolled-back
        // transaction under a dry run (decision `journeys-and-dry-runs`).
        MANIFEST
            .mcp_actions
            .iter()
            .any(|p| pod_core::source::path_matches(p, path))
    }

    fn mcp_access(&self, tool: &str, args: &Value) -> Option<pod_core::mcp::Access> {
        mcp::access(tool, args)
    }

    fn mcp_summary(&self) -> Option<&'static str> {
        Some("data a layout keeps: lists, logs, any rows, with fillers and reminders")
    }

    fn mcp_instructions(&self) -> Option<&'static str> {
        Some(mcp::INSTRUCTIONS)
    }

    fn mcp_call<'a>(
        &'a self,
        pod: &'a Pod,
        tool: &'a str,
        args: &'a Value,
    ) -> Option<BoxFuture<'a, Result<Value, Value>>> {
        mcp::call(self, pod, tool, args)
    }
}

// ---------- errors ----------

fn not_found(collection: &str) -> Response {
    pod_core::json_error(
        StatusCode::NOT_FOUND,
        json!({ "error": "collection_not_found", "collection": collection }),
    )
}

/// A refusal as an HTTP answer (`{"error": ...}`; status inside or 400).
fn refusal(body: Value) -> Response {
    let status = body["status"]
        .as_u64()
        .and_then(|s| StatusCode::from_u16(s as u16).ok())
        .unwrap_or(StatusCode::BAD_REQUEST);
    let mut body = body;
    if let Some(o) = body.as_object_mut() {
        o.remove("status");
    }
    pod_core::json_error(status, body)
}

pub(crate) fn fail(status: StatusCode, error: &str, detail: impl Into<String>) -> Value {
    json!({ "error": error, "detail": detail.into(), "status": status.as_u16() })
}

/// The access of the MCP call running now, when it is below outward.
fn below_outward() -> Option<pod_core::mcp::Access> {
    pod_core::mcp::call_access().filter(|a| *a < pod_core::mcp::Access::Outward)
}

/// Why the rows this transaction changed so far (and the definitions since
/// `defs`, a [`db::defs_mark`]) may not stay: a scoped credential's grant
/// (decision `mcp-grants`), which holds for every row the call wrote,
/// whichever collection, or, for a call `below` outward, a new site the pod
/// would reach (decision `mcp-access-levels`). Ask before the computes
/// settle: [`follow::settle`] forgets which rows changed, and what it writes
/// is derived, not the call's.
fn refused_writes(
    tx: &rusqlite::Connection,
    below: Option<pod_core::mcp::Access>,
    defs: i64,
) -> rusqlite::Result<Option<Value>> {
    let mut body = if let Some(g) = pod_core::grant::active()
        && let Some(what) = db::grant_refusal(tx, &g)?
    {
        pod_core::grant::refusal(&what)
    } else if let Some(has) = below
        && let Some(found) = Some(db::new_hosts(tx, defs)?).filter(|f| !f.is_empty())
    {
        pod_core::mcp::new_hosts_refused(has, &found)
    } else {
        return Ok(None);
    };
    body["status"] = json!(403);
    Ok(Some(body))
}

/// Run `f` in one transaction; `Ok(Err(body))` rolls it back and answers
/// the refusal.
pub(crate) async fn refusable<T: Send + 'static>(
    pod: &Pod,
    f: impl FnOnce(&rusqlite::Transaction<'_>) -> rusqlite::Result<Result<T, Value>> + Send + 'static,
) -> Result<T, Value> {
    let (v, followed) = refusable_followed(pod, f).await?;
    followed.finish(pod);
    Ok(v)
}

/// [`refusable`], leaving telling clients to the caller: what the
/// transaction changed, to [`follow::Followed::finish`] or
/// [`follow::Followed::publish`].
async fn refusable_followed<T: Send + 'static>(
    pod: &Pod,
    f: impl FnOnce(&rusqlite::Transaction<'_>) -> rusqlite::Result<Result<T, Value>> + Send + 'static,
) -> Result<(T, follow::Followed), Value> {
    let slot: Arc<std::sync::Mutex<Option<Value>>> = Default::default();
    let refused = slot.clone();
    let caps = adapter(pod).caps;
    // Read here: the task-local doesn't reach the blocking thread.
    let below = below_outward();
    let r = pod
        .blocking(move |s| {
            // A journey walk's dry run (decision `journeys-and-dry-runs`):
            // the rows earlier steps would have written go back first, and
            // whatever happens the transaction is rolled back.
            let dry = pod_core::dryrun::active();
            if let Some(d) = &dry {
                let d = d.clone();
                let refused = refused.clone();
                return s.transaction(move |tx| {
                    db::put_overlay(tx, &d.overlay)?;
                    db::take_changed(tx)?;
                    let started = pod_core::util::now_secs();
                    let body = match f(tx)? {
                        Ok(_) => {
                            let mut rows =
                                follow::settle(tx, pod_core::util::now_secs(), caps)?.rows;
                            // An action settles its own writes: take every
                            // row the transaction wrote.
                            for (c, ids) in db::rows_touched_since(tx, started)? {
                                rows.entry(c).or_default().extend(ids);
                            }
                            db::record_dry_run(tx, &rows, &d)?;
                            json!({ "error": "dry_run", "status": 409,
                                    "detail": "a dry run: nothing was written" })
                        }
                        Err(body) => body,
                    };
                    *refused.lock().unwrap_or_else(|e| e.into_inner()) = Some(body);
                    Err(rusqlite::Error::QueryReturnedNoRows)
                });
            }
            s.transaction(|tx| {
                let defs = db::defs_mark(tx)?;
                match f(tx)? {
                    Ok(_) if let Some(body) = refused_writes(tx, below, defs)? => {
                        *refused.lock().unwrap_or_else(|e| e.into_inner()) = Some(body);
                        Err(rusqlite::Error::QueryReturnedNoRows)
                    }
                    // The rows it changed move the computes that read them.
                    Ok(v) => Ok((v, follow::settle(tx, pod_core::util::now_secs(), caps)?)),
                    Err(body) => {
                        *refused.lock().unwrap_or_else(|e| e.into_inner()) = Some(body);
                        Err(rusqlite::Error::QueryReturnedNoRows)
                    }
                }
            })
        })
        .await;
    if let Some(body) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
        return Err(body);
    }
    r.map_err(|e| {
        let (status, Json(mut body)) = e;
        body["status"] = json!(status.as_u16());
        body
    })
}

// ---------- rows ----------

/// The most bytes a pod keeps of deleted collections and rows, values kept
/// aside and undo records ([`db::trim_retained`]): twice the live cap, so
/// one edit of every row (its before and after) still fits.
pub(crate) fn retained_cap(caps: Caps) -> i64 {
    2 * caps.bytes as i64
}

/// Check the caps on live rows and bytes for adding `rows` rows and
/// `bytes` bytes, after trimming what is kept for undoing to
/// [`retained_cap`].
pub(crate) fn check_usage(
    tx: &rusqlite::Connection,
    caps: Caps,
    rows: i64,
    bytes: i64,
) -> rusqlite::Result<Result<(), Value>> {
    db::trim_retained(tx, retained_cap(caps))?;
    let (n, b) = db::usage(tx)?;
    if rows > 0 && n + rows > caps.rows as i64 {
        return Ok(Err(fail(
            StatusCode::CONFLICT,
            "too_many_rows",
            format!(
                "a pod holds at most {} rows across its collections",
                caps.rows
            ),
        )));
    }
    if bytes > 0 && b + bytes > caps.bytes as i64 {
        return Ok(Err(fail(
            StatusCode::CONFLICT,
            "collections_full",
            format!("a pod's collections hold at most {} bytes", caps.bytes),
        )));
    }
    Ok(Ok(()))
}

pub(crate) fn bytes_of(values: &Map<String, Value>) -> i64 {
    Value::Object(values.clone()).to_string().len() as i64
}

/// The row `id` names: a row id, or a pending create's
/// `pending-<client id>` (an update sent right after its create).
pub(crate) fn find_row(
    tx: &rusqlite::Connection,
    collection: &str,
    id: &str,
) -> rusqlite::Result<Option<Row>> {
    if let Some(r) = db::row(tx, collection, id)? {
        return Ok(Some(r));
    }
    match id.strip_prefix("pending-") {
        Some(client) => db::row_by_client(tx, collection, client),
        None => Ok(None),
    }
}

/// What a write route does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowOp {
    Create,
    Update,
    Delete,
}

/// Create, update or delete a row from a layout's write `body`, sent by
/// device `origin` (`x-construct-device`; `None`: not a device's write).
/// Clients are told of the rows it changed, except `origin` when the pod
/// changed nothing it didn't send (decision `scoped-data-events`): its
/// engine shows the write already, and reloads a create's list itself.
async fn write_row(
    pod: &Pod,
    collection: &str,
    op: RowOp,
    body: Value,
    origin: Option<String>,
) -> Result<Value, Value> {
    let Some(body) = body.as_object().cloned() else {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "the body is a JSON object",
        ));
    };
    let caps = adapter(pod).caps;
    let name = collection.to_owned();
    // Claude below outward access writes as itself, not as the owner
    // (decision `mcp-access-levels`).
    let writer = db::current_writer();
    // Snapshots the write took (decision `shopping-kit`): their computed
    // fields run once it's stored.
    let snapped = Arc::new(std::sync::Mutex::new(Vec::new()));
    let snapped_in = snapped.clone();
    let out = refusable_followed(pod, move |tx| {
        let Some((_, def)) = db::latest_def(tx, &name)? else {
            return Ok(Err(
                json!({ "error": "collection_not_found", "collection": name, "status": 404 }),
            ));
        };
        let now = pod_core::util::now_secs();
        let str_of = |k: &str| {
            body.get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        if op == RowOp::Create
            && let Err(e) = filler::check_write(&def, &body, "create", None)
        {
            return Ok(Err(fail(StatusCode::CONFLICT, "filled_by_filler", e)));
        }
        if op == RowOp::Create {
            let client_id = str_of("client_id").map(str::to_owned);
            if let Some(c) = &client_id {
                if c.len() > 128 {
                    return Ok(Err(fail(
                        StatusCode::BAD_REQUEST,
                        "invalid_request",
                        "\"client_id\" is at most 128 characters",
                    )));
                }
                if let Some(r) = db::row_by_client(tx, &name, c)? {
                    // The outbox retried: the same row.
                    return Ok(Ok((
                        json!({ "ok": true, "id": r.id, "uri": db::row_uri(&name, &r.id) }),
                        Vec::new(),
                        false,
                    )));
                }
            }
            let body = match refs::prepare_write(tx, &def, &body)? {
                Ok(b) => b,
                Err(e) => {
                    return Ok(Err(fail(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "invalid_value",
                        e,
                    )));
                }
            };
            let mut values = Map::new();
            if let Err(e) =
                model::apply_write(&def, &mut values, &body, Write::Create, caps.text_chars)
            {
                return Ok(Err(fail(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_value",
                    e,
                )));
            }
            let mut row = Row {
                id: db::new_id("r"),
                client_id,
                values,
                created_at: now,
                updated_at: now,
                deleted_at: None,
                filler: None,
            };
            let jobs = compute::after_write(tx, &def, None, &mut row, &body, writer, now, caps)?;
            if let Err(e) = refs::check_unique(tx, &def, &row)? {
                return Ok(Err(fail(StatusCode::CONFLICT, "not_unique", e)));
            }
            if let Err(e) = check_usage(tx, caps, 1, bytes_of(&row.values))? {
                return Ok(Err(e));
            }
            db::insert_row(tx, &name, &row)?;
            if writer.is_some() {
                db::note_writes(tx, &name, None, &row, writer, now)?;
            }
            if !def.snapshots.is_empty() {
                let today = fill::today_on(tx, now)?;
                let taken = snapshots::take(tx, &def, &row, &today, now, caps)?;
                snapped_in
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend(taken);
            }
            return Ok(Ok((
                json!({ "ok": true, "id": row.id, "uri": db::row_uri(&name, &row.id) }),
                jobs,
                false,
            )));
        }
        let Some(id) = str_of("id") else {
            return Ok(Err(fail(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "\"id\" names the row",
            )));
        };
        let Some(mut row) = find_row(tx, &name, id)? else {
            return Ok(Err(
                json!({ "error": "row_not_found", "collection": name, "id": id, "status": 404 }),
            ));
        };
        let op_name = match op {
            RowOp::Update if body.get("deleted") == Some(&json!(false)) => "restore",
            RowOp::Update if body.get("deleted") == Some(&json!(true)) => "delete",
            RowOp::Update => "update",
            _ => "delete",
        };
        if let Err(e) = filler::check_write(&def, &body, op_name, row.filler.as_deref()) {
            return Ok(Err(fail(StatusCode::CONFLICT, "filled_by_filler", e)));
        }
        if op == RowOp::Delete {
            if row.deleted_at.is_none() {
                row.deleted_at = Some(now);
                row.updated_at = now;
                db::save_row(tx, &name, &row)?;
            }
            return Ok(Ok((json!({ "ok": true, "id": row.id }), Vec::new(), false)));
        }
        if row.deleted_at.is_some() && body.get("deleted") != Some(&json!(false)) {
            return Ok(Err(
                json!({ "error": "row_deleted", "collection": name, "id": row.id, "status": 404 }),
            ));
        }
        let before = bytes_of(&row.values);
        let before_values = row.values.clone();
        let body = match refs::prepare_write(tx, &def, &body)? {
            Ok(b) => b,
            Err(e) => {
                return Ok(Err(fail(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_value",
                    e,
                )));
            }
        };
        if let Err(e) =
            model::apply_write(&def, &mut row.values, &body, Write::Update, caps.text_chars)
        {
            return Ok(Err(fail(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_value",
                e,
            )));
        }
        let sent = row.values.clone();
        let jobs = compute::after_write(
            tx,
            &def,
            Some(&before_values),
            &mut row,
            &body,
            writer,
            now,
            caps,
        )?;
        // A computed field of the row changed: the writer doesn't know it.
        let computed = row.values != sent;
        let was_deleted = row.deleted_at.is_some();
        match body.get("deleted") {
            Some(Value::Bool(true)) => row.deleted_at = row.deleted_at.or(Some(now)),
            Some(Value::Bool(false)) => {
                if row.deleted_at.is_some()
                    && let Err(e) = check_usage(tx, caps, 1, bytes_of(&row.values))?
                {
                    return Ok(Err(e));
                }
                row.deleted_at = None;
            }
            _ => {}
        }
        if row.deleted_at.is_none()
            && let Err(e) = refs::check_unique(tx, &def, &row)?
        {
            return Ok(Err(fail(StatusCode::CONFLICT, "not_unique", e)));
        }
        if let Err(e) = check_usage(tx, caps, 0, bytes_of(&row.values) - before)? {
            return Ok(Err(e));
        }
        row.updated_at = now;
        db::save_row(tx, &name, &row)?;
        // A row Claude brings back is Claude's whole (decision
        // `mcp-access-levels`), though its values are as they were.
        let revived = writer.is_some() && was_deleted && row.deleted_at.is_none();
        let prior = (!revived).then_some(&before_values);
        db::note_writes(tx, &name, prior, &row, writer, now)?;
        // After the records: a copy keeps its value's writer.
        if !def.snapshots.is_empty() {
            let today = fill::today_on(tx, now)?;
            let taken = snapshots::take(tx, &def, &row, &today, now, caps)?;
            snapped_in
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(taken);
        }
        Ok(Ok((json!({ "ok": true, "id": row.id }), jobs, computed)))
    })
    .await?;
    let ((out, jobs, computed), followed) = out;
    if !followed.rows.is_empty() {
        followed.publish(pod, origin.as_deref().filter(|_| !computed));
    }
    compute::spawn(pod, collection, jobs);
    let taken = std::mem::take(&mut *snapped.lock().unwrap_or_else(|e| e.into_inner()));
    snapshots::spawn(pod, taken);
    // Agents that research this collection's rows (decision
    // `research-per-row`).
    fill::research_soon(pod, collection);
    Ok(out)
}

/// Update row `id` of `collection` with `values` (`{field name: value}`), as
/// a layout's update would: checked against the definition, computed
/// fields rerun, clients told. For other adapters that keep rows in step
/// with an upstream (the `agents` source's Tasks wiring). `Err` is the
/// refusal body (`{error, ...}`).
pub async fn update_row(
    pod: &Pod,
    collection: &str,
    id: &str,
    values: Map<String, Value>,
) -> Result<Value, Value> {
    let mut body = values;
    body.insert("id".into(), json!(id));
    write_row(pod, collection, RowOp::Update, Value::Object(body), None).await
}

async fn row_route(
    pod: Pod,
    collection: String,
    op: RowOp,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body = match pod_core::parse_json_body(&headers, &body) {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let origin = pod_core::notify::device_id(&headers);
    match write_row(&pod, &collection, op, body, origin).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => refusal(e),
    }
}

async fn create_route(
    State(pod): State<Pod>,
    Path(collection): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    row_route(pod, collection, RowOp::Create, headers, body).await
}

async fn update_route(
    State(pod): State<Pod>,
    Path(collection): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    row_route(pod, collection, RowOp::Update, headers, body).await
}

async fn delete_route(
    State(pod): State<Pod>,
    Path(collection): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    row_route(pod, collection, RowOp::Delete, headers, body).await
}

/// Run action `name` of `collection` with `args` (see [`actions::run`]):
/// one transaction, clients told, model jobs started.
pub(crate) async fn run_action(
    pod: &Pod,
    collection: &str,
    name: &str,
    args: Map<String, Value>,
    note: Option<String>,
) -> Result<Value, Value> {
    let caps = adapter(pod).caps;
    let (c, n) = (collection.to_owned(), name.to_owned());
    let writer = db::current_writer();
    let below = below_outward();
    let done = refusable(pod, move |tx| {
        let defs = db::defs_mark(tx)?;
        actions::run(
            tx,
            &c,
            &n,
            &args,
            note.as_deref(),
            caps,
            pod_core::util::now_secs(),
            writer,
            // It settles its own writes, so they are held to the call's
            // limits before that. A walk's dry run writes nothing.
            |tx| match pod_core::dryrun::active() {
                Some(_) => Ok(None),
                None => refused_writes(tx, below, defs),
            },
        )
    })
    .await?;
    let actions::Done {
        answer,
        jobs,
        followed,
    } = done;
    if answer["repeated"] == true {
        followed.finish(pod);
    } else {
        // Every row it changed, in one event (decision `scoped-data-events`).
        followed.publish(pod, None);
    }
    for (c, j) in jobs {
        compute::spawn(pod, &c, j);
    }
    Ok(answer)
}

async fn action_route(
    State(pod): State<Pod>,
    Path((collection, action)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body = if body.is_empty() {
        json!({})
    } else {
        match pod_core::parse_json_body(&headers, &body) {
            Ok(v) => v,
            Err(e) => return e.into_response(),
        }
    };
    let Some(args) = body.as_object().cloned() else {
        return refusal(fail(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "the body is a JSON object of the action's params",
        ));
    };
    match run_action(&pod, &collection, &action, args, None).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => refusal(e),
    }
}

/// Preview a file of row edits ([`import`]) and keep them under the
/// preview's confirm token; `edit_rows {collection, confirm}` applies them
/// once the user agrees. The format is `?format=`, else the
/// `Content-Type`, else read from the file.
async fn import_route(
    State(pod): State<Pod>,
    Path(collection): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let format = match q.get("format") {
        Some(f) => match import::Format::parse(f) {
            Some(f) => f,
            None => {
                return refusal(fail(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "format is json, jsonl or csv",
                ));
            }
        },
        None => headers
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(import::Format::of_content_type)
            .unwrap_or_else(|| import::Format::sniff(&String::from_utf8_lossy(&body))),
    };
    match mcp::import_file(&pod, collection, &body, format, q.get("note").cloned()).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => refusal(e),
    }
}

async fn refresh_route(
    State(pod): State<Pod>,
    Path(collection): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body = if body.is_empty() {
        json!({})
    } else {
        match pod_core::parse_json_body(&headers, &body) {
            Ok(v) => v,
            Err(e) => return e.into_response(),
        }
    };
    let only = body["filler"].as_str().map(str::to_owned);
    let (name, one) = (collection.clone(), only.clone());
    let now = pod_core::util::now_secs();
    let found = pod
        .blocking(move |s| {
            s.with_conn(|c| {
                let Some((v, def)) = db::latest_def(c, &name)? else {
                    return Ok(None);
                };
                // A "check now" of one agent filler that already filled
                // its fills_per_day times today would only fail (and
                // count as a failure): say so instead.
                let spent = match one.as_deref().and_then(|f| filler::find(&def, f)) {
                    Some(f) => {
                        let st = fill::state(c, &name, &f.id)?;
                        fill::spent_today(f, &st, &fill::today_on(c, now)?)
                    }
                    None => false,
                };
                Ok(Some(((v, def), spent)))
            })
        })
        .await;
    match found {
        Ok(Some(((_, def), spent))) if !def.fillers.is_empty() => {
            if let Some(f) = &only
                && filler::find(&def, f).is_none()
            {
                return refusal(fail(
                    StatusCode::NOT_FOUND,
                    "filler_not_found",
                    format!("collection '{collection}' has no filler '{f}'"),
                ));
            }
            if spent {
                return refusal(fail(
                    StatusCode::TOO_MANY_REQUESTS,
                    "checked_today",
                    "this filler already filled as many times today as its fills_per_day allows",
                ));
            }
            fill::spawn(&pod, &collection, only.as_deref(), true);
            Json(json!({ "ok": true, "refreshing": true })).into_response()
        }
        Ok(Some(_)) => refusal(fail(
            StatusCode::CONFLICT,
            "no_filler",
            format!("collection '{collection}' has no filler to refresh"),
        )),
        Ok(None) => not_found(&collection),
        Err(e) => e.into_response(),
    }
}

async fn filler_route(
    State(pod): State<Pod>,
    Path((collection, filler)): Path<(String, String)>,
) -> Response {
    let (name, f) = (collection.clone(), filler.clone());
    let filling = fill::filling(&pod, &collection);
    let found = pod
        .blocking(move |s| {
            s.with_conn(|c| match db::latest_def(c, &name)? {
                Some((_, def)) => db::filler_bundle(c, &def, &f, &filling).map(Some),
                None => Ok(None),
            })
        })
        .await;
    match found {
        Ok(Some(Some(b))) => Json(b).into_response(),
        Ok(Some(None)) => pod_core::json_error(
            StatusCode::NOT_FOUND,
            json!({ "error": "filler_not_found", "collection": collection, "filler": filler }),
        ),
        Ok(None) => not_found(&collection),
        Err(e) => e.into_response(),
    }
}

#[derive(serde::Deserialize)]
struct IdQuery {
    id: String,
}

#[derive(serde::Deserialize)]
struct ImagesQuery {
    id: String,
    #[serde(default)]
    filler: Option<String>,
}

/// `GET /v1/collections/{collection}/images?id=<row>[&filler=<id>]`: the
/// row's image results ([`images::results`]).
async fn images_route(
    State(pod): State<Pod>,
    Path(collection): Path<String>,
    axum::extract::Query(q): axum::extract::Query<ImagesQuery>,
) -> Response {
    match images::results(&pod, &collection, &q.id, q.filler.as_deref()).await {
        Ok(b) => Json(b).into_response(),
        Err(images::NoResults::NotFound) => pod_core::json_error(
            StatusCode::NOT_FOUND,
            json!({ "error": "row_not_found", "collection": collection, "id": q.id }),
        ),
        Err(images::NoResults::NoFiller) => pod_core::json_error(
            StatusCode::NOT_FOUND,
            json!({ "error": "no_images_filler", "collection": collection,
                    "detail": "the collection has no query_field filler with extract images" }),
        ),
    }
}

async fn row_screen_route(
    State(pod): State<Pod>,
    Path(collection): Path<String>,
    axum::extract::Query(q): axum::extract::Query<IdQuery>,
) -> Response {
    let (name, id) = (collection.clone(), q.id.clone());
    let found = pod
        .blocking(move |s| {
            s.with_conn(|c| match db::latest_def(c, &name)? {
                Some((_, def)) => db::row_bundle(c, &def, &id).map(Some),
                None => Ok(None),
            })
        })
        .await;
    match found {
        Ok(Some(Some(b))) => Json(b).into_response(),
        Ok(Some(None)) => pod_core::json_error(
            StatusCode::NOT_FOUND,
            json!({ "error": "row_not_found", "collection": collection, "id": q.id }),
        ),
        Ok(None) => not_found(&collection),
        Err(e) => e.into_response(),
    }
}

async fn rows_route(State(pod): State<Pod>, Path(collection): Path<String>) -> Response {
    let name = collection.clone();
    let filling = fill::filling(&pod, &collection);
    let found = pod
        .blocking(move |s| {
            inbox::prepare_for(s, &name)?;
            s.with_conn(|c| match db::latest_def(c, &name)? {
                Some((_, def)) => db::bundle(c, &def, &filling).map(Some),
                None => Ok(None),
            })
        })
        .await;
    match found {
        Ok(Some(b)) => Json(b).into_response(),
        Ok(None) => not_found(&collection),
        Err(e) => e.into_response(),
    }
}

/// A collection's whole data: its definition, every row (deleted ones and
/// the values of removed fields too) and the values kept aside.
pub fn export(
    conn: &rusqlite::Connection,
    name: &str,
    now: i64,
) -> rusqlite::Result<Option<Value>> {
    let Some((version, def)) = db::latest_def(conn, name)? else {
        return Ok(None);
    };
    let removed: Vec<&model::Field> = def
        .fields
        .iter()
        .filter(|f| !f.live() && !f.purged)
        .collect();
    let rows: Vec<Value> = db::all_rows(conn, name, true)?
        .into_iter()
        .map(|r| {
            let mut v = json!({
                "id": r.id,
                "values": model::by_name(&def, &r.values),
                "created_at": pod_core::layouts::rfc3339(r.created_at),
                "updated_at": pod_core::layouts::rfc3339(r.updated_at),
            });
            if let Some(d) = r.deleted_at {
                v["deleted_at"] = json!(pod_core::layouts::rfc3339(d));
            }
            let gone: Map<String, Value> = removed
                .iter()
                .filter_map(|f| r.values.get(&f.id).map(|x| (f.name.clone(), x.clone())))
                .collect();
            if !gone.is_empty() {
                v["removed_fields"] = Value::Object(gone);
            }
            v
        })
        .collect();
    let mut stmt = conn.prepare_cached(
        "SELECT row_id, field_id, value_json FROM collections_aside WHERE collection = ?1",
    )?;
    let aside: Vec<Value> = stmt
        .query_map([name], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .map(|(row, field, v)| {
            json!({ "id": row,
                    "field": def.by_id(&field).map_or(field.clone(), |f| f.name.clone()),
                    "value": serde_json::from_str::<Value>(&v).unwrap_or(Value::Null) })
        })
        .collect();
    Ok(Some(json!({
        "collection": name,
        "version": version,
        "exported_at": pod_core::layouts::rfc3339(now),
        "definition": def.describe(now, KEEP_SECS, &db::defs_by_name(conn)?),
        "rows": rows,
        "kept_aside": aside,
    })))
}

async fn export_route(State(pod): State<Pod>, Path(collection): Path<String>) -> Response {
    let name = collection.clone();
    match pod
        .blocking(move |s| s.with_conn(|c| export(c, &name, pod_core::util::now_secs())))
        .await
    {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => not_found(&collection),
        Err(e) => e.into_response(),
    }
}
