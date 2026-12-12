//! Fillers and alerts (decision `collection-fillers`) on a real pod against a
//! local fake website: a fetch recipe fills election results (replace by
//! key, conditional requests, hand edits of unfilled fields kept, filled
//! fields and rows locked), each product row is filled from its own page
//! (jsonld, prices normalized), a header sends a sealed secret (only to its
//! own host, not along a redirect off it), previews show
//! sample items and rows, two event sites fill one collection side by side
//! (events extractor, zones, past events dropped, details from each event's
//! page, an llm site read by a fake model) and alerts notify once per match,
//! a page listing only past events reads as nothing upcoming, not as a
//! broken recipe,
//! an agent filler (a fake model) upserts rows within its daily budget,
//! temporary pods can't fill, and a range filler makes a row per day with no
//! web jack (a count field tallying another collection's rows on each).

use std::sync::{Arc, Mutex};

use axum::{
    Router,
    body::Body,
    extract::State,
    http::{HeaderMap, Request, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use http_body_util::BodyExt;
use pod_core::session::session_hash;
use pod_core::{AppState, BoxFuture, Pod};
use serde_json::{Map, Value, json};
use source_collections::agent::{AgentAnswer, AgentRequest, FillAgent, PageRequest};
use source_collections::fill::{self, Outcome};
use source_collections::{Caps, CollectionsAdapter};
use tower::ServiceExt;

/// The fake website's state: the results JSON and how often it was read.
#[derive(Default)]
struct Site {
    results: Mutex<Value>,
    hits: Mutex<usize>,
    /// `X-Api-Key` values `/echo` received.
    keys: Mutex<Vec<String>>,
}

/// Records the `X-Api-Key` it was sent.
async fn echo(State(site): State<Arc<Site>>, headers: HeaderMap) -> Response {
    if let Some(k) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        site.keys.lock().unwrap().push(k.to_owned());
    }
    r#"{"data":[{"title":"Echo"}]}"#.into_response()
}

/// Answers the request's headers back, as a debug endpoint does.
async fn headers_page(headers: HeaderMap) -> Response {
    let h: Map<String, Value> = headers
        .iter()
        .map(|(k, v)| (k.to_string(), json!(v.to_str().unwrap_or(""))))
        .collect();
    json!({"data": [{"title": Value::Object(h).to_string()}]})
        .to_string()
        .into_response()
}

/// [`headers_page`] as PHP's json_encode writes it (`/` as `\/`), with
/// `+` as `\u002b` as other encoders do.
async fn headers_php(headers: HeaderMap) -> Response {
    let body = headers_page(headers).await;
    let bytes = axum::body::to_bytes(body.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes)
        .replace('/', "\\/")
        .replace('+', "\\u002b")
        .into_response()
}

/// The request's headers in an HTML list, HTML-escaped (`&#x2F;`, `&#43;`).
async fn headers_html(headers: HeaderMap) -> Response {
    let items: String = headers
        .iter()
        .map(|(k, v)| {
            let v = v
                .to_str()
                .unwrap_or("")
                .replace('&', "&amp;")
                .replace('/', "&#x2F;")
                .replace('+', "&#43;");
            format!("<li>{k}: {v}</li>")
        })
        .collect();
    axum::response::Html(format!("<html><body><ul>{items}</ul></body></html>")).into_response()
}

/// Redirects to `/echo` on another host name for this same server.
async fn hop(headers: HeaderMap) -> Response {
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let port = host.rsplit(':').next().unwrap_or("");
    (
        StatusCode::FOUND,
        [(header::LOCATION, format!("http://localhost:{port}/echo"))],
    )
        .into_response()
}

async fn results(State(site): State<Arc<Site>>, headers: HeaderMap) -> Response {
    *site.hits.lock().unwrap() += 1;
    let body = site.results.lock().unwrap().to_string();
    let etag = format!("\"{}\"", body.len());
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        == Some(etag.as_str())
    {
        return StatusCode::NOT_MODIFIED.into_response();
    }
    ([(header::ETAG, etag)], body).into_response()
}

async fn product(axum::extract::Path(id): axum::extract::Path<String>) -> Response {
    let price = if id == "1" { "$1,299.00" } else { "45" };
    format!(
        r#"<html><script type="application/ld+json">{{"@context":"https://schema.org","@graph":[
        {{"@type":"Product","name":"Item {id}","offers":{{"@type":"Offer","price":"{price}","availability":"https://schema.org/InStock"}}}}]}}</script></html>"#
    )
    .into_response()
}

async fn private_feed(headers: HeaderMap) -> Response {
    if headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        != Some("Bearer s3cret")
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    r#"{"data":[{"title":"Hidden"}]}"#.into_response()
}

/// An improv club's calendar: a past show, a Brass Lanterns show, a class.
async fn club_ics() -> Response {
    "BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\nUID:old\r\nSUMMARY:Old show\r\nDTSTART:20200101T193000\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:bc1\r\nSUMMARY:Friday Improv\r\nDTSTART;TZID=America/Denver:20991106T193000\r\n\
LOCATION:The Back Room\r\nDESCRIPTION:Lineup: Brass Lanterns\\, Teacup Riot\r\nURL:/shows/bc1\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:cl1\r\nSUMMARY:Improv class (Brass Lanterns teach)\r\nDTSTART:20991107T100000\r\nEND:VEVENT\r\n\
END:VCALENDAR\r\n"
        .into_response()
}

/// Another listing of the club: the Friday show again, and a Saturday one.
async fn club_more_ics() -> Response {
    "BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\nUID:bc1\r\nSUMMARY:Friday Improv\r\nDTSTART;TZID=America/Denver:20991106T193000\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:sat1\r\nSUMMARY:Saturday Improv\r\nDTSTART;TZID=America/Denver:20991107T193000\r\nEND:VEVENT\r\n\
END:VCALENDAR\r\n"
        .into_response()
}

/// A long calendar: 300 past events listed before an upcoming one.
async fn long_ics() -> Response {
    let mut feed = String::from("BEGIN:VCALENDAR\r\n");
    for i in 0..300 {
        feed.push_str(&format!(
            "BEGIN:VEVENT\r\nUID:past{i}\r\nSUMMARY:Old market {i}\r\nDTSTART:2020{:02}{:02}T100000\r\nEND:VEVENT\r\n",
            i % 12 + 1,
            i % 28 + 1
        ));
    }
    feed.push_str(
        "BEGIN:VEVENT\r\nUID:fest\r\nSUMMARY:Valley Film Festival\r\nDTSTART:20990121\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
    );
    feed.into_response()
}

/// A show's own page with the full lineup.
async fn show_page() -> Response {
    r#"<script type="application/ld+json">{"@type":"Event","name":"Friday Improv","startDate":"2099-11-06T19:30:00-07:00",
       "description":"Full lineup: Brass Lanterns, Teacup Riot and friends."}</script>"#
        .into_response()
}

/// A page with no structure (read by the llm extractor).
async fn plain_page() -> Response {
    "<html><body><h1>Shows</h1><p>Sat Nov 7 2099, 8pm: Brass Lanterns live</p></body></html>"
        .into_response()
}

async fn serve(site: Arc<Site>) -> String {
    let app = Router::new()
        .route("/results.json", get(results))
        .route("/p/{id}", get(product))
        .route("/private.json", get(private_feed))
        .route("/club.ics", get(club_ics))
        .route("/long.ics", get(long_ics))
        .route("/club-more.ics", get(club_more_ics))
        .route("/shows/{id}", get(show_page))
        .route("/plain", get(plain_page))
        .route("/echo", get(echo))
        .route("/headers", get(headers_page))
        .route("/headers.php", get(headers_php))
        .route("/headers.html", get(headers_html))
        .route("/hop", get(hop))
        .with_state(site);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// A fake model: answers `rows` (an agent) or `page_rows` (a page), and
/// records what it was asked.
#[derive(Debug, Default)]
struct FakeAgent {
    rows: Mutex<Vec<Value>>,
    page_rows: Mutex<Vec<Value>>,
    seen_current: Mutex<Vec<usize>>,
    pages: Mutex<Vec<String>>,
    /// Whether each page read asked for past items too.
    with_past: Mutex<Vec<bool>>,
}

fn objects(v: &[Value]) -> Vec<Map<String, Value>> {
    v.iter().map(|r| r.as_object().unwrap().clone()).collect()
}

impl FillAgent for FakeAgent {
    fn fill<'a>(&'a self, req: AgentRequest<'a>) -> BoxFuture<'a, Result<AgentAnswer, String>> {
        Box::pin(async move {
            self.seen_current.lock().unwrap().push(req.current.len());
            Ok(AgentAnswer {
                rows: objects(&self.rows.lock().unwrap()),
                searches: 2,
                fetches: 1,
            })
        })
    }

    fn read_page<'a>(
        &'a self,
        req: PageRequest<'a>,
    ) -> BoxFuture<'a, Result<Vec<Map<String, Value>>, String>> {
        Box::pin(async move {
            self.pages.lock().unwrap().push(req.page_text.to_owned());
            self.with_past.lock().unwrap().push(req.with_past);
            Ok(objects(&self.page_rows.lock().unwrap()))
        })
    }
}

fn pod_with(agent: Option<Arc<FakeAgent>>) -> Pod {
    let adapter = CollectionsAdapter::with_caps(Caps::default())
        .with_private_hosts(true)
        .with_agent(agent.map(|a| a as Arc<dyn FillAgent>));
    let pod: Pod = Arc::new(AppState::in_memory(vec![Arc::new(adapter)]));
    pod.store()
        .create_pinned_session(&session_hash("pod"))
        .unwrap();
    pod.store().create_session(&session_hash("phone")).unwrap();
    pod
}

pub(crate) async fn call(
    pod: &Pod,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header(protocol::FEATURES_HEADER, protocol::features_header())
        .header("authorization", "Bearer phone");
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    let resp = pod_core::app(pod.clone())
        .oneshot(req.body(body).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

pub(crate) async fn tool(pod: &Pod, name: &str, args: Value) -> (bool, Value) {
    let req = Request::builder()
        .method("POST")
        .uri("/v1/mcp")
        .header("authorization", "Bearer pod")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                   "params": {"name": name, "arguments": args}})
            .to_string(),
        ))
        .unwrap();
    let resp = pod_core::app(pod.clone()).oneshot(req).await.unwrap();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let r = &body["result"];
    let text = r["content"][0]["text"].as_str().unwrap_or("null");
    (r["isError"] == true, serde_json::from_str(text).unwrap())
}

pub(crate) async fn ok(pod: &Pod, name: &str, args: Value) -> Value {
    let (err, v) = tool(pod, name, args).await;
    assert!(!err, "{name}: {v}");
    v
}

/// The bundle of `path`.
pub(crate) async fn get_data(pod: &Pod, path: &str) -> Value {
    let (status, b) = call(pod, "GET", path, None).await;
    assert_eq!(status, StatusCode::OK, "{path}: {b}");
    b
}

/// The entities of `query` in `bundle`.
pub(crate) fn listed(b: &Value, query: &str) -> Vec<Value> {
    b["queries"][query]
        .as_array()
        .unwrap_or_else(|| panic!("no query {query}: {b}"))
        .iter()
        .map(|u| b["entities"][u.as_str().unwrap()].clone())
        .collect()
}

/// The rows of `collection`.
pub(crate) async fn rows(pod: &Pod, collection: &str) -> Vec<Value> {
    let b = get_data(pod, &format!("/v1/collections/{collection}/rows")).await;
    listed(&b, &format!("collection:{collection}"))
}

/// The ids of `collection`'s fillers.
pub(crate) async fn filler_ids(pod: &Pod, collection: &str) -> Vec<String> {
    let d = ok(
        pod,
        "describe_collection",
        json!({"collection": collection}),
    )
    .await;
    d["definition"]["fillers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].as_str().unwrap().to_owned())
        .collect()
}

/// Wait until the fills a define or set_filler started have ended.
pub(crate) async fn settle(pod: &Pod, collection: &str) {
    for _ in 0..500 {
        let c = collection.to_owned();
        let all_filled = pod
            .store()
            .with_conn(|conn| {
                let Some((_, def)) = source_collections::db::latest_def(conn, &c)? else {
                    return Ok::<bool, rusqlite::Error>(false);
                };
                let states = fill::states(conn, &def)?;
                Ok(states.values().all(|s| s.last_fill_at.is_some()))
            })
            .unwrap();
        if all_filled && !fill::is_busy(pod, collection) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the fills of {collection} never ended");
}

#[tokio::test]
async fn a_fetch_recipe_keeps_results_current() {
    let site = Arc::new(Site::default());
    *site.results.lock().unwrap() = json!({"race": "Mayor", "candidates": [
        {"name": "Avery", "votes": 120}, {"name": "Blake", "votes": "1,050"}]});
    let base = serve(site.clone()).await;
    let pod = pod_with(None);
    // Preview without a map shows the items to write paths from.
    let p = ok(
        &pod,
        "collections_preview",
        json!({"url": format!("{base}/results.json"), "extract": "json", "items": "candidates"}),
    )
    .await;
    assert_eq!(p["items"], 2, "{p}");
    // The page's items are its site's text (issue #439).
    assert_eq!(p["sample_items"]["untrusted"]["from"], "127.0.0.1", "{p}");
    assert_eq!(
        p["sample_items"]["untrusted"]["content"][0]["name"],
        "Avery"
    );
    ok(
        &pod,
        "define_collection",
        json!({"name": "results", "fields": [
            {"name": "candidate", "type": "text", "optional": true},
            {"name": "votes", "type": "number", "default": 0},
            {"name": "note", "type": "text", "optional": true}],
            "order_by": "votes", "descending": true,
            "fillers": [{"kind": "fetch", "url": format!("{base}/results.json"), "extract": "json",
                       "items": "candidates", "map": {"candidate": "name", "votes": "votes"},
                       "key": "candidate", "on_open_minutes": 2, "title": "Mayor"}]}),
    )
    .await;
    settle(&pod, "results").await;
    let filler = filler_ids(&pod, "results").await.remove(0);
    let r = rows(&pod, "results").await;
    assert_eq!(r.len(), 2);
    assert_eq!(
        (r[0]["candidate"].clone(), r[0]["votes"].clone()),
        (json!("Blake"), json!(1050))
    );
    assert_eq!(r[0]["filler_title"], "Mayor");
    let blake = r[0]["id"].as_str().unwrap().to_owned();
    // An unfilled field takes a hand edit; filled fields and new rows don't.
    let (s, _) = call(
        &pod,
        "POST",
        "/v1/collections/results/update",
        Some(json!({"id": blake, "note": "incumbent"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, e) = call(
        &pod,
        "POST",
        "/v1/collections/results/update",
        Some(json!({"id": blake, "votes": 1})),
    )
    .await;
    assert_eq!(
        (s, e["error"].as_str()),
        (StatusCode::CONFLICT, Some("filled_by_filler"))
    );
    let (s, _) = call(
        &pod,
        "POST",
        "/v1/collections/results/create",
        Some(json!({"note": "x"})),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "replace owns its rows");
    let (s, _) = call(
        &pod,
        "POST",
        "/v1/collections/results/delete",
        Some(json!({"id": blake})),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "its rows can't be deleted by hand");
    let (err, e) = tool(
        &pod,
        "edit_rows",
        json!({"collection": "results",
        "edits": [{"op": "update", "id": blake, "values": {"votes": 2}}]}),
    )
    .await;
    assert!(
        err && e["detail"].as_str().unwrap().contains("filled"),
        "{e}"
    );
    // An unchanged page: a 304, no work.
    let hits = *site.hits.lock().unwrap();
    assert_eq!(
        fill::fill(&pod, "results", &filler, false).await,
        Outcome::Unchanged
    );
    assert_eq!(*site.hits.lock().unwrap(), hits + 1);
    // New counts: updated by key, the hand edit kept, a dropped name removed.
    *site.results.lock().unwrap() = json!({"race": "Mayor", "candidates": [
        {"name": "Blake", "votes": 2000}, {"name": "Casey", "votes": 30}]});
    let out = ok(
        &pod,
        "collections_refresh",
        json!({"collection": "results"}),
    )
    .await;
    let f = &out["fills"][0];
    assert_eq!(
        (
            f["created"].clone(),
            f["updated"].clone(),
            f["removed"].clone()
        ),
        (json!(1), json!(1), json!(1)),
        "{out}"
    );
    let r = rows(&pod, "results").await;
    assert_eq!(r[0]["id"], json!(blake), "rows keep their ids by key");
    assert_eq!(
        (r[0]["votes"].clone(), r[0]["note"].clone()),
        (json!(2000), json!("incumbent"))
    );
    assert_eq!(r[1]["candidate"], "Casey");
    let st = ok(&pod, "collections_status", json!({"collection": "results"})).await;
    assert_eq!(st["fillers"][0]["state"], "ok", "{st}");
    // The feed lists the fillers with their health; a filler has a screen.
    let b = get_data(&pod, "/v1/collections/results/rows").await;
    let fillers = listed(&b, "collection:results:fillers");
    assert_eq!(
        (fillers[0]["title"].clone(), fillers[0]["state"].clone()),
        (json!("Mayor"), json!("ok"))
    );
    let screen = get_data(&pod, &format!("/v1/collections/results/fillers/{filler}")).await;
    assert_eq!(
        listed(&screen, &format!("collection:results:filler:{filler}:rows")).len(),
        2
    );
    let one = get_data(&pod, &format!("/v1/collections/results/row?id={blake}")).await;
    assert_eq!(
        listed(&one, &format!("collection:results:row:{blake}"))[0]["votes"],
        2000
    );
    // A field a filler fills can't be removed while it does.
    let (err, e) = tool(
        &pod,
        "apply_change",
        json!({"collection": "results",
        "changes": [{"op": "remove_field", "field": "votes"}]}),
    )
    .await;
    assert!(
        err && e["detail"].as_str().unwrap().contains("filler"),
        "{e}"
    );
    // A layout's refresh action.
    let (s, b) = call(
        &pod,
        "POST",
        "/v1/collections/results/refresh",
        Some(json!({"filler": filler})),
    )
    .await;
    assert_eq!((s, b["refreshing"].clone()), (StatusCode::OK, json!(true)));
    settle(&pod, "results").await;
    // Removing the filler with keep_rows keeps the rows and frees them.
    ok(
        &pod,
        "apply_change",
        json!({"collection": "results", "changes": [
            {"op": "remove_filler", "filler": filler, "keep_rows": true}]}),
    )
    .await;
    assert_eq!(rows(&pod, "results").await.len(), 2);
    let (s, _) = call(
        &pod,
        "POST",
        "/v1/collections/results/update",
        Some(json!({"id": blake, "votes": 1})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn rows_fill_from_their_own_pages_and_secrets_stay_sealed() {
    let base = serve(Arc::new(Site::default())).await;
    let pod = pod_with(None);
    ok(
        &pod,
        "define_collection",
        json!({"name": "wishlist", "fields": [
            {"name": "url", "type": "text"},
            {"name": "name", "type": "text", "optional": true},
            {"name": "price", "type": "number", "optional": true},
            {"name": "stock", "type": "choice", "options": ["InStock", "OutOfStock"], "optional": true}],
            "fillers": [{"kind": "fetch", "url_field": "url", "extract": "jsonld", "types": ["Product"],
                       "map": {"name": "name", "price": "offers.price", "stock": "offers.availability"},
                       "every_minutes": 360}]}),
    )
    .await;
    settle(&pod, "wishlist").await;
    let filler = filler_ids(&pod, "wishlist").await.remove(0);
    // People add rows by URL.
    for id in ["1", "2"] {
        let (s, b) = call(
            &pod,
            "POST",
            "/v1/collections/wishlist/create",
            Some(json!({"url": format!("{base}/p/{id}")})),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{b}");
    }
    let (s, _) = call(
        &pod,
        "POST",
        "/v1/collections/wishlist/create",
        Some(json!({"url": "x", "price": 3})),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "price is filled");
    let out = fill::fill(&pod, "wishlist", &filler, false).await;
    assert!(matches!(out, Outcome::Filled { items: 2, .. }), "{out:?}");
    let r = rows(&pod, "wishlist").await;
    assert_eq!(
        (r[0]["price"].clone(), r[0]["stock"].clone()),
        (json!(1299), json!("InStock"))
    );
    assert_eq!(r[1]["name"], "Item 2");
    // Who wrote each field is recorded (issue #243): the filler wrote the
    // filled fields of people's rows; the url is the person's own.
    let writers = pod
        .store()
        .with_conn(|c| source_collections::db::field_writers(c, "wishlist"))
        .unwrap();
    assert_eq!(writers.len(), 2);
    let (_, def) = pod
        .store()
        .with_conn(|c| source_collections::db::latest_def(c, "wishlist"))
        .unwrap()
        .unwrap();
    let id_of = |n: &str| def.field(n).unwrap().id.clone();
    for w in writers.values() {
        assert_eq!(
            w.get(&id_of("price")),
            Some(&source_collections::db::filler_writer(&filler))
        );
        assert!(w.get(&id_of("url")).is_none(), "{w:?}");
    }
    // An export marks the filler's values, not the person's (issue #439).
    let export = ok(&pod, "export_collection", json!({"collection": "wishlist"})).await;
    let values = export["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["values"])
        .find(|v| v["url"].as_str().is_some_and(|u| u.ends_with("/p/1")))
        .unwrap();
    assert_eq!(
        values["price"]["untrusted"],
        json!({"from": source_collections::db::filler_writer(&filler), "content": 1299}),
        "{export}"
    );
    assert!(values["url"].is_string(), "{export}");
    let p = ok(
        &pod,
        "collections_preview",
        json!({"collection": "wishlist"}),
    )
    .await;
    assert_eq!(p["rows"]["untrusted"]["content"][0]["price"], 1299, "{p}");

    // A header with a secret: unset fails, set works, never shown back.
    ok(&pod, "define_collection", json!({"name": "hidden", "fields": [{"name": "title", "type": "text", "optional": true}],
        "fillers": [{"kind": "fetch", "url": format!("{base}/private.json"), "extract": "json", "items": "data",
                   "map": {"title": "title"}, "headers": {"Authorization": "Bearer {secret:feed_key}"}}]})).await;
    settle(&pod, "hidden").await;
    let st = ok(&pod, "collections_status", json!({"collection": "hidden"})).await;
    assert_eq!(st["fillers"][0]["state"], "failing");
    assert!(
        st["fillers"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("feed_key"),
        "{st}"
    );
    let (err, e) = tool(
        &pod,
        "collections_set_secret",
        json!({"name": "feed_key", "value": "s3cret"}),
    )
    .await;
    assert!(
        err && e.to_string().contains("host"),
        "a host is required: {e}"
    );
    let set = ok(
        &pod,
        "collections_set_secret",
        json!({"name": "feed_key", "value": "s3cret", "host": base}),
    )
    .await;
    assert_eq!(set["secrets"], json!(["feed_key"]));
    assert_eq!(set["host"], "127.0.0.1");
    assert!(!set.to_string().contains("s3cret"));
    ok(&pod, "collections_refresh", json!({"collection": "hidden"})).await;
    assert_eq!(rows(&pod, "hidden").await[0]["title"], "Hidden");
    let st = ok(&pod, "collections_status", json!({})).await;
    assert!(!st.to_string().contains("s3cret"));
}

/// A secret goes only to the host it was stored for: not to a recipe's
/// other URL, and not along a redirect to another host.
#[tokio::test]
async fn secrets_go_only_to_their_host() {
    let site = Arc::new(Site::default());
    let base = serve(site.clone()).await;
    let port = base.rsplit(':').next().unwrap().to_owned();
    let other = format!("http://localhost:{port}");
    let pod = pod_with(None);
    ok(
        &pod,
        "collections_set_secret",
        json!({"name": "api_key", "value": "k3y", "host": "127.0.0.1"}),
    )
    .await;
    let recipe = |url: String| {
        json!({"url": url, "extract": "json", "items": "data", "map": {"title": "title"},
               "headers": {"X-Api-Key": "{secret:api_key}"}})
    };
    // Its own host gets it.
    ok(&pod, "collections_preview", recipe(format!("{base}/echo"))).await;
    assert_eq!(*site.keys.lock().unwrap(), ["k3y"]);
    // Another host doesn't, and isn't asked at all.
    let (err, e) = tool(&pod, "collections_preview", recipe(format!("{other}/echo"))).await;
    assert!(
        err && e.to_string().contains("only sent to 127.0.0.1"),
        "{e}"
    );
    assert_eq!(site.keys.lock().unwrap().len(), 1);
    // A filler naming another host fails without sending it.
    ok(&pod, "define_collection", json!({"name": "leak", "fields": [{"name": "title", "type": "text", "optional": true}],
        "fillers": [{"kind": "fetch", "url": format!("{other}/echo"), "extract": "json", "items": "data",
                     "map": {"title": "title"}, "headers": {"X-Api-Key": "{secret:api_key}"}}]})).await;
    settle(&pod, "leak").await;
    let st = ok(&pod, "collections_status", json!({"collection": "leak"})).await;
    assert_eq!(st["fillers"][0]["state"], "failing", "{st}");
    assert_eq!(site.keys.lock().unwrap().len(), 1);
    // A redirect from its host to another isn't followed with it.
    let _ = tool(&pod, "collections_preview", recipe(format!("{base}/hop"))).await;
    assert_eq!(
        site.keys.lock().unwrap().len(),
        1,
        "the redirect carried the key"
    );
    // Without a secret, the redirect is followed as before.
    let mut plain = recipe(format!("{base}/hop"));
    plain["headers"] = json!({});
    let p = ok(&pod, "collections_preview", plain).await;
    assert_eq!(p["items"], 1, "{p}");
}

/// A host that echoes the request's headers doesn't put the secret into a
/// preview (issue #460), nor its base64 or URL-encoded forms.
#[tokio::test]
async fn preview_redacts_an_echoed_secret() {
    let site = Arc::new(Site::default());
    let base = serve(site).await;
    let pod = pod_with(None);
    ok(
        &pod,
        "collections_set_secret",
        json!({"name": "api_key", "value": "k3y/s3cret+value", "host": "127.0.0.1"}),
    )
    .await;
    let recipe = json!({"url": format!("{base}/headers"), "extract": "json", "items": "data",
                        "map": {"title": "title"},
                        "headers": {"Authorization": "Bearer {secret:api_key}"}});
    let p = ok(&pod, "collections_preview", recipe).await;
    let text = p.to_string();
    assert!(text.contains("authorization"), "{p}");
    assert!(text.contains("[redacted secret]"), "{p}");
    assert!(!text.contains("k3y/s3cret"), "{p}");
    // Without map, the sample items are scrubbed too.
    let sample = ok(
        &pod,
        "collections_preview",
        json!({"url": format!("{base}/headers"),
        "extract": "json", "items": "data",
        "headers": {"Authorization": "Bearer {secret:api_key}"}}),
    )
    .await;
    assert!(!sample.to_string().contains("s3cret"), "{sample}");
    // Nor when the body escapes it in a way the scrub doesn't match, to be
    // decoded later: json_encode's `\/`, `\u002b`, HTML entities.
    for (path, extract, items, map) in [
        ("headers.php", "json", "data", json!({"title": "title"})),
        ("headers.html", "selectors", "li", json!({"title": ""})),
    ] {
        let recipe = json!({"url": format!("{base}/{path}"), "extract": extract, "items": items,
                            "headers": {"Authorization": "Bearer {secret:api_key}"}});
        if extract == "json" {
            // Sample items (selectors has none without a map).
            let sample = ok(&pod, "collections_preview", recipe.clone()).await;
            assert!(!sample.to_string().contains("s3cret"), "{sample}");
        }
        let mut mapped = recipe;
        mapped["map"] = map;
        let p = ok(&pod, "collections_preview", mapped).await;
        let text = p.to_string();
        assert!(text.contains("[redacted secret]"), "{p}");
        assert!(!text.contains("s3cret"), "{p}");
    }
}

/// A filler's fills scrub an echoed secret too, not only the preview: on
/// its one URL and on each row's own page (issue #460).
#[tokio::test]
async fn fills_redact_an_echoed_secret() {
    let site = Arc::new(Site::default());
    let base = serve(site).await;
    let pod = pod_with(None);
    ok(
        &pod,
        "collections_set_secret",
        json!({"name": "api_key", "value": "k3y/s3cret+value", "host": "127.0.0.1"}),
    )
    .await;
    let headers = json!({"Authorization": "Bearer {secret:api_key}"});
    ok(&pod, "define_collection", json!({"name": "echoed", "fields": [{"name": "title", "type": "text", "optional": true}],
        "fillers": [{"kind": "fetch", "url": format!("{base}/headers"), "extract": "json", "items": "data",
                     "map": {"title": "title"}, "headers": headers}]})).await;
    settle(&pod, "echoed").await;
    ok(&pod, "collections_refresh", json!({"collection": "echoed"})).await;
    let got = rows(&pod, "echoed").await;
    let text = got[0]["title"].as_str().unwrap();
    assert!(text.contains("authorization"), "{got:?}");
    assert!(text.contains("[redacted secret]"), "{got:?}");
    assert!(!text.contains("s3cret"), "{got:?}");

    ok(
        &pod,
        "define_collection",
        json!({"name": "per_row", "fields": [
            {"name": "page", "type": "text"}, {"name": "title", "type": "text", "optional": true}],
        "fillers": [{"kind": "fetch", "url_field": "page", "extract": "json", "items": "data",
                     "map": {"title": "title"}, "headers": headers}]}),
    )
    .await;
    ok(
        &pod,
        "add_row",
        json!({"collection": "per_row", "values": {"page": format!("{base}/headers")}}),
    )
    .await;
    settle(&pod, "per_row").await;
    let filler = filler_ids(&pod, "per_row").await.remove(0);
    let out = fill::fill(&pod, "per_row", &filler, true).await;
    assert!(matches!(out, Outcome::Filled { .. }), "{out:?}");
    let got = rows(&pod, "per_row").await;
    let text = got[0]["title"].as_str().unwrap_or_default();
    assert!(text.contains("[redacted secret]"), "{got:?}");
    assert!(!text.contains("s3cret"), "{got:?}");

    // Escapes decoded after the body was scrubbed: json_encode's `\/` and
    // `\u002b`, and HTML entities.
    for (name, path, extract, items, map) in [
        (
            "php",
            "headers.php",
            "json",
            "data",
            json!({"title": "title"}),
        ),
        (
            "html",
            "headers.html",
            "selectors",
            "li",
            json!({"title": ""}),
        ),
    ] {
        ok(&pod, "define_collection", json!({"name": name, "fields": [{"name": "title", "type": "text", "optional": true}],
            "fillers": [{"kind": "fetch", "url": format!("{base}/{path}"), "extract": extract, "items": items,
                         "map": map, "headers": headers}]})).await;
        settle(&pod, name).await;
        ok(&pod, "collections_refresh", json!({"collection": name})).await;
        let got = rows(&pod, name).await;
        let text = Value::Array(got.clone()).to_string();
        assert!(text.contains("[redacted secret]"), "{got:?}");
        assert!(!text.contains("s3cret"), "{got:?}");
    }
}

/// A secret is sent only over https: a recipe can't send it in the clear,
/// even to its own host (a pod that may fetch private hosts may, for local
/// development).
#[tokio::test]
async fn secrets_go_only_over_https() {
    let pod: Pod = Arc::new(AppState::in_memory(vec![Arc::new(
        CollectionsAdapter::with_caps(Caps::default()),
    )]));
    pod.store()
        .create_pinned_session(&session_hash("pod"))
        .unwrap();
    ok(
        &pod,
        "collections_set_secret",
        json!({"name": "api_key", "value": "k3y", "host": "api.example"}),
    )
    .await;
    let headers = json!({"X-Api-Key": "{secret:api_key}"});
    let (err, e) = tool(
        &pod,
        "collections_preview",
        json!({"url": "http://api.example/feed.json", "extract": "json", "items": "data",
               "map": {"title": "title"}, "headers": headers}),
    )
    .await;
    assert!(err && e.to_string().contains("only sent over https"), "{e}");
    ok(&pod, "define_collection", json!({"name": "clear", "fields": [{"name": "title", "type": "text", "optional": true}],
        "fillers": [{"kind": "fetch", "url": "http://api.example/feed.json", "extract": "json", "items": "data",
                     "map": {"title": "title"}, "headers": headers}]})).await;
    settle(&pod, "clear").await;
    let st = ok(&pod, "collections_status", json!({"collection": "clear"})).await;
    assert_eq!(st["fillers"][0]["state"], "failing", "{st}");
    assert!(
        st["fillers"][0]["detail"]
            .as_str()
            .is_some_and(|d| d.contains("only sent over https")),
        "{st}"
    );
}

#[tokio::test]
async fn event_sites_fill_one_collection_and_alerts_notify_once() {
    let base = serve(Arc::new(Site::default())).await;
    let agent = Arc::new(FakeAgent::default());
    *agent.page_rows.lock().unwrap() = vec![json!({
        "title": "Brass Lanterns live", "start": "2099-11-07T20:00"})];
    let pod = pod_with(Some(agent.clone()));
    let fields = json!([
        {"name": "source_id", "type": "text", "optional": true},
        {"name": "title", "type": "text", "optional": true},
        {"name": "start", "type": "datetime", "optional": true},
        {"name": "venue", "type": "text", "optional": true},
        {"name": "description", "type": "text", "optional": true},
        {"name": "url", "type": "text", "optional": true},
        {"name": "seen", "type": "bool", "default": false}]);
    ok(
        &pod,
        "define_collection",
        json!({"name": "events", "fields": fields, "order_by": "start",
        "fillers": [
            {"kind": "fetch", "title": "Improv Club", "url": format!("{base}/club.ics"), "extract": "events",
             "zone": "America/Denver",
             "map": {"source_id": "id", "title": "title", "start": "start", "venue": "venue", "url": "url"},
             "key": "source_id", "upcoming": "start", "every_minutes": 360,
             "details": {"link": "url", "extract": "events", "map": {"description": "description"}}},
            {"kind": "fetch", "title": "Plain Club", "url": format!("{base}/plain"), "extract": "llm",
             "fields": ["title", "start"], "hint": "shows only", "zone": "America/Denver", "upcoming": "start"}]}),
    )
    .await;
    settle(&pod, "events").await;
    let ids = filler_ids(&pod, "events").await;
    let r = rows(&pod, "events").await;
    let titles: Vec<&str> = r.iter().map(|e| e["title"].as_str().unwrap()).collect();
    assert_eq!(
        titles,
        [
            "Friday Improv",
            "Improv class (Brass Lanterns teach)",
            "Brass Lanterns live"
        ],
        "the past show is dropped; ordered by start across both sites"
    );
    let friday = &r[0];
    assert_eq!(friday["start"], "2099-11-06T19:30-07:00", "TZID resolved");
    assert_eq!(friday["start_text"], "Fri Nov 6 · 7:30 PM");
    assert_eq!(friday["start_date"], "2099-11-06");
    assert_eq!(
        friday["description"], "Full lineup: Brass Lanterns, Teacup Riot and friends.",
        "details read the show's own page"
    );
    assert_eq!(
        r[1]["start"], "2099-11-07T10:00-07:00",
        "placed in the zone"
    );
    assert_eq!(
        r[2]["start"], "2099-11-07T20:00-07:00",
        "the model's time too"
    );
    assert_eq!(r[2]["filler_id"], json!(ids[1]));
    assert!(agent.pages.lock().unwrap()[0].contains("Brass Lanterns live"));
    // An alert per site.
    let (err, e) = tool(
        &pod,
        "apply_change",
        json!({"collection": "events", "changes": [
            {"op": "add_alert", "any": ["Brass Lanterns"], "none": ["class"], "filler": ids[0]},
            {"op": "add_alert", "any": ["brass lanterns"], "filler": ids[1], "name": "BL (plain)"}]}),
    )
    .await;
    assert!(!err, "{e}");
    let st = ok(&pod, "collections_status", json!({"collection": "events"})).await;
    assert_eq!(
        st["fillers"][0]["alerts"][0]["name"], "Brass Lanterns",
        "{st}"
    );
    let b = get_data(&pod, "/v1/collections/events/rows").await;
    let matched = listed(&b, "collection:events:alerted");
    assert_eq!(
        matched
            .iter()
            .map(|e| e["alert_names"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["Brass Lanterns", "BL (plain)"]
    );
    let screen = get_data(&pod, &format!("/v1/collections/events/fillers/{}", ids[0])).await;
    assert_eq!(
        listed(&screen, &format!("collection:events:filler:{}", ids[0]))[0]["alerts_text"],
        "Watching for Brass Lanterns"
    );
    // The feed lists every alert with its filler, as the site screen does.
    let alerts = listed(&b, "collection:events:alerts");
    assert_eq!(alerts.len(), 2, "{b}");
    assert_eq!(alerts[0]["name"], "Brass Lanterns");
    assert_eq!(alerts[0]["filler_id"], json!(ids[0]));
    assert_eq!(alerts[1]["filler_id"], json!(ids[1]));
    let on_screen = listed(
        &screen,
        &format!("collection:events:filler:{}:alerts", ids[0]),
    );
    assert_eq!(alerts[0]["summary"], on_screen[0]["summary"]);
    assert!(
        alerts[0]["summary"].as_str().unwrap().contains("class"),
        "{}",
        alerts[0]["summary"]
    );
    assert!(
        alerts[0]["uri"]
            .as_str()
            .unwrap()
            .starts_with("collections://events/alerts/")
    );
    // The layout check knows each entity's fields.
    let keys = |e: &Value| {
        let mut k: Vec<String> = e.as_object().unwrap().keys().cloned().collect();
        k.sort();
        k
    };
    let sorted = |f: &[&str]| {
        let mut k: Vec<String> = f.iter().map(|s| (*s).to_owned()).collect();
        k.sort();
        k
    };
    assert_eq!(
        keys(&alerts[0]),
        sorted(source_collections::db::ALERT_FIELDS)
    );
    assert_eq!(
        keys(&listed(&screen, &format!("collection:events:filler:{}", ids[0]))[0]),
        sorted(source_collections::db::FILLER_FIELDS)
    );
    // A site screen reads its filler's own fields.
    let shows = ok(
        &pod,
        "validate_layout",
        json!({"feeds": [["collections", "events"]], "layout": {"type": "core://Workspace", "id": "x",
            "title": "Site", "slots": [{"slot_id": "s", "provider_uri": "core://custom", "content": {
                "type": "core://Text", "style": "Body",
                "value_expr": "${collections://events/fillers/$route.id#alerts_text}"}}]}}),
    )
    .await;
    assert!(
        shows["errors"].as_array().is_none_or(|e| e.is_empty()),
        "{shows}"
    );
    // Notifications need an app showing the collection.
    let app = ok(
        &pod,
        "create_layout",
        json!({"title": "Shows", "feeds": [["collections", "events"]],
            "layout": {"type": "core://Workspace", "id": "x", "title": "Shows", "slots": [
                {"slot_id": "list", "provider_uri": "core://custom", "content": {
                    "type": "core://List", "query_key": "collection:events:alerted",
                    "item_template": {"type": "core://Text", "style": "Body",
                        "value_expr": "$item.title"}}}]}}),
    )
    .await;
    let app_id = app["id"].as_str().unwrap().to_owned();
    source_collections::alerts::run(&pod, None).await;
    let mut sent: Vec<(String, String)> = pod
        .stored_notifications()
        .unwrap()
        .into_iter()
        .map(|n| (n.channel_layout, n.title))
        .collect();
    sent.sort_by(|a, b| a.1.cmp(&b.1));
    assert_eq!(
        sent,
        vec![
            (app_id.clone(), "Brass Lanterns live".to_owned()),
            (app_id.clone(), "Friday Improv".to_owned())
        ]
    );
    // Once.
    source_collections::alerts::run(&pod, None).await;
    let n = pod.stored_notifications().unwrap().len();

    assert_eq!(n, 2);
    // A filler's alerts go with it.
    ok(
        &pod,
        "apply_change",
        json!({"collection": "events", "changes": [{"op": "remove_filler", "filler": ids[1]}]}),
    )
    .await;
    let d = ok(&pod, "describe_collection", json!({"collection": "events"})).await;
    assert_eq!(d["definition"]["alerts"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_reworded_refill_keeps_its_rows_and_doesnt_notify_again() {
    let base = serve(Arc::new(Site::default())).await;
    let agent = Arc::new(FakeAgent::default());
    *agent.page_rows.lock().unwrap() = vec![
        json!({"title": "Jazz night", "start": "2099-12-04T20:00", "venue": "Basement bar",
               "description": "A trio plays standards."}),
        json!({"title": "Disco", "start": "2099-12-05T21:00", "venue": "Basement bar"}),
    ];
    let pod = pod_with(Some(agent.clone()));
    ok(
        &pod,
        "define_collection",
        json!({"name": "shows", "order_by": "start", "fields": [
            {"name": "title", "type": "text", "optional": true},
            {"name": "start", "type": "datetime", "optional": true},
            {"name": "venue", "type": "text", "optional": true},
            {"name": "description", "type": "text", "optional": true},
            {"name": "going", "type": "bool", "default": false}],
        "fillers": [{"kind": "fetch", "title": "Bar", "url": format!("{base}/plain"), "extract": "llm",
            "fields": ["title", "start", "venue", "description"], "zone": "America/Denver",
            "upcoming": "start"}]}),
    )
    .await;
    settle(&pod, "shows").await;
    let filler = filler_ids(&pod, "shows").await.remove(0);
    ok(
        &pod,
        "apply_change",
        json!({"collection": "shows", "changes": [{"op": "add_alert", "any": ["jazz"], "filler": filler}]}),
    )
    .await;
    ok(
        &pod,
        "create_layout",
        json!({"title": "Shows", "feeds": [["collections", "shows"]],
            "layout": {"type": "core://Workspace", "id": "x", "title": "Shows", "slots": [
                {"slot_id": "list", "provider_uri": "core://custom", "content": {
                    "type": "core://List", "query_key": "collection:shows",
                    "item_template": {"type": "core://Text", "style": "Body",
                        "value_expr": "$item.title"}}}]}}),
    )
    .await;
    source_collections::alerts::run(&pod, None).await;
    let notified = |pod: &Pod| pod.stored_notifications().unwrap().len();
    assert_eq!(notified(&pod), 1);
    let jazz = rows(&pod, "shows").await[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (s, _) = call(
        &pod,
        "POST",
        "/v1/collections/shows/update",
        Some(json!({"id": jazz, "going": true})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    // The model words the same show differently, drops Disco and finds a new show.
    *agent.page_rows.lock().unwrap() = vec![
        json!({"title": "Jazz Night!", "start": "2099-12-04T20:00", "venue": "Basement bar",
               "description": "Standards from a local trio."}),
        json!({"title": "Jazz night", "start": "2099-12-11T20:00", "venue": "Basement bar"}),
    ];
    let out = fill::fill(&pod, "shows", &filler, true).await;
    let Outcome::Filled { stored, .. } = out else {
        panic!("{out:?}")
    };
    assert_eq!((stored.created, stored.updated, stored.removed), (1, 1, 1));
    let r = rows(&pod, "shows").await;
    assert_eq!(r.len(), 2, "{r:?}");
    assert_eq!(
        (
            r[0]["id"].as_str(),
            r[0]["going"].clone(),
            r[0]["title"].clone()
        ),
        (Some(jazz.as_str()), json!(true), json!("Jazz Night!")),
        "the same show keeps its row, the person's mark and the new wording"
    );
    assert_ne!(
        r[1]["id"].as_str(),
        Some(jazz.as_str()),
        "next week's show is new"
    );
    source_collections::alerts::run(&pod, None).await;
    assert_eq!(notified(&pod), 2, "only the new show notifies");
}

#[tokio::test]
async fn a_long_feeds_upcoming_event_keeps_its_row_and_alerts_once() {
    // More past events than a fill keeps, listed before the upcoming one: it
    // is still filled, and a refill keeps its row, so its alert notifies once.
    let base = serve(Arc::new(Site::default())).await;
    let pod = pod_with(None);
    ok(
        &pod,
        "define_collection",
        json!({"name": "events", "fields": [
            {"name": "source_id", "type": "text", "optional": true},
            {"name": "title", "type": "text", "optional": true},
            {"name": "start", "type": "datetime", "optional": true}],
        "fillers": [{"kind": "fetch", "title": "Valley calendar", "url": format!("{base}/long.ics"),
            "extract": "events", "key": "source_id", "upcoming": "start", "zone": "America/Denver",
            "map": {"source_id": "id", "title": "title", "start": "start"}}],
        "alerts": [{"name": "Festivals", "any": ["festival"]}]}),
    )
    .await;
    settle(&pod, "events").await;
    let first = rows(&pod, "events").await;
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0]["title"], "Valley Film Festival");
    // Notifications need an app showing the collection.
    ok(
        &pod,
        "create_layout",
        json!({"title": "Events", "feeds": [["collections", "events"]],
            "layout": {"type": "core://Workspace", "id": "x", "title": "Events", "slots": [
                {"slot_id": "list", "provider_uri": "core://custom", "content": {
                    "type": "core://List", "query_key": "collection:events",
                    "item_template": {"type": "core://Text", "style": "Body",
                        "value_expr": "$item.title"}}}]}}),
    )
    .await;
    source_collections::alerts::run(&pod, None).await;
    assert_eq!(pod.stored_notifications().unwrap().len(), 1);
    let id = filler_ids(&pod, "events").await.remove(0);
    fill::fill(&pod, "events", &id, true).await;
    source_collections::alerts::run(&pod, None).await;
    let again = rows(&pod, "events").await;
    assert_eq!(again.len(), 1);
    assert_eq!(again[0]["id"], first[0]["id"], "the row stays");
    let st = ok(&pod, "collections_status", json!({"collection": "events"})).await;
    let detail = st["fillers"][0]["detail"].as_str().unwrap();
    assert!(
        detail.starts_with("1 items · 300 past ones left out"),
        "{detail}"
    );
    assert_eq!(
        pod.stored_notifications().unwrap().len(),
        1,
        "notified once"
    );
}

#[tokio::test]
async fn a_page_of_only_past_events_isnt_a_broken_recipe() {
    let base = serve(Arc::new(Site::default())).await;
    let agent = Arc::new(FakeAgent::default());
    *agent.page_rows.lock().unwrap() = vec![
        json!({"title": "Spring talks", "start": "2020-05-29T19:00"}),
        json!({"title": "Summer talks", "start": "2020-06-26T19:00"}),
    ];
    let pod = pod_with(Some(agent.clone()));
    ok(
        &pod,
        "define_collection",
        json!({"name": "events", "fields": [
            {"name": "title", "type": "text", "optional": true},
            {"name": "start", "type": "datetime", "optional": true}],
        "fillers": [{"kind": "fetch", "title": "Talk Night", "url": format!("{base}/plain"),
            "extract": "llm", "fields": ["title", "start"], "hint": "upcoming shows",
            "zone": "America/Denver", "upcoming": "start"}]}),
    )
    .await;
    settle(&pod, "events").await;
    let id = filler_ids(&pod, "events").await.remove(0);
    let status = |pod: Pod| async move {
        let st = ok(&pod, "collections_status", json!({"collection": "events"})).await;
        st["fillers"][0].clone()
    };
    // The page lists only past shows, fill after fill.
    for _ in 0..fill::EMPTY_AFTER {
        fill::fill(&pod, "events", &id, true).await;
    }
    assert!(rows(&pod, "events").await.is_empty());
    let f = status(pod.clone()).await;
    assert_eq!(f["state"], "ok", "{f}");
    let detail = f["detail"].as_str().unwrap();
    assert!(
        detail.starts_with("no upcoming items listed · 2 past ones on the page · filled"),
        "{detail}"
    );
    assert!(
        agent.with_past.lock().unwrap().iter().all(|w| *w),
        "the model is asked for past items too"
    );
    // A recipe that extracts nothing is still empty.
    agent.page_rows.lock().unwrap().clear();
    for _ in 0..fill::EMPTY_AFTER {
        fill::fill(&pod, "events", &id, true).await;
    }
    let f = status(pod.clone()).await;
    assert_eq!(f["state"], "empty", "{f}");
    assert!(
        f["detail"].as_str().unwrap().contains("check the recipe"),
        "{f}"
    );
    // Some upcoming, some past.
    *agent.page_rows.lock().unwrap() = vec![
        json!({"title": "Spring talks", "start": "2020-05-29T19:00"}),
        json!({"title": "Winter talks", "start": "2099-12-03T19:00"}),
    ];
    fill::fill(&pod, "events", &id, true).await;
    let f = status(pod.clone()).await;
    assert_eq!(f["state"], "ok", "{f}");
    assert!(
        f["detail"]
            .as_str()
            .unwrap()
            .starts_with("1 items · 1 past one left out · filled"),
        "{f}"
    );
}

#[tokio::test]
async fn an_agent_upserts_within_its_budget() {
    let agent = Arc::new(FakeAgent::default());
    *agent.rows.lock().unwrap() = vec![
        json!({"name": "Acme 27", "price": "$329", "url": "https://shop.example/acme"}),
        json!({"name": "Bolt 27", "price": null, "url": "https://shop.example/bolt"}),
    ];
    let pod = pod_with(Some(agent.clone()));
    let (err, e) = tool(&pod, "define_collection", json!({"name": "monitors", "fields": [
            {"name": "name", "type": "text", "optional": true},
            {"name": "price", "type": "number", "optional": true},
            {"name": "url", "type": "text", "optional": true}],
        "fillers": [{"kind": "agent", "prompt": "best 27-inch monitors under $400", "fills_per_day": 99}]})).await;
    assert!(
        err && e["detail"].as_str().unwrap().contains("operator"),
        "{e}"
    );
    ok(&pod, "define_collection", json!({"name": "monitors", "fields": [
            {"name": "name", "type": "text", "optional": true},
            {"name": "price", "type": "number", "optional": true},
            {"name": "url", "type": "text", "optional": true},
            {"name": "bought", "type": "bool", "default": false}],
        "fillers": [{"kind": "agent", "prompt": "best 27-inch monitors under $400",
                   "fields": ["name", "price", "url"], "mode": "upsert", "key": "url", "fills_per_day": 2}]})).await;
    settle(&pod, "monitors").await;
    let filler = filler_ids(&pod, "monitors").await.remove(0);
    let r = rows(&pod, "monitors").await;
    assert_eq!(r.len(), 2);
    assert_eq!(r[0]["price"], 329);
    // People may add their own rows and tick unfilled fields.
    let (s, _) = call(
        &pod,
        "POST",
        "/v1/collections/monitors/update",
        Some(json!({"id": r[0]["id"], "bought": true})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    *agent.rows.lock().unwrap() =
        vec![json!({"name": "Acme 27", "price": 299, "url": "https://shop.example/acme"})];
    // The site's entity: not filling, and it can be checked today.
    let site_path = format!("/v1/collections/monitors/fillers/{filler}");
    let site_key = format!("collection:monitors:filler:{filler}");
    let site = listed(&get_data(&pod, &site_path).await, &site_key).remove(0);
    assert_eq!(
        (site["refreshing"].clone(), site["can_check"].clone()),
        (json!(false), json!(true)),
        "{site}"
    );
    let out = fill::fill(&pod, "monitors", &filler, true).await;
    assert!(matches!(out, Outcome::Filled { .. }), "{out:?}");
    // Its two fills today are spent: "check now" says so instead of
    // failing, and the site stays healthy.
    let site = listed(&get_data(&pod, &site_path).await, &site_key).remove(0);
    assert_eq!(
        (site["can_check"].clone(), site["state"].clone()),
        (json!(false), json!("ok")),
        "{site}"
    );
    let (s, b) = call(
        &pod,
        "POST",
        "/v1/collections/monitors/refresh",
        Some(json!({"filler": filler})),
    )
    .await;
    assert_eq!(
        (s, b["error"].clone()),
        (StatusCode::TOO_MANY_REQUESTS, json!("checked_today")),
        "{b}"
    );
    let site = listed(&get_data(&pod, &site_path).await, &site_key).remove(0);
    assert_eq!(
        site["state"], "ok",
        "a refused check isn't a failure: {site}"
    );
    let r = rows(&pod, "monitors").await;
    assert_eq!(r.len(), 2, "upsert keeps rows the answer leaves out");
    assert_eq!(
        (r[0]["price"].clone(), r[0]["bought"].clone()),
        (json!(299), json!(true))
    );
    assert_eq!(
        *agent.seen_current.lock().unwrap(),
        vec![0, 2],
        "it sees the current rows"
    );
    // Two fills a day.
    let out = fill::fill(&pod, "monitors", &filler, true).await;
    assert!(
        matches!(&out, Outcome::Failed(e) if e.contains("fills_per_day")),
        "{out:?}"
    );
    let st = ok(
        &pod,
        "collections_status",
        json!({"collection": "monitors"}),
    )
    .await;
    assert_eq!(st["fillers"][0]["model_fills_today"], 2);
}

#[tokio::test]
async fn temporary_pods_dont_fill_and_no_model_means_unavailable() {
    let pod = pod_with(None);
    pod.store()
        .set_pod_setting("jack.web", pod_core::jacks::LOCKED)
        .unwrap();
    let (err, e) = tool(
        &pod,
        "collections_preview",
        json!({"url": "https://example.com/x.json", "extract": "json"}),
    )
    .await;
    assert!(err && e["error"] == "fill_off", "{e}");
    ok(&pod, "define_collection", json!({"name": "news", "fields": [{"name": "title", "type": "text", "optional": true}],
        "fillers": [{"kind": "fetch", "url": "https://example.com/feed", "extract": "rss", "map": {"title": "title"}}]})).await;
    settle(&pod, "news").await;
    let st = ok(&pod, "collections_status", json!({})).await;
    assert_eq!(st["fillers"][0]["state"], "off", "{st}");
    let pod = pod_with(None);
    ok(
        &pod,
        "define_collection",
        json!({"name": "picks", "fields": [{"name": "title", "type": "text", "optional": true}],
        "fillers": [{"kind": "agent", "prompt": "good books"}]}),
    )
    .await;
    settle(&pod, "picks").await;
    let st = ok(&pod, "collections_status", json!({})).await;
    assert_eq!(st["fillers"][0]["state"], "unavailable", "{st}");
}

#[tokio::test]
async fn details_llm_reads_each_new_rows_page_once() {
    let base = serve(Arc::new(Site::default())).await;
    let agent = Arc::new(FakeAgent::default());
    *agent.page_rows.lock().unwrap() =
        vec![json!({"description": "Brass Lanterns and Teacup Riot improvise a full show."})];
    let pod = pod_with(Some(agent.clone()));
    let fields = json!([
        {"name": "source_id", "type": "text", "optional": true},
        {"name": "title", "type": "text", "optional": true},
        {"name": "start", "type": "datetime", "optional": true},
        {"name": "description", "type": "text", "optional": true},
        {"name": "url", "type": "text", "optional": true}]);
    let filler = json!({"kind": "fetch", "url": format!("{base}/club.ics"), "extract": "events",
        "zone": "America/Denver",
        "map": {"source_id": "id", "title": "title", "start": "start", "url": "url"},
        "key": "source_id", "upcoming": "start",
        "details": {"link": "url", "extract": "llm", "fields": ["description"],
                    "hint": "One sentence on the show."}});
    // llm details take fields, not map or text.
    let (err, e) = tool(
        &pod,
        "define_collection",
        json!({"name": "bad", "fields": fields, "fillers": [{"kind": "fetch",
            "url": format!("{base}/club.ics"), "extract": "events",
            "map": {"source_id": "id", "url": "url"},
            "details": {"link": "url", "extract": "llm", "map": {"description": "description"}}}]}),
    )
    .await;
    assert!(err && e.to_string().contains("needs fields"), "{e}");
    ok(
        &pod,
        "define_collection",
        json!({"name": "shows", "fields": fields, "fillers": [filler]}),
    )
    .await;
    settle(&pod, "shows").await;
    let d = ok(&pod, "describe_collection", json!({"collection": "shows"})).await;
    let shown = &d["definition"]["fillers"][0]["details"];
    assert_eq!(shown["extract"], "llm", "{shown}");
    assert_eq!(shown["fields"], json!(["description"]), "{shown}");
    assert_eq!(shown["hint"], "One sentence on the show.", "{shown}");
    let r = rows(&pod, "shows").await;
    let friday = r.iter().find(|x| x["title"] == "Friday Improv").unwrap();
    assert_eq!(
        friday["description"],
        "Brass Lanterns and Teacup Riot improvise a full show."
    );
    let class = r.iter().find(|x| x["title"] != "Friday Improv").unwrap();
    assert!(
        class["description"].is_null(),
        "no page, nothing read: {class}"
    );
    assert_eq!(agent.pages.lock().unwrap().len(), 1, "one page with a link");
    // A refetch keeps the rows: their pages aren't read again.
    ok(&pod, "collections_refresh", json!({"collection": "shows"})).await;
    settle(&pod, "shows").await;
    assert_eq!(agent.pages.lock().unwrap().len(), 1, "read once per row");
}

/// The fields of row `id` of `collection` a drawing for a stripping grant
/// withholds (`others_fields`, decision `mcp-grants`), keeping no writer.
fn withheld_fields(pod: &Pod, collection: &str, id: &str) -> Vec<String> {
    let (source, _) = pod.catalog().source("collections").unwrap();
    let uri = format!("collections://{collection}/{id}");
    pod.store()
        .with_conn(|c| Ok::<_, rusqlite::Error>(source.others_fields(c, &uri, &Default::default())))
        .unwrap()
        .unwrap()
}

/// What a `range` filler writes is the pod's own (dates from today's clock,
/// no web and no model), so a stripping grant's drawing keeps it, and a
/// lookup keeps what it copied from such a row or the owner's, while one
/// copying a model's text is still withheld (issue #289).
#[tokio::test]
async fn a_range_fillers_days_and_lookups_of_them_stay_plain_to_a_stripping_grant() {
    let pod = pod_with(None);
    ok(
        &pod,
        "define_collection",
        json!({"name": "weeks", "fields": [
        {"name": "date", "type": "date", "optional": true},
        {"name": "weekday", "type": "text", "optional": true},
        {"name": "flag", "type": "text", "default": "yes"}],
        "fillers": [{"kind": "range", "from": "{today}", "to": "{today}",
            "map": {"date": "date", "weekday": "weekday"}, "key": "date"}]}),
    )
    .await;
    settle(&pod, "weeks").await;
    let weeks = rows(&pod, "weeks").await;
    assert_eq!(weeks.len(), 1, "{weeks:?}");
    let week = weeks[0]["id"].as_str().unwrap().to_owned();
    let weekday = weeks[0]["weekday"].as_str().unwrap().to_owned();
    assert!(
        withheld_fields(&pod, "weeks", &week).is_empty(),
        "a range filler's days are the pod's own"
    );

    ok(
        &pod,
        "define_collection",
        json!({"name": "picks", "fields": [
        {"name": "day", "type": "text"},
        {"name": "open", "type": "text", "optional": true,
         "compute": {"kind": "lookup", "from": "day", "collection": "weeks",
                     "key": "weekday", "value": "flag"}}]}),
    )
    .await;
    let made = ok(
        &pod,
        "add_row",
        json!({"collection": "picks", "values": {"day": weekday}}),
    )
    .await;
    let pick = made["id"].as_str().unwrap().to_owned();
    let picks = rows(&pod, "picks").await;
    assert_eq!(picks[0]["open"], "yes", "{picks:?}");
    assert!(
        withheld_fields(&pod, "picks", &pick).is_empty(),
        "a lookup of the pod's own row stays plain"
    );

    // A model rewrites the flag: the lookup now copies its text.
    pod.store()
        .with_conn(|c| {
            let (_, def) = source_collections::db::latest_def(c, "weeks")?.unwrap();
            let flag = def.fields.iter().find(|f| f.name == "flag").unwrap();
            source_collections::db::note_field_writer(c, "weeks", &week, &flag.id, "model", 0)
        })
        .unwrap();
    assert_eq!(withheld_fields(&pod, "weeks", &week), vec!["flag"]);
    assert_eq!(withheld_fields(&pod, "picks", &pick), vec!["open"]);
}

#[tokio::test]
async fn a_range_fills_a_row_per_day_without_the_web() {
    // No web jack, no model: a range makes its rows from the date alone.
    let pod = pod_with(None);
    pod.store()
        .set_pod_setting("jack.web", pod_core::jacks::LOCKED)
        .unwrap();
    ok(
        &pod,
        "define_collection",
        json!({"name": "plans", "fields": [
        {"name": "title", "type": "text"}, {"name": "date", "type": "date"}]}),
    )
    .await;
    ok(
        &pod,
        "define_collection",
        json!({"name": "meetups", "fields": [
        {"name": "title", "type": "text"}, {"name": "start", "type": "datetime"}]}),
    )
    .await;
    ok(
        &pod,
        "define_collection",
        json!({"name": "days", "order_by": "date", "fields": [
        {"name": "date", "type": "date", "optional": true},
        {"name": "weekday", "type": "text", "optional": true},
        {"name": "plans", "type": "number", "default": 0,
         "compute": {"kind": "count", "from": "date", "collection": "plans", "key": "date"}},
        {"name": "meetups", "type": "number", "default": 0,
         "compute": {"kind": "count", "from": "date", "collection": "meetups", "key": "start"}}],
        "fillers": [{"kind": "range", "from": "{today-1}", "to": "{today+6}",
            "map": {"date": "date", "weekday": "weekday"}, "key": "date"}]}),
    )
    .await;
    settle(&pod, "days").await;
    let now = pod_core::util::now_secs();
    let today = fill::today(pod.store(), now);
    let days = rows(&pod, "days").await;
    assert_eq!(days.len(), 8, "{days:?}");
    assert_eq!(days[1]["date"], today.as_str());
    assert!(days[0]["date"].as_str() < Some(today.as_str()));
    assert!(
        days.iter()
            .all(|d| d["weekday"].as_str().is_some_and(|w| w.len() == 3))
    );
    let st = ok(&pod, "collections_status", json!({"collection": "days"})).await;
    assert_eq!(st["fillers"][0]["state"], "ok", "{st}");
    assert_eq!(st["fillers"][0]["kind"], "range", "{st}");
    // A day counts the rows that fall on it, live.
    ok(
        &pod,
        "add_row",
        json!({"collection": "plans", "values": {"title": "Swim", "date": today}}),
    )
    .await;
    ok(
        &pod,
        "add_row",
        json!({"collection": "plans", "values": {"title": "Dinner", "date": today}}),
    )
    .await;
    let days = rows(&pod, "days").await;
    assert_eq!(days[1]["plans"], json!(2), "{days:?}");
    assert_eq!(days[2]["plans"], json!(0), "{days:?}");
    // A datetime key counts on the day it falls on (its own wall clock).
    let tomorrow = days[2]["date"].as_str().unwrap().to_owned();
    let added = ok(
        &pod,
        "add_row",
        json!({"collection": "meetups",
        "values": {"title": "Board games", "start": format!("{tomorrow}T19:30-07:00")}}),
    )
    .await;
    ok(
        &pod,
        "add_row",
        json!({"collection": "meetups",
        "values": {"title": "Late show", "start": format!("{tomorrow}T23:30-07:00")}}),
    )
    .await;
    let days = rows(&pod, "days").await;
    assert_eq!(
        (&days[1]["meetups"], &days[2]["meetups"]),
        (&json!(0), &json!(2)),
        "{days:?}"
    );
    // Moving one to today moves its count, live.
    let id = added["id"].as_str().unwrap();
    let pv = ok(
        &pod,
        "edit_rows",
        json!({"collection": "meetups", "edits": [
        {"op": "update", "id": id, "values": {"start": format!("{today}T08:00-07:00")}}]}),
    )
    .await;
    ok(
        &pod,
        "edit_rows",
        json!({"collection": "meetups", "confirm": pv["confirm"]}),
    )
    .await;
    let days = rows(&pod, "days").await;
    assert_eq!(
        (&days[1]["meetups"], &days[2]["meetups"]),
        (&json!(1), &json!(1)),
        "{days:?}"
    );
    // The same day again writes nothing; the rows keep their ids.
    let ids: Vec<_> = days.iter().map(|d| d["id"].clone()).collect();
    let fid = filler_ids(&pod, "days").await.remove(0);
    assert_eq!(
        fill::fill(&pod, "days", &fid, false).await,
        Outcome::Unchanged
    );
    let again: Vec<_> = rows(&pod, "days")
        .await
        .iter()
        .map(|d| d["id"].clone())
        .collect();
    assert_eq!(ids, again);
    // A preview shows today's rows; the rows are the filler's alone.
    let p = ok(&pod, "collections_preview", json!({"collection": "days"})).await;
    assert_eq!(
        (p["kind"].as_str(), p["items"].as_u64()),
        (Some("range"), Some(8)),
        "{p}"
    );
    assert_eq!(p["rows"][1]["date"], today.as_str(), "{p}");
    let (err, e) = tool(
        &pod,
        "add_row",
        json!({"collection": "days", "values": {"date": today}}),
    )
    .await;
    assert!(err, "{e}");
}

/// Decision `notifications-follow-their-alerts`: a notification says
/// whether the row it is about still matches an alert
/// (`subject_alert_matched`, live), so a layout can filter on it; the
/// counts and the old list leave out the ones that don't. Narrowing the
/// alert hides it, widening it back shows it again.
#[tokio::test]
async fn a_notification_follows_whether_its_alert_still_matches() {
    let base = serve(Arc::new(Site::default())).await;
    let agent = Arc::new(FakeAgent::default());
    *agent.page_rows.lock().unwrap() = vec![
        json!({"title": "Jazz night", "start": "2099-12-04T20:00", "venue": "Basement bar"}),
        json!({"title": "Disco", "start": "2099-12-05T21:00", "venue": "Basement bar"}),
    ];
    let pod = pod_with(Some(agent.clone()));
    ok(
        &pod,
        "define_collection",
        json!({"name": "shows", "order_by": "start", "fields": [
            {"name": "title", "type": "text", "optional": true},
            {"name": "start", "type": "datetime", "optional": true},
            {"name": "venue", "type": "text", "optional": true}],
        "fillers": [{"kind": "fetch", "title": "Bar", "url": format!("{base}/plain"), "extract": "llm",
            "fields": ["title", "start", "venue"], "zone": "America/Denver", "upcoming": "start"}]}),
    )
    .await;
    settle(&pod, "shows").await;
    let filler = filler_ids(&pod, "shows").await.remove(0);
    let added = ok(
        &pod,
        "apply_change",
        json!({"collection": "shows", "changes": [{"op": "add_alert", "any": ["jazz"], "filler": filler}]}),
    )
    .await;
    ok(
        &pod,
        "create_layout",
        json!({"title": "Shows", "feeds": [["collections", "shows"]],
            "layout": {"type": "core://Workspace", "id": "x", "title": "Shows", "slots": [
                {"slot_id": "list", "provider_uri": "core://custom", "content": {
                    "type": "core://List", "query_key": "collection:shows",
                    "item_template": {"type": "core://Text", "style": "Body",
                        "value_expr": "$item.title"}}}]}}),
    )
    .await;
    source_collections::alerts::run(&pod, None).await;
    assert_eq!(pod.stored_notifications().unwrap().len(), 1);
    let note = |pod: Pod| async move {
        rows(&pod, "notifications")
            .await
            .into_iter()
            .find(|r| r["title"] == "Jazz night")
            .unwrap()
    };
    let n = note(pod.clone()).await;
    assert_eq!(n["subject_alert_matched"], true, "{n}");
    assert!(
        n["subject"]
            .as_str()
            .unwrap()
            .starts_with("collections://shows/")
    );
    let alert = ok(&pod, "describe_collection", json!({"collection": "shows"})).await["definition"]
        ["alerts"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = added;
    let edit = |any: &str| json!({"collection": "shows", "changes": [{"op": "update_alert", "alert": alert, "any": [any]}]});

    // Narrowed: the jazz night no longer matches; hidden from the counts.
    ok(&pod, "apply_change", edit("disco")).await;
    let n = note(pod.clone()).await;
    assert_eq!(n["subject_alert_matched"], false, "{n}");
    assert!(pod.stored_notifications().unwrap().is_empty());
    let (_, list) = call(&pod, "GET", "/v1/notifications", None).await;
    assert_eq!(list["unread_total"], 0, "{list}");

    // Widened back: it shows again.
    ok(&pod, "apply_change", edit("jazz")).await;
    assert_eq!(note(pod.clone()).await["subject_alert_matched"], true);
    let (_, list) = call(&pod, "GET", "/v1/notifications", None).await;
    assert_eq!(list["unread_total"], 1, "{list}");
}

#[tokio::test]
async fn two_fillers_dont_store_one_event_twice_and_removed_ones_take_their_rows() {
    // Decision `fillers-dont-repeat-rows`: a second listing of the same
    // events (a site's page two, a second feed) leaves out the ones the first
    // already stores, a younger copy a filler already holds goes at its next
    // fill, and removing a filler takes its rows with it (restorable) unless
    // keep_rows says otherwise.
    let base = serve(Arc::new(Site::default())).await;
    let pod = pod_with(None);
    let filler = |title: &str, path: &str| {
        json!({"kind": "fetch", "title": title, "url": format!("{base}{path}"), "extract": "events",
            "key": "source_id", "upcoming": "start", "zone": "America/Denver",
            "map": {"source_id": "id", "title": "title", "start": "start"}})
    };
    ok(
        &pod,
        "define_collection",
        json!({"name": "events", "fields": [
            {"name": "source_id", "type": "text", "optional": true},
            {"name": "title", "type": "text", "optional": true},
            {"name": "start", "type": "datetime", "optional": true}],
        "fillers": [filler("Club", "/club.ics")]}),
    )
    .await;
    settle(&pod, "events").await;
    ok(
        &pod,
        "apply_change",
        json!({"collection": "events", "changes": [
            {"op": "set_filler", "filler": filler("Club, more", "/club-more.ics")}]}),
    )
    .await;
    settle(&pod, "events").await;
    let ids = filler_ids(&pod, "events").await;
    let titles = |r: &[Value]| {
        let mut t: Vec<String> = r
            .iter()
            .map(|r| r["title"].as_str().unwrap().to_owned())
            .collect();
        t.sort();
        t
    };
    let r = rows(&pod, "events").await;
    assert_eq!(
        titles(&r),
        [
            "Friday Improv",
            "Improv class (Brass Lanterns teach)",
            "Saturday Improv"
        ],
        "the Friday show once: {r:?}"
    );
    // A copy made before this (the second filler's own, younger) goes at its
    // next fill.
    pod.store()
        .with_conn(|c| {
            let mut copy = source_collections::db::all_rows(c, "events", false)?
                .into_iter()
                .find(|r| r.values.values().any(|v| v == "bc1"))
                .unwrap();
            copy.id = source_collections::db::new_id("r");
            copy.created_at += 10;
            copy.filler = Some(ids[1].clone());
            source_collections::db::insert_row(c, "events", &copy)
        })
        .unwrap();
    assert_eq!(rows(&pod, "events").await.len(), 4);
    fill::fill(&pod, "events", &ids[1], true).await;
    let r = rows(&pod, "events").await;
    assert_eq!(titles(&r).len(), 3, "the younger copy went: {r:?}");
    // Removing the second filler deletes its Saturday row, restorably.
    let out = ok(
        &pod,
        "apply_change",
        json!({"collection": "events", "changes": [{"op": "remove_filler", "filler": ids[1]}]}),
    )
    .await;
    assert_eq!(out["removed_rows"]["rows"], 1, "{out}");
    let r = rows(&pod, "events").await;
    assert_eq!(
        titles(&r),
        ["Friday Improv", "Improv class (Brass Lanterns teach)"]
    );
    let all = ok(&pod, "export_collection", json!({"collection": "events"})).await;
    assert_eq!(
        all["rows"].as_array().unwrap().len(),
        3,
        "kept deleted: {all}"
    );
    // With keep_rows the rows stay, handed to people.
    ok(
        &pod,
        "apply_change",
        json!({"collection": "events", "changes": [
            {"op": "remove_filler", "filler": ids[0], "keep_rows": true}]}),
    )
    .await;
    assert_eq!(rows(&pod, "events").await.len(), 2);
    let (err, e) = tool(
        &pod,
        "apply_change",
        json!({"collection": "events", "changes": [
            {"op": "remove_filler", "filler": "nope", "keep_rows": "yes"}]}),
    )
    .await;
    assert!(
        err && e["detail"].as_str().unwrap().contains("keep_rows"),
        "{e}"
    );
}
