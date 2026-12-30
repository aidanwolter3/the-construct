//! Previews read like a device with the user's data (decision
//! `previews-read-like-a-device`).

use super::{env, preview_call, preview_details};
use serde_json::{Value, json};

/// The node of a preview answer whose text contains `text`.
fn preview_node(details: &Value, text: &str) -> Option<Value> {
    details["nodes"]
        .as_array()?
        .iter()
        .find(|n| n["text"].as_str().is_some_and(|t| t.contains(text)))
        .cloned()
}

/// The test dishes as a list, each row opening its own screen.
fn dishes() -> Value {
    json!({"type": "core://Workspace", "title": "Dishes",
        "screens": [{"id": "dish", "route": "collections://dishes/{id}", "title": "Dish",
            "data": "/v1/collections/dishes/row?id=$route.id",
            "content": {"type": "core://List", "query_key": "collection:dishes:row:$route.id",
                "item_template": {"type": "core://Text", "style": "Body",
                    "value_expr": "Category $item.category"}}}],
        "slots": [{"slot_id": "all", "provider_uri": "core://custom",
            "content": {"type": "core://List", "query_key": "collection:dishes",
                "item_template": {"type": "core://Button", "label": "$item.title", "on_click": {
                    "intent": "action.navigation.open", "target_uri": "collections://dishes/$item.id",
                    "presentation": "Push"}}}}]})
}

/// A screen opened directly loads its data path, home draws a layout it
/// embeds with its data, a row can be tried with a made-up item and made-up
/// lists, a long screen is drawn whole, and nothing a source doesn't
/// declare is read.
#[tokio::test]
async fn previews_read_like_a_device_with_the_users_data() {
    let env = env().await;
    let pod_code = env.pod("mine").await;
    let access = env.connect(&pod_code).await;
    let (err, created) = env
        .tool(
            &access,
            "create_layout",
            json!({"title": "Dishes", "feeds": [["collections", "dishes"]], "layout": dishes()}),
        )
        .await;
    assert!(!err, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();

    // 1. A screen opened by its URI, with its data path loaded.
    let (err, _, text) = preview_call(
        &env,
        &access,
        "render_layout_preview",
        json!({"id": id, "target_uri": "collections://dishes/test-garden-salad", "full_height": true}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(text.contains("opened screen dish"), "{text}");
    assert!(!text.contains("not sent"), "{text}");
    let details = preview_details(&text);
    assert!(
        preview_node(&details, "Category Salads").is_some(),
        "the row: {details}"
    );
    // Taps are summed up in a few words.
    for n in details["nodes"].as_array().unwrap() {
        if !n["tap"].is_null() {
            assert!(n["tap"].as_str().is_some_and(|t| t.len() < 300), "{n}");
        }
    }
    let (err, _, text) = preview_call(
        &env,
        &access,
        "render_layout_preview",
        json!({"id": id, "target_uri": "nope://x"}),
    )
    .await;
    assert!(err && text.contains("no_screen"), "{text}");
    assert!(text.contains("collections://dishes/{id}"), "{text}");

    // 2. Home embeds the layout, drawn with the user's data.
    let home = json!({"type": "core://Page", "title": "Home", "root": {"type": "core://Column",
        "children": [{"type": "core://Text", "style": "Title", "value_expr": "Layout Dishes"},
            {"type": "core://Layout", "ref": id}]}});
    let (err, w) = env
        .tool(
            &access,
            "update_layout",
            json!({"id": "home", "layout": home}),
        )
        .await;
    assert!(!err, "{w}");
    let (err, _, text) = preview_call(
        &env,
        &access,
        "render_layout_preview",
        json!({"id": "home"}),
    )
    .await;
    assert!(!err, "{text}");
    let details = preview_details(&text);
    assert!(preview_node(&details, "Layout Dishes").is_some(), "{text}");
    assert!(
        preview_node(&details, "Test Garden Salad").is_some(),
        "the embedded layout's data: {text}"
    );

    // 3. A row tried with a made-up item, and a list of made-up rows.
    let (err, _, text) = preview_call(
        &env,
        &access,
        "render_layout_preview",
        json!({"layout": {"type": "core://Text", "style": "Body", "value_expr": "Row: $item.title"},
               "item": {"title": "Made-up salad"}}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(
        preview_node(&preview_details(&text), "Row: Made-up salad").is_some(),
        "{text}"
    );
    let mut entities = serde_json::Map::new();
    let mut uris = Vec::new();
    for i in 0..60 {
        let uri = format!("test://rows/{i}");
        entities.insert(uri.clone(), json!({"title": format!("Made-up row {i}")}));
        uris.push(uri);
    }
    let long = json!({"type": "core://Page", "id": "d", "root": {"type": "core://Scroll", "content": {"type": "core://List", "query_key": "test:rows",
        "item_template": {"type": "core://Text", "style": "Body", "value_expr": "$item.title"}}}});
    let (err, _, text) = preview_call(
        &env,
        &access,
        "render_layout_preview",
        json!({"layout": long, "entities": entities, "queries": {"test:rows": uris},
               "full_height": true, "nodes": "full"}),
    )
    .await;
    assert!(!err, "{text}");
    let details = preview_details(&text);
    let last = preview_node(&details, "Made-up row 59")
        .unwrap_or_else(|| panic!("the whole list: {text}"));
    let height = details["image"]["height"].as_f64().unwrap();
    assert!(height > 844.0 * 2.0, "drawn taller than a phone: {height}");
    let last_id = last["id"].as_str().unwrap().to_owned();

    // 4. Scrolled to a node, and the node list left out.
    let (err, _, text) = preview_call(
        &env,
        &access,
        "render_layout_preview",
        json!({"layout": long, "entities": entities, "queries": {"test:rows": uris},
               "scroll_to": last_id}),
    )
    .await;
    assert!(!err, "{text}");
    let details = preview_details(&text);
    let last = preview_node(&details, "Made-up row 59").expect("scrolled into view");
    let y = last["bounds"][1].as_f64().unwrap();
    assert!((0.0..844.0).contains(&y), "{last}");
    let preview_id = details["preview_id"].as_str().unwrap().to_owned();
    let (err, _, text) = preview_call(
        &env,
        &access,
        "dispatch_virtual_interaction",
        json!({"preview_id": preview_id, "action": "scroll", "dy": -100, "nodes": "none"}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(preview_details(&text).get("nodes").is_none(), "{text}");

    // 5. A load from a path no data source declares reads nothing.
    let load = json!({"type": "core://Page", "id": "d", "root": {"type": "core://Button", "label": "Load",
        "on_click": {"intent": "action.data.load", "path": "/v1/nowhere?all=1"}}});
    let (err, _, text) = preview_call(
        &env,
        &access,
        "render_layout_preview",
        json!({"layout": load}),
    )
    .await;
    assert!(!err, "{text}");
    let preview_id = preview_details(&text)["preview_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (err, _, text) = preview_call(
        &env,
        &access,
        "dispatch_virtual_interaction",
        json!({"preview_id": preview_id, "action": "tap", "text": "Load"}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(text.contains("not a data path"), "{text}");
}

/// Lists in lists would build millions of elements from a few lines: a
/// preview draws up to a frame's limit, the frames a pod keeps don't add up,
/// and a tap on a kept one lays it out again.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_layout_that_multiplies_doesnt_fill_the_servers_memory() {
    let env = env().await;
    let pod_code = env.pod("mine").await;
    let mut list = json!({"type": "core://Text", "style": "Body", "value_expr": "$item.text"});
    for _ in 0..3 {
        list = json!({"type": "core://List", "query_key": "many", "item_template": list});
    }
    let layout = json!({"type": "core://Column", "children": [
        {"type": "core://Button", "label": "Press", "on_click": {"intent": "action.local.set",
            "entity_uri": "local://shell", "field": "tab", "value_expr": "\"pressed\""}},
        {"type": "core://Text", "style": "Body", "value_expr": "tab ${local://shell#tab}"},
        list]});
    let entities: serde_json::Map<String, Value> = (0..200)
        .map(|i| (format!("x://i/{i}"), json!({"text": format!("Item {i}")})))
        .collect();
    let uris: Vec<&String> = entities.keys().collect();
    let args = json!({"layout": layout, "entities": entities, "queries": {"many": uris}});

    let before = super::construct::peak_mib();
    let mut last = String::new();
    for _ in 0..4 {
        let (err, _, text) =
            preview_call(&env, &pod_code, "render_layout_preview", args.clone()).await;
        assert!(!err, "{text}");
        assert!(preview_node(&preview_details(&text), "Item 0").is_some());
        last = preview_details(&text)["preview_id"]
            .as_str()
            .unwrap()
            .to_owned();
    }
    let grew = super::construct::peak_mib() - before;
    eprintln!("grew {grew} MiB");
    assert!(grew < 400, "four previews held {grew} MiB more");
    let (err, _, text) = preview_call(
        &env,
        &pod_code,
        "dispatch_virtual_interaction",
        json!({"preview_id": last, "action": "tap", "text": "Press"}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(
        preview_node(&preview_details(&text), "tab pressed").is_some(),
        "{text}"
    );
}
