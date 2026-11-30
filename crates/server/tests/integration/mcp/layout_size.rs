//! Layout size accounting (decision `layout-size-accounting`): list_layouts
//! gives each layout's size, get_layout reads a big one in parts (an
//! outline, then one subtree) that a JSON Patch then edits, and every
//! layout write over the budget warns with the heaviest paths, never
//! refusing.

use serde_json::{Value, json};

use super::{Env, env, preview_call, preview_details};

async fn ok(env: &Env, key: &str, tool: &str, args: Value) -> Value {
    let (err, out) = env.tool(key, tool, args).await;
    assert!(!err, "{tool}: {out}");
    out
}

fn text(n: usize, words: &str) -> Value {
    json!({ "type": "core://Text", "style": "Body", "value_expr": words.repeat(n) })
}

/// A page of 12 small sections after one heavy one: about 20,000
/// characters, the heavy section over 5,000 on its own.
fn big_layout() -> Value {
    let heavy: Vec<Value> = (0..12).map(|_| text(50, "heavy text ")).collect();
    let mut sections = vec![json!({ "type": "core://Column", "id": "heavy", "children": heavy })];
    for i in 0..12 {
        sections.push(json!({ "type": "core://Column", "id": format!("s{i}"),
            "children": [text(45, "light text "), text(45, "light text ")] }));
    }
    json!({ "type": "core://Page", "title": "Big", "root": { "type": "core://Column", "children": sections } })
}

fn small_layout() -> Value {
    json!({ "type": "core://Page", "title": "Small", "root": { "type": "core://Column",
        "children": [text(1, "Hello")] } })
}

fn size_warning(answer: &Value) -> Option<String> {
    answer["warnings"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .find(|w| w.contains("budget"))
        .map(str::to_owned)
}

#[tokio::test]
async fn big_layouts_are_read_in_parts_and_warn_when_written() {
    let env = env().await;
    let pod_code = env.pod("mine").await;
    let owner = env.connect_with(&pod_code, "outward").await;

    // Written whole, it warns and names the heavy section, not the page.
    let created = ok(
        &env,
        &owner,
        "create_layout",
        json!({ "title": "Big", "layout": big_layout() }),
    )
    .await;
    let id = created["id"].as_str().unwrap().to_owned();
    let w = size_warning(&created).unwrap_or_else(|| panic!("{created}"));
    assert!(w.contains("over the 15000 budget"), "{w}");
    assert!(w.contains("/root/children/0 (Column heavy,"), "{w}");
    assert!(w.contains("define_component"), "{w}");
    let small = ok(
        &env,
        &owner,
        "create_layout",
        json!({ "title": "Small", "layout": small_layout() }),
    )
    .await;
    assert_eq!(size_warning(&small), None, "{small}");

    // list_layouts gives its size as written and as clients get it.
    let list = ok(&env, &owner, "list_layouts", json!({})).await;
    let row = list["layouts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["id"] == json!(id))
        .unwrap()
        .clone();
    let chars = row["chars"].as_u64().unwrap();
    assert!(chars > 15_000, "{row}");
    assert!(row["expanded_chars"].as_u64().unwrap() > 0, "{row}");
    assert_eq!(list["budget"]["layout_chars"], 15_000, "{list}");
    let whole = ok(&env, &owner, "get_layout", json!({ "id": id })).await;
    assert_eq!(whole["chars"], json!(chars), "{}", whole["chars"]);
    let version = whole["version"].as_i64().unwrap();

    // An outline: nodes with sizes, not the layout.
    let outline = ok(
        &env,
        &owner,
        "get_layout",
        json!({ "id": id, "outline": true, "depth": 2 }),
    )
    .await;
    assert!(outline.get("layout").is_none(), "{outline}");
    assert!(outline.get("history").is_none(), "{outline}");
    assert_eq!(outline["chars"], json!(chars));
    assert!(
        serde_json::to_string(&outline).unwrap().len() < 4_000,
        "{outline}"
    );
    let nodes = outline["outline"].as_array().unwrap();
    let heavy = nodes
        .iter()
        .find(|n| n["name"] == "heavy")
        .unwrap_or_else(|| panic!("{outline}"));
    assert_eq!(heavy["path"], "/root/children/0", "{heavy}");
    assert_eq!(heavy["children"], 12, "{heavy}");
    assert!(heavy["chars"].as_u64().unwrap() > 5_000, "{heavy}");
    // Depth 2 stops at the sections: their texts aren't listed.
    assert!(
        !nodes
            .iter()
            .any(|n| n["path"] == "/root/children/0/children/0"),
        "{outline}"
    );
    let s2 = nodes.iter().find(|n| n["name"] == "s2").unwrap();
    let path = s2["path"].as_str().unwrap().to_owned();

    // One subtree, by its path; and an outline below a path.
    let part = ok(
        &env,
        &owner,
        "get_layout",
        json!({ "id": id, "pointer": path }),
    )
    .await;
    assert_eq!(part["node"]["id"], "s2", "{part}");
    assert_eq!(part["chars_at_pointer"], s2["chars"], "{part}");
    let below = ok(
        &env,
        &owner,
        "get_layout",
        json!({ "id": id, "pointer": path, "outline": true }),
    )
    .await;
    assert_eq!(
        below["outline"][1]["path"],
        json!(format!("{path}/children/0")),
        "{below}"
    );
    let (err, missing) = env
        .tool(
            &owner,
            "get_layout",
            json!({ "id": id, "pointer": "/root/children/99" }),
        )
        .await;
    assert!(err, "{missing}");
    assert_eq!(missing["error"], "pointer_not_found", "{missing}");

    // The path patches that branch, without reading the rest; the write is
    // made and warns.
    let patched = ok(
        &env,
        &owner,
        "update_layout",
        json!({ "id": id, "base_version": version, "json_patch": [
            { "op": "replace", "path": format!("{path}/children/0/value_expr"), "value": "Edited" }] }),
    )
    .await;
    assert!(size_warning(&patched).is_some(), "{patched}");
    let part = ok(
        &env,
        &owner,
        "get_layout",
        json!({ "id": id, "pointer": format!("{path}/children/0") }),
    )
    .await;
    assert_eq!(part["node"]["value_expr"], "Edited", "{part}");

    // validate_layout and stage_edit_group warn the same way.
    let valid = ok(
        &env,
        &owner,
        "validate_layout",
        json!({ "layout": big_layout() }),
    )
    .await;
    assert!(size_warning(&valid).is_some(), "{valid}");
    let valid = ok(
        &env,
        &owner,
        "validate_layout",
        json!({ "layout": small_layout() }),
    )
    .await;
    assert_eq!(size_warning(&valid), None, "{valid}");
    let version = ok(&env, &owner, "get_layout", json!({ "id": id })).await["version"].clone();
    let staged = ok(
        &env,
        &owner,
        "stage_edit_group",
        json!({ "title": "Shorter title", "changes": [{ "id": id, "base_version": version,
            "json_patch": [{ "op": "replace", "path": "/title", "value": "Bigger" }] }] }),
    )
    .await;
    let w = size_warning(&staged).unwrap_or_else(|| panic!("{staged}"));
    assert!(w.contains(&format!("layout {id}")), "{w}");
}

/// A preview of a big screen lists only the part asked for.
#[tokio::test]
async fn previews_list_the_nodes_within_one() {
    let env = env().await;
    let pod_code = env.pod("mine").await;
    let owner = env.connect(&pod_code).await;
    let layout = json!({ "type": "core://Page", "id": "two", "title": "Two", "root": { "type": "core://Column", "children": [
        { "type": "core://Column", "id": "first", "children": [text(1, "Alpha")] },
        { "type": "core://Column", "id": "second", "children": [text(1, "Beta")] }] } });
    let (err, _, all) = preview_call(
        &env,
        &owner,
        "render_layout_preview",
        json!({ "layout": layout }),
    )
    .await;
    assert!(!err, "{all}");
    assert!(all.contains("Alpha") && all.contains("Beta"), "{all}");
    // Ids are paths: the second column (not listed itself) is the path
    // above its text's.
    let d = preview_details(&all);
    let beta = d["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["text"] == "Beta")
        .unwrap_or_else(|| panic!("{d}"));
    let id = beta["id"].as_str().unwrap();
    let column = &id[..id.rfind('/').unwrap()];
    let (err, _, part) = preview_call(
        &env,
        &owner,
        "render_layout_preview",
        json!({ "layout": layout, "within": column }),
    )
    .await;
    assert!(!err, "{part}");
    let d = preview_details(&part);
    let listed = d["nodes"].to_string();
    assert!(listed.contains("Beta") && !listed.contains("Alpha"), "{d}");
    assert_eq!(d["within"], json!(column), "{d}");
}
