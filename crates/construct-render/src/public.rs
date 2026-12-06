//! A public link's page (decisions `public-web-links`,
//! `public-links-share-the-closure`): the session a visitor's browser draws
//! from a copy the host keeps, read-only and with no pod behind it. Shared
//! by the web client and its tests here.
//!
//! Every format of copy a host has served draws: links people have sent
//! keep working when the format changes.
//!
//! - **Format 1** (no `format` field): `{title, node, data, item?}`, one
//!   layout.
//! - **Format 2**: `{format: 2, layout, title, node, data, item?, params?,
//!   layouts?}`: the root drawn with `params` as `$route` and `item` as
//!   `$item`, and the layouts it opens and embeds by key, so a tap on a row
//!   pushes its screen from the copy (with the row's params) and Back
//!   returns.

use protocol::{DataBundle, UiNode};
use serde_json::Value;
use std::collections::BTreeMap;

use crate::Viewport;
use crate::interact::Session;

/// The newest copy format this build draws.
pub const FORMAT: u64 = 2;

/// The session that draws a public copy. No loader: nothing it draws can
/// write or load more, and a layout it opens comes from the copy.
pub fn session(copy: &Value, viewport: Viewport) -> Result<Session, String> {
    let format = copy["format"].as_u64().unwrap_or(1);
    if format > FORMAT {
        return Err(format!(
            "this page is in a newer format ({format}): reload to update"
        ));
    }
    let root: UiNode = serde_json::from_value(copy["node"].clone()).map_err(|e| e.to_string())?;
    let data: DataBundle = serde_json::from_value(copy["data"].clone()).unwrap_or_default();
    let id = copy["layout"].as_str().unwrap_or("public");
    let mut session = Session::new(id, root, data, viewport);
    for (key, node) in copy["layouts"].as_object().into_iter().flatten() {
        // A layout that doesn't read (a newer node in an older build) only
        // can't be opened; the rest still draws.
        if let Ok(n) = serde_json::from_value::<UiNode>(node.clone()) {
            session.layouts.insert(key.clone(), n);
        }
    }
    let route: BTreeMap<String, String> = copy["params"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.clone(), crate::bind::render(v)))
        .collect();
    let item = copy["item"].as_str().map(str::to_owned);
    if !route.is_empty() || item.is_some() {
        session.set_root(route, item);
    }
    Ok(session)
}

/// The most a link's visitor values take, serialized (bytes): past it the
/// oldest set goes first.
pub const VISITOR_LIMIT: usize = 32 * 1024;

/// What a visitor set on their own page (`action.local.set` of a row's
/// field, or of a `local://` entity of the page's own), kept in their
/// browser for the next visit (decision `public-visitor-values`). Oldest
/// first: each set moves to the end, and the front goes when the whole is
/// over [`VISITOR_LIMIT`].
#[derive(Debug, Default, Clone, PartialEq)]
pub struct VisitorValues(Vec<(String, String, Value)>);

impl VisitorValues {
    /// Read back from storage; anything that isn't the stored shape (an
    /// older format, a hand edit) is nothing.
    pub fn parse(stored: &str) -> Self {
        let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(stored) else {
            return Self::default();
        };
        Self(
            rows.into_iter()
                .filter_map(|r| {
                    let [uri, field, value] = <[Value; 3]>::try_from(r.as_array()?.clone()).ok()?;
                    Some((uri.as_str()?.to_owned(), field.as_str()?.to_owned(), value))
                })
                .filter(|(uri, _, _)| !protocol::is_device_owned(uri))
                .collect(),
        )
    }

    /// The stored form: `[[uri, field, value], ...]`, oldest first.
    pub fn to_json(&self) -> String {
        let rows: Vec<Value> = self
            .0
            .iter()
            .map(|(u, f, v)| Value::Array(vec![u.clone().into(), f.clone().into(), v.clone()]))
            .collect();
        Value::Array(rows).to_string()
    }

    /// Whether nothing is kept.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Notes the fields one set wrote on `uri` (an `Effect::LocalSet`), then
    /// drops the oldest while over the limit. The device's own data is
    /// never the visitor's.
    pub fn record(&mut self, uri: &str, fields: &BTreeMap<String, Value>) {
        if protocol::is_device_owned(uri) || fields.is_empty() {
            return;
        }
        for (f, v) in fields {
            self.0.retain(|(u, g, _)| !(u == uri && g == f));
            self.0.push((uri.to_owned(), f.clone(), v.clone()));
        }
        while !self.0.is_empty() && self.to_json().len() > VISITOR_LIMIT {
            self.0.remove(0);
        }
    }

    /// Puts the kept values back on a public page's session, before its
    /// first frame. A row the copy no longer holds is forgotten (it left the
    /// share, or was removed), so it neither comes back nor takes space;
    /// `local://` values are the page's own and always go back.
    pub fn restore(&mut self, session: &mut Session) {
        let entities = &mut session.data.entities;
        self.0
            .retain(|(uri, _, _)| uri.starts_with("local://") || entities.contains_key(uri));
        for (uri, field, value) in &self.0 {
            entities
                .entry(uri.clone())
                .or_default()
                .set(field, value.clone());
        }
        session.invalidate();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interact::Target;
    use serde_json::json;

    fn texts(s: &mut Session) -> Vec<String> {
        s.scene()
            .unwrap()
            .semantics
            .iter()
            .filter_map(|n| n.text_content.clone())
            .collect()
    }

    /// A copy stored in format 1 (before `format`) still draws.
    #[test]
    fn a_format_1_copy_still_draws() {
        let copy = json!({ "title": "Recipes",
            "node": { "type": "core://Column", "children": [
                { "type": "core://Text", "style": "Title", "value_expr": "Recipes" },
                { "type": "core://List", "query_key": "collection:recipes", "item_template":
                  { "type": "core://Text", "style": "Body", "value_expr": "$item.title" } } ] },
            "data": { "entities": { "collections://recipes/1": { "id": "1", "title": "Lentil soup" } },
                      "queries": { "collection:recipes": ["collections://recipes/1"] } } });
        let mut s = session(&copy, Viewport::PHONE).unwrap();
        let t = texts(&mut s);
        assert!(t.iter().any(|t| t == "Lentil soup"), "{t:?}");
    }

    /// Format 2: the root draws with its params; a row pushes its screen
    /// from the copy with the row's params, and Back returns.
    #[test]
    fn a_row_opens_its_screen_from_the_copy_and_back_returns() {
        let recipe = json!({ "type": "core://Column", "children": [
            { "type": "core://Text", "style": "Title", "value_expr": "${collections://meals/$route.id#name}" },
            { "type": "core://List", "query_key": "collection:lines",
              "where": [{ "field": "meal_id", "equals": "$route.id" }],
              "empty_text": "No ingredients yet",
              "item_template": { "type": "core://Text", "style": "Body", "value_expr": "$item.thing" } },
            { "type": "core://Button", "label": "Back", "on_click": { "intent": "action.navigation.back" } } ] });
        let copy = json!({ "format": 2, "layout": "c-meals", "title": "Meals",
            "node": { "type": "core://List", "query_key": "collection:meals", "item_template":
                { "type": "core://Tappable", "content": { "type": "core://Text", "style": "Body", "value_expr": "$item.name" },
                  "on_click": { "intent": "action.navigation.open", "layout": "c-recipe",
                    "params": { "id": "$item.id" }, "presentation": "Push" } } },
            "layouts": { "c-recipe": recipe },
            "data": { "entities": {
                "collections://meals/m1": { "id": "m1", "name": "Lentil soup" },
                "collections://meals/m2": { "id": "m2", "name": "Shakshuka" },
                "collections://lines/a": { "id": "a", "meal_id": "m1", "thing": "Red lentils" },
                "collections://lines/b": { "id": "b", "meal_id": "m2", "thing": "Eggs" } },
              "queries": { "collection:meals": ["collections://meals/m1", "collections://meals/m2"],
                           "collection:lines": ["collections://lines/a", "collections://lines/b"] } } });
        let mut s = session(&copy, Viewport::PHONE).unwrap();
        assert!(texts(&mut s).contains(&"Shakshuka".to_owned()));
        s.tap(&Target::Text("Shakshuka".into())).unwrap();
        s.settle(std::time::Duration::from_secs(2));
        let t = texts(&mut s);
        assert!(t.contains(&"Eggs".to_owned()), "the pushed recipe: {t:?}");
        assert!(!t.contains(&"Red lentils".to_owned()), "{t:?}");
        s.tap(&Target::Text("Back".into())).unwrap();
        s.settle(std::time::Duration::from_secs(2));
        let t = texts(&mut s);
        assert!(
            t.contains(&"Lentil soup".to_owned()) && !t.contains(&"Eggs".to_owned()),
            "{t:?}"
        );
    }

    /// A row's address (decision `public-row-links`) opens its screen with
    /// its params, as a tap on it does, and the open screen names its row.
    #[test]
    fn a_row_named_in_the_address_opens_its_screen() {
        let copy = json!({ "format": 2, "layout": "c-meals", "title": "Meals",
            "node": { "type": "core://List", "query_key": "collection:meals", "item_template":
                { "type": "core://Tappable", "content": { "type": "core://Text", "style": "Body", "value_expr": "$item.name" },
                  "on_click": { "intent": "action.navigation.open", "layout": "c-recipe",
                    "params": { "id": "$item.id" }, "presentation": "Push" } } },
            "layouts": { "c-recipe": { "type": "core://Text", "style": "Title",
                "value_expr": "Cook ${collections://meals/$route.id#name}" } },
            "data": { "entities": {
                "collections://meals/m1": { "id": "m1", "name": "Lentil soup" },
                "collections://meals/m2": { "id": "m2", "name": "Shakshuka" } },
              "queries": { "collection:meals": ["collections://meals/m1", "collections://meals/m2"] } } });
        let mut s = session(&copy, Viewport::PHONE).unwrap();
        let rows = protocol::public_rows::rows(&copy);
        let row = rows.iter().find(|r| r.name == "shakshuka").unwrap();
        s.dispatch(&row.intent).unwrap();
        s.settle(std::time::Duration::from_secs(2));
        assert!(texts(&mut s).contains(&"Cook Shakshuka".to_owned()));
        assert_eq!(s.back_steps(), 1);
        let open = protocol::public_rows::row_with_params(&rows, s.top_route()).unwrap();
        assert_eq!(open.name, "shakshuka");
    }

    /// A visitor's tap is kept and put back on the next visit's session;
    /// a row the copy dropped is forgotten, and the device's own data
    /// never comes back.
    #[test]
    fn a_visitors_values_come_back_on_the_next_visit() {
        let copy = json!({ "format": 2, "layout": "c-lessons", "title": "Lessons",
            "node": { "type": "core://List", "query_key": "collection:lessons", "item_template":
                { "type": "core://Tappable",
                  "content": { "type": "core://Text", "style": "Body", "value_expr": "$item.title" },
                  "on_click": { "intent": "action.local.set", "entity_uri": "collections://lessons/$item.id",
                    "field": "read", "value_expr": "true" } } },
            "data": { "entities": {
                "collections://lessons/l1": { "id": "l1", "title": "Layouts" },
                "collections://lessons/l2": { "id": "l2", "title": "Sharing" } },
              "queries": { "collection:lessons": ["collections://lessons/l1", "collections://lessons/l2"] } } });
        let mut s = session(&copy, Viewport::PHONE).unwrap();
        let out = s.tap(&Target::Text("Sharing".into())).unwrap();
        let mut kept = VisitorValues::default();
        for e in &out.effects {
            if let crate::interact::Effect::LocalSet { entity_uri, fields } = e {
                kept.record(entity_uri, fields);
            }
        }
        kept.record(
            "local://theme",
            &BTreeMap::from([("accent".into(), json!("#f00"))]),
        );
        kept.record(
            "local://page",
            &BTreeMap::from([("tab".into(), json!("all"))]),
        );
        kept.record(
            "collections://lessons/gone",
            &BTreeMap::from([("read".into(), json!(true))]),
        );
        let stored = kept.to_json();
        assert!(!stored.contains("theme"), "{stored}");

        let mut next = session(&copy, Viewport::PHONE).unwrap();
        let mut back = VisitorValues::parse(&stored);
        back.restore(&mut next);
        let read = |s: &Session, uri: &str| {
            s.data
                .entities
                .get(uri)
                .and_then(|e| e.get("read"))
                .cloned()
        };
        assert_eq!(read(&next, "collections://lessons/l2"), Some(json!(true)));
        assert_eq!(read(&next, "collections://lessons/l1"), None);
        assert!(
            !next
                .data
                .entities
                .contains_key("collections://lessons/gone")
        );
        assert!(!back.to_json().contains("gone"), "{}", back.to_json());
        assert!(back.to_json().contains("local://page"));
        assert!(VisitorValues::parse("not json").is_empty());
        assert!(VisitorValues::parse(r##"[["local://theme","accent","#f00"]]"##).is_empty());
    }

    /// Past the limit the oldest sets go first.
    #[test]
    fn visitor_values_keep_under_the_limit() {
        let mut kept = VisitorValues::default();
        let big = "x".repeat(1000);
        for i in 0..100 {
            kept.record(
                &format!("collections://notes/{i}"),
                &BTreeMap::from([("note".into(), json!(big))]),
            );
        }
        let stored = kept.to_json();
        assert!(stored.len() <= VISITOR_LIMIT, "{}", stored.len());
        assert!(stored.contains("collections://notes/99\""));
        assert!(!stored.contains("collections://notes/0\""));
    }

    /// A root drawn with `params` reads them as `$route`.
    #[test]
    fn the_root_reads_its_params() {
        let copy = json!({ "format": 2, "layout": "c-recipe", "title": "Recipe", "params": { "id": "m1" },
            "node": { "type": "core://Text", "style": "Title", "value_expr": "${collections://meals/$route.id#name}" },
            "data": { "entities": { "collections://meals/m1": { "id": "m1", "name": "Lentil soup" } } } });
        let mut s = session(&copy, Viewport::PHONE).unwrap();
        assert!(texts(&mut s).contains(&"Lentil soup".to_owned()));
        assert!(session(&json!({ "format": 99, "node": {} }), Viewport::PHONE).is_err());
    }
}
