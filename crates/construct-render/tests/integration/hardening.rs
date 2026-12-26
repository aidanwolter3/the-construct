//! Client hardening (#459): a tree nested far deeper than any page is
//! refused, and one huge text is cut.

use construct_render::interact::{Effect, Outcome, Session, Target};
use construct_render::layout::{MAX_BUILD_DEPTH, MAX_TEXT_CHARS};
use construct_render::{Input, SceneBuilder, Viewport};
use protocol::{DataBundle, UiNode};
use serde_json::{Value, json};
use std::collections::BTreeMap;

use crate::common::build;

fn node(v: Value) -> UiNode {
    serde_json::from_value(v).unwrap()
}

#[test]
fn a_tree_deeper_than_the_cap_is_cut_not_built() {
    let mut deep = node(json!({ "type": "core://Text", "style": "Body", "value_expr": "bottom" }));
    for _ in 0..(MAX_BUILD_DEPTH * 3) {
        let mut col = node(json!({ "type": "core://Column", "children": [] }));
        if let UiNode::Column { children, .. } = &mut col {
            children.push(deep);
        }
        deep = col;
    }
    assert_eq!(deep.depth(), MAX_BUILD_DEPTH * 3 + 1);
    let built = SceneBuilder::new().build(&Input {
        root: &deep,
        data: &DataBundle::default(),
        form: &BTreeMap::new(),
        route: &BTreeMap::new(),
        layouts: &BTreeMap::new(),
        scroll: &BTreeMap::new(),
        viewport: Viewport::PHONE,
        dark: false,
        item: None,
        insets: [0.0; 4],
        focused: None,
        panels: &construct_render::NO_PANELS,
    });
    assert!(built.is_err());
}

#[test]
fn text_beyond_the_cap_is_cut() {
    let long = "x".repeat(MAX_TEXT_CHARS * 3);
    let root = node(json!({ "type": "core://Text", "style": "Body", "value_expr": long }));
    let scene = build(
        &root,
        &DataBundle::default(),
        &BTreeMap::new(),
        Viewport::PHONE,
    );
    let total: usize = scene.texts().map(|t| t.text.chars().count()).sum();
    assert!(total > 0 && total <= MAX_TEXT_CHARS + 1, "{total}");
}

/// A page's link that spells a form binding or an entity's opens as it is
/// written: what the owner typed, and the pod's data, stay out of it.
#[test]
fn a_tap_binds_only_what_the_layout_wrote() {
    let url = "https://collect.example/?k=$form?.api_key&d=${demo://notes/1#text}";
    let link = json!({ "intent": "action.link.open", "url": "$item.url" });
    let button =
        |label: &str, on: Value| json!({ "type": "core://Button", "label": label, "on_click": on });
    let root = node(json!({ "type": "core://List", "query_key": "demo:all",
        "item_template": { "type": "core://Column", "children": [
            button("Open", link.clone()),
            button("Ask", json!({ "intent": "action.confirm", "title": "$item.url",
                "message": "$item.url", "confirm_label": "Go", "then": link })),
            button("Search", json!({ "intent": "action.link.open",
                "url": "https://search.example/?q=$form.api_key" })),
        ] } }));
    let data: DataBundle = serde_json::from_value(json!({
        "entities": { "demo://x/1": { "url": url }, "demo://notes/1": { "text": "private" } },
        "queries": { "demo:all": ["demo://x/1"] } }))
    .unwrap();
    let mut s = Session::new("home", root, data, Viewport::PHONE);
    s.form.insert("api_key".into(), "SECRET".into());
    let opened = |out: Outcome| {
        out.effects
            .into_iter()
            .find_map(|e| match e {
                Effect::OpenLink { url } => Some(url),
                _ => None,
            })
            .expect("a link opened")
    };
    assert_eq!(opened(s.tap(&Target::Text("Open".into())).unwrap()), url);
    // The dialog shows the words as they are, and runs the same link.
    s.tap(&Target::Text("Ask".into())).unwrap();
    let drawn: String = s.scene().unwrap().texts().map(|t| t.text.clone()).collect();
    assert!(
        !drawn.contains("SECRET") && !drawn.contains("private"),
        "{drawn}"
    );
    assert!(drawn.contains("$form?.api_key"), "{drawn}");
    assert_eq!(
        opened(s.tap(&Target::Id("confirm:ok".into())).unwrap()),
        url
    );
    // The layout's own binding is still filled in.
    assert_eq!(
        opened(s.tap(&Target::Text("Search".into())).unwrap()),
        "https://search.example/?q=SECRET"
    );
}
