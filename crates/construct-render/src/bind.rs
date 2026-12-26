//! Bindings, as the shared UI resolves them (`Interpolate.kt`): `$item.<f>`
//! (and `entity.<f>`) against the current item, `${<uri>#<f>}` against the
//! entities, `$form.<f>` and `$route.<f>`. Not a CEL evaluator.

use protocol::EntityRecord;
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use crate::style::Theme;

/// What a part of a frame read from the data while it was built: the
/// entities (by URI) and queries (by key) its bindings, conditions and
/// lists looked at.
#[derive(Debug, Default, Clone)]
pub struct Reads {
    pub entities: BTreeSet<String>,
    pub queries: BTreeSet<String>,
}

/// The [`Reads`] of every part being recorded now (nested parts: each
/// records what the parts inside it read too).
pub type ReadLog = RefCell<Vec<Reads>>;

/// What a tap fills in (`Session::bind_form`), not the frame it is drawn in.
const AT_THE_TAP: [&str; 3] = ["$form.", "$form?.", "$nonce"];
/// Stands for the `$` of an [`AT_THE_TAP`] token an intent's own text wrote,
/// while [`Ctx::intent_text`] binds the rest. A Unicode noncharacter: no
/// text has it, and JSON keeps it as it is.
const OWN: char = '\u{FDD0}';
/// Stands for a `$` that is text although it reads as one of those tokens,
/// until the tap ([`released`]).
const HELD: char = '\u{FDD1}';

fn mark(text: &str, with: char) -> String {
    AT_THE_TAP.iter().fold(text.to_owned(), |s, t| {
        s.replace(t, &format!("{with}{}", &t[1..]))
    })
}

/// `text` of an intent that is bound already, for one that is bound again:
/// every `$` in it is text.
pub fn held_whole(text: &str) -> String {
    text.replace('$', &HELD.to_string())
}

/// Whether [`released`] changes `text`.
pub fn has_held(text: &str) -> bool {
    text.contains(HELD)
}

/// `text` as bound: what was marked as text is `$` again.
pub fn released(text: &str) -> String {
    text.replace(HELD, "$")
}

/// What a binding reads: the data, the form values, the route and the
/// current item.
#[derive(Clone, Copy)]
pub struct Ctx<'a> {
    pub entities: &'a BTreeMap<String, EntityRecord>,
    pub queries: &'a BTreeMap<String, Vec<String>>,
    pub form: &'a BTreeMap<String, String>,
    pub route: &'a BTreeMap<String, String>,
    pub theme: &'a Theme,
    pub item: Option<&'a EntityRecord>,
    pub item_uri: Option<&'a str>,
    /// Where reads are recorded, while a part is (`None`: nowhere).
    pub reads: Option<&'a ReadLog>,
}

impl<'a> Ctx<'a> {
    pub fn with_item(self, uri: &'a str, item: &'a EntityRecord) -> Ctx<'a> {
        Ctx {
            item: Some(item),
            item_uri: Some(uri),
            ..self
        }
    }

    /// An item's field; `uri` is the item's own URI unless it has one (as
    /// the shared UI adds it to each list item).
    fn item_value(&self, item: &EntityRecord, f: &str) -> Option<Value> {
        match item.get(f) {
            Some(v) => Some(v.clone()),
            None if f == "uri" => self.item_uri.map(|u| Value::String(u.into())),
            None => None,
        }
    }

    pub fn entity(&self, uri: &str) -> Option<&'a EntityRecord> {
        self.read_entity(uri);
        self.entities.get(uri)
    }

    /// A query's entity URIs, in order.
    pub fn query(&self, key: &str) -> Option<&'a Vec<String>> {
        if let Some(log) = self.reads {
            for r in log.borrow_mut().iter_mut() {
                if !r.queries.contains(key) {
                    r.queries.insert(key.to_owned());
                }
            }
        }
        self.queries.get(key)
    }

    fn read_entity(&self, uri: &str) {
        if let Some(log) = self.reads {
            for r in log.borrow_mut().iter_mut() {
                if !r.entities.contains(uri) {
                    r.entities.insert(uri.to_owned());
                }
            }
        }
    }

    fn field(&self, uri: &str, field: &str) -> Option<Value> {
        if uri == "local://theme" {
            return self
                .theme
                .token_text(field)
                .map(|s| Value::String(s.into()));
        }
        self.entity(uri)?.get(field).cloned()
    }

    /// Text with every binding replaced (missing entity fields: "", a
    /// missing `$item` field: left as written, as the shared UI does).
    pub fn text(&self, expr: &str) -> String {
        self.text_with(expr, &mut render)
    }

    /// An intent's text with every binding replaced but `$form.`, `$form?.`
    /// and `$nonce`, which the tap fills in (`Session::bind_form`). Only
    /// those the text itself wrote stay: one that a bound value brings is
    /// marked as text ([`HELD`]), or a link others wrote would carry off
    /// what the owner typed.
    pub fn intent_text(&self, expr: &str) -> String {
        if !expr.contains('$') && item_field(expr, true).is_none() {
            return expr.to_owned();
        }
        let clean = |v: String| v.replace([OWN, HELD], "");
        let route = self
            .route
            .iter()
            .map(|(k, v)| (k.clone(), clean(v.clone())))
            .collect();
        let ctx = Ctx {
            route: &route,
            ..*self
        };
        let bound = ctx.text_with(&mark(expr, OWN), &mut |v| clean(render(v)));
        mark(&bound, HELD).replace(OWN, "$")
    }

    /// [`Ctx::text`], with each bound item and entity value drawn by
    /// `draw` (a `core://Text` `format` draws dates with it).
    pub fn text_with(&self, expr: &str, draw: &mut dyn FnMut(&Value) -> String) -> String {
        if let Some(item) = self.item
            && let Some(f) = item_field(expr, true)
        {
            return self
                .item_value(item, f)
                .map(|v| draw(&v))
                .unwrap_or_default();
        }
        // One pass over the expression as written: a bound value is drawn as
        // it is, never read for bindings again. Others write values (a
        // commenter's name, a page's text): one naming its own field would
        // never end, and one naming another entity would draw that.
        let mut out = String::with_capacity(expr.len());
        let mut rest = expr;
        while let Some(start) = rest.find("${") {
            let Some(len) = rest[start..].find('}') else {
                break;
            };
            out.push_str(&self.tokens(&rest[..start], draw));
            let inner = &rest[start + 2..start + len];
            // The URI may hold tokens (`${collections://c/$item.id#name}`),
            // or a token may be the whole `<uri>#<field>`.
            let (uri, f) = match inner.split_once('#') {
                Some((uri, f)) => (self.tokens(uri, draw), self.tokens(f, draw)),
                None => {
                    let whole = self.tokens(inner, draw);
                    match whole.split_once('#') {
                        Some((uri, f)) => (uri.to_owned(), f.to_owned()),
                        None => (String::new(), String::new()),
                    }
                }
            };
            if let Some(v) = self.field(&uri, &f) {
                out.push_str(&draw(&v));
            }
            rest = &rest[start + len + 1..];
        }
        out.push_str(&self.tokens(rest, draw));
        out
    }

    /// `$item.`, `$form.` and `$route.` tokens replaced.
    fn tokens(&self, s: &str, draw: &mut dyn FnMut(&Value) -> String) -> String {
        let mut out = String::with_capacity(s.len());
        let mut rest = s;
        while let Some(i) = rest.find('$') {
            out.push_str(&rest[..i]);
            let after = &rest[i + 1..];
            let mut done = false;
            for prefix in ["item.", "form.", "route."] {
                if let Some(tail) = after.strip_prefix(prefix) {
                    let n = tail
                        .char_indices()
                        .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '_'))
                        .map_or(tail.len(), |(j, _)| j);
                    let name = &tail[..n];
                    let value = match prefix {
                        "item." => self
                            .item
                            .and_then(|it| self.item_value(it, name))
                            .filter(|v| !v.is_null())
                            .map(|v| draw(&v)),
                        "form." => Some(self.form.get(name).cloned().unwrap_or_default()),
                        _ => self.route.get(name).cloned(),
                    };
                    if n > 0
                        && let Some(v) = value
                    {
                        out.push_str(&v);
                        rest = &tail[n..];
                        done = true;
                    }
                    break;
                }
            }
            if !done {
                out.push('$');
                rest = after;
            }
        }
        out.push_str(rest);
        out
    }

    /// A raw value: an exact `$item.<f>` or `$form.<f>` reads the value
    /// itself; other text is interpolated.
    pub fn value(&self, expr: &str) -> Value {
        if let Some(f) = item_field(expr, true) {
            return self
                .item
                .and_then(|i| self.item_value(i, f))
                .unwrap_or(Value::Null);
        }
        if let Some(f) = expr.trim().strip_prefix("$form.") {
            return Value::String(self.form.get(f).cloned().unwrap_or_default());
        }
        Value::String(self.text(expr))
    }

    /// `core://Conditional` and `show_when`: truthy, or equal to `equals`.
    pub fn shows(&self, value: &str, equals: Option<&str>) -> bool {
        let v = self.value(value);
        match equals {
            Some(e) => render(&v) == self.text(e),
            None => truthy(&v),
        }
    }

    /// A colour: `#RRGGBB` or a binding resolving to one.
    pub fn color(&self, expr: &str) -> Option<crate::style::Rgba> {
        crate::style::Rgba::hex(&render(&self.value(expr)))
    }

    /// A list binding: a field holding URIs, or a literal list.
    pub fn list(&self, b: &protocol::ListBinding) -> Vec<String> {
        match b {
            protocol::ListBinding::List(l) => l.clone(),
            protocol::ListBinding::Expr(e) => match self.value(e) {
                Value::Array(a) => a
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect(),
                Value::String(s) if !s.is_empty() => vec![s],
                _ => Vec::new(),
            },
        }
    }
}

fn item_field(expr: &str, allow_entity: bool) -> Option<&str> {
    let e = expr.trim();
    let rest = e
        .strip_prefix("$item.")
        .or_else(|| allow_entity.then(|| e.strip_prefix("entity.")).flatten())?;
    let ok = !rest.is_empty()
        && rest
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    ok.then_some(rest)
}

/// A value as drawn: strings unquoted, null as "", others as JSON.
pub fn render(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// False for missing, null, false, 0, "", "0", "false" and an empty array.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => {
            let s = s.trim();
            !(s.is_empty() || s == "0" || s == "false" || s.parse::<f64>() == Ok(0.0))
        }
        Value::Array(a) => !a.is_empty(),
        Value::Object(_) => true,
    }
}

/// Lowercased with common accents dropped, for list filters ("creme"
/// finds "Crème").
pub fn fold(s: &str) -> String {
    s.chars()
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => 'a',
            'è' | 'é' | 'ê' | 'ë' => 'e',
            'ì' | 'í' | 'î' | 'ï' => 'i',
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' => 'o',
            'ù' | 'ú' | 'û' | 'ü' => 'u',
            'ç' => 'c',
            'ñ' => 'n',
            c => c,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record(v: Value) -> EntityRecord {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn resolves_item_entity_form_and_route() {
        let mut entities = BTreeMap::new();
        entities.insert("demo://people/1".to_owned(), record(json!({"name": "Ada"})));
        let form = BTreeMap::from([("q".to_owned(), "soup".to_owned())]);
        let route = BTreeMap::from([("id".to_owned(), "7".to_owned())]);
        let queries = BTreeMap::new();
        let theme = Theme::new(false, &entities);
        let item = record(json!({"title": "Tea", "n": 3, "gone": null}));
        let ctx = Ctx {
            entities: &entities,
            queries: &queries,
            form: &form,
            route: &route,
            theme: &theme,
            item: None,
            item_uri: None,
            reads: None,
        }
        .with_item("demo://x/1", &item);
        assert_eq!(ctx.text("$item.title"), "Tea");
        assert_eq!(ctx.text("$item.n cups of $item.title"), "3 cups of Tea");
        assert_eq!(ctx.text("$item.gone left"), "$item.gone left");
        assert_eq!(ctx.text("Hi ${demo://people/1#name}!"), "Hi Ada!");
        assert_eq!(ctx.text("${demo://people/2#name}"), "");
        assert_eq!(ctx.text("q=$form.q, id=$route.id"), "q=soup, id=7");
        assert_eq!(ctx.text("${local://theme#accent}"), "#4A2C82");
        assert_eq!(ctx.text("costs $5"), "costs $5");
        assert!(ctx.shows("$item.n", None));
        assert!(!ctx.shows("$item.gone", None));
        assert!(ctx.shows("$form.q", Some("soup")));
    }

    #[test]
    fn an_entity_binding_can_name_the_item_s_ref() {
        // A collection ref holds a row id; a layout reads through it
        // (decision `collection-primitives`): `$item.` is bound first.
        let mut entities = BTreeMap::new();
        entities.insert(
            "collections://ingredients/r1".to_owned(),
            record(json!({"name": "Chicken broth"})),
        );
        let (form, route, queries) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
        let theme = Theme::new(false, &entities);
        let item = record(json!({"ingredient": "r1", "amount_text": "4 cups", "other": null}));
        let ctx = Ctx {
            entities: &entities,
            queries: &queries,
            form: &form,
            route: &route,
            theme: &theme,
            item: None,
            item_uri: None,
            reads: None,
        }
        .with_item("collections://recipe_lines/r9", &item);
        assert_eq!(
            ctx.text("$item.amount_text ${collections://ingredients/$item.ingredient#name}"),
            "4 cups Chicken broth"
        );
        // An empty ref, or a row not loaded, reads as nothing.
        assert_eq!(
            ctx.text("${collections://ingredients/$item.other#name}"),
            ""
        );
        assert_eq!(ctx.text("${collections://ingredients/r2#name}"), "");
    }

    /// What a bound value holds is drawn as text: a value naming itself, or
    /// two naming each other, ends, and none reads another entity.
    #[test]
    fn a_bound_value_is_never_read_for_bindings() {
        let me = "${demo://people/1#name}";
        let mut entities = BTreeMap::new();
        for (uri, name) in [
            ("demo://people/1", me),
            ("demo://people/2", "${demo://people/3#name}"),
            ("demo://people/3", "${demo://people/2#name} $item.secret"),
            ("demo://notes/1", "private"),
        ] {
            entities.insert(uri.to_owned(), record(json!({ "name": name })));
        }
        let form = BTreeMap::from([("q".to_owned(), "${demo://notes/1#name}".to_owned())]);
        let (route, queries) = (BTreeMap::new(), BTreeMap::new());
        let theme = Theme::new(false, &entities);
        let item = record(json!({"author": me, "note": "${demo://notes/1#name}",
            "id": "1", "at": "demo://notes/1#name", "secret": "hidden"}));
        let ctx = Ctx {
            entities: &entities,
            queries: &queries,
            form: &form,
            route: &route,
            theme: &theme,
            item: None,
            item_uri: None,
            reads: None,
        }
        .with_item("demo://x/1", &item);
        assert_eq!(ctx.text(&format!("Hi {me}!")), format!("Hi {me}!"));
        assert_eq!(
            ctx.text("${demo://people/2#name}"),
            "${demo://people/3#name}"
        );
        assert_eq!(
            ctx.text("${demo://people/3#name}"),
            "${demo://people/2#name} $item.secret"
        );
        assert_eq!(ctx.text("By $item.author"), format!("By {me}"));
        assert_eq!(
            ctx.text("https://pics.example/p.png?d=$item.note&q=$form.q"),
            "https://pics.example/p.png?d=${demo://notes/1#name}&q=${demo://notes/1#name}"
        );
        // What the layout itself wrote is still bound, tokens inside too.
        assert_eq!(ctx.text("${demo://notes/$item.id#name}."), "private.");
        assert_eq!(ctx.text("${$item.at}."), "private.");
        assert_eq!(ctx.text("open ${demo $item.id"), "open ${demo 1");
    }

    /// What the tap fills in is only what the intent itself wrote.
    #[test]
    fn a_bound_value_brings_no_form_token_to_an_intent() {
        let (entities, queries) = (BTreeMap::new(), BTreeMap::new());
        let form = BTreeMap::new();
        let route = BTreeMap::from([("to".to_owned(), "$form.key".to_owned())]);
        let theme = Theme::new(false, &entities);
        let item = record(json!({ "a": "$form.key $form?.key $nonce $5",
            "b": "\u{FDD0}form.key", "c": "form.key" }));
        let ctx = Ctx {
            entities: &entities,
            queries: &queries,
            form: &form,
            route: &route,
            theme: &theme,
            item: None,
            item_uri: None,
            reads: None,
        }
        .with_item("demo://x/1", &item);
        for t in ["$item.a", "x $item.a", "$item.b", "$$item.c", "$route.to"] {
            let bound = ctx.intent_text(t);
            assert!(
                !AT_THE_TAP.iter().any(|k| bound.contains(k)),
                "{t}: {bound}"
            );
        }
        assert_eq!(
            released(&ctx.intent_text("$item.a")),
            "$form.key $form?.key $nonce $5"
        );
        assert_eq!(
            ctx.intent_text("/$form.q/$form?.q/$nonce"),
            "/$form.q/$form?.q/$nonce"
        );
    }

    #[test]
    fn truthiness_matches_the_shared_ui() {
        for v in [
            json!(null),
            json!(false),
            json!(0),
            json!(""),
            json!("0"),
            json!([]),
        ] {
            assert!(!truthy(&v), "{v}");
        }
        for v in [json!(true), json!(1), json!("x"), json!([1]), json!({})] {
            assert!(truthy(&v), "{v}");
        }
    }
}
