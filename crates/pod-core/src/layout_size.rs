//! How big a layout is, node by node: one count, in characters of compact
//! JSON (what an agent reads), that `get_layout`'s outline, `list_layouts`'
//! sizes and the size warnings of layout writes all take, so they can't
//! disagree (decision `layout-size-accounting`).
//!
//! A node is an object whose `type` names a node type (`core://Column`) or
//! one that is a reference (`ref`); its path is the JSON pointer from the
//! layout's node, the same a JSON Patch of `update_layout` takes.

use serde_json::{Value, json};

/// A layout's stored node past this many characters is too big to read
/// whole: writes warn.
pub const LAYOUT_BUDGET_CHARS: usize = 15_000;
/// One node's subtree past this many characters warns too: it is a
/// component waiting to be extracted.
pub const NODE_BUDGET_CHARS: usize = 5_000;
/// How many levels of nodes an outline lists by default.
pub const OUTLINE_DEPTH: usize = 3;
/// The most nodes an outline lists.
pub const OUTLINE_MAX_NODES: usize = 300;
/// The heaviest subtrees a warning names.
const HEAVIEST: usize = 5;

/// One node's size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeSize {
    /// JSON pointer from the layout's node (`""` is the node itself).
    pub path: String,
    /// Nodes above it (the layout's node is 0).
    pub level: usize,
    /// Its type without `core://` (`ref` for a reference).
    pub node_type: String,
    /// What names it: its `id`, `tag`, the `component` it uses or the
    /// name it references.
    pub name: Option<String>,
    /// Characters of its subtree as compact JSON.
    pub chars: usize,
    /// Nodes directly below it.
    pub children: usize,
    /// Levels of nodes below it.
    pub depth: usize,
}

impl NodeSize {
    pub fn to_json(&self) -> Value {
        let mut v = json!({ "path": self.path, "type": self.node_type, "chars": self.chars,
                            "children": self.children, "depth": self.depth });
        if let Some(n) = &self.name {
            v["name"] = json!(n);
        }
        v
    }
}

/// Characters of `v` as compact JSON.
pub fn chars(v: &Value) -> usize {
    serde_json::to_string(v).map_or(0, |s| s.chars().count())
}

fn is_node(m: &serde_json::Map<String, Value>) -> bool {
    m.get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.contains("://"))
        || m.get("ref").is_some_and(Value::is_string)
}

fn escape(k: &str) -> String {
    k.replace('~', "~0").replace('/', "~1")
}

/// What a walk below a value found: its characters, the nearest nodes in
/// it and how many levels of nodes it holds.
struct Found {
    chars: usize,
    nodes: usize,
    depth: usize,
}

fn walk(v: &Value, path: &str, level: usize, out: &mut Vec<NodeSize>) -> Found {
    match v {
        Value::Object(m) => {
            let node = is_node(m);
            let at = out.len();
            if node {
                let t = m.get("type").and_then(Value::as_str);
                let name = ["id", "tag", "component", "ref"]
                    .iter()
                    .find_map(|k| m.get(*k).and_then(Value::as_str))
                    .map(str::to_owned);
                out.push(NodeSize {
                    path: path.to_owned(),
                    level,
                    node_type: t
                        .map_or("ref", |t| t.trim_start_matches("core://"))
                        .to_owned(),
                    name,
                    chars: 0,
                    children: 0,
                    depth: 0,
                });
            }
            let below = level + usize::from(node);
            let (mut chars, mut nodes, mut depth) = (2 + m.len().saturating_sub(1), 0, 0);
            for (k, c) in m {
                let f = walk(c, &format!("{path}/{}", escape(k)), below, out);
                chars += self::chars(&json!(k)) + 1 + f.chars;
                nodes += f.nodes;
                depth = depth.max(f.depth);
            }
            if node {
                let n = &mut out[at];
                (n.chars, n.children, n.depth) = (chars, nodes, depth);
                Found {
                    chars,
                    nodes: 1,
                    depth: depth + 1,
                }
            } else {
                Found {
                    chars,
                    nodes,
                    depth,
                }
            }
        }
        Value::Array(a) => {
            let (mut chars, mut nodes, mut depth) = (2 + a.len().saturating_sub(1), 0, 0);
            for (i, c) in a.iter().enumerate() {
                let f = walk(c, &format!("{path}/{i}"), level, out);
                chars += f.chars;
                nodes += f.nodes;
                depth = depth.max(f.depth);
            }
            Found {
                chars,
                nodes,
                depth,
            }
        }
        leaf => Found {
            chars: chars(leaf),
            nodes: 0,
            depth: 0,
        },
    }
}

/// Every node of `root`, outermost first, each with its size. A root that
/// isn't a node is listed too, as `type` "layout".
pub fn measure(root: &Value) -> Vec<NodeSize> {
    let mut out = Vec::new();
    let f = walk(root, "", 0, &mut out);
    if out.first().is_none_or(|n| !n.path.is_empty()) {
        out.insert(
            0,
            NodeSize {
                path: String::new(),
                level: 0,
                node_type: "layout".into(),
                name: None,
                chars: f.chars,
                children: f.nodes,
                depth: f.depth,
            },
        );
        for n in out.iter_mut().skip(1) {
            n.level += 1;
        }
    }
    out
}

/// The nodes of `root` down to `depth` levels, each with its size, at most
/// [`OUTLINE_MAX_NODES`]; and whether some were left out for that cap.
pub fn outline(root: &Value, depth: usize) -> (Vec<Value>, bool) {
    let all = measure(root);
    let shown: Vec<&NodeSize> = all.iter().filter(|n| n.level <= depth).collect();
    let capped = shown.len() > OUTLINE_MAX_NODES;
    (
        shown
            .into_iter()
            .take(OUTLINE_MAX_NODES)
            .map(NodeSize::to_json)
            .collect(),
        capped,
    )
}

fn within(path: &str, of: &str) -> bool {
    path.len() > of.len() && path.starts_with(of) && path.as_bytes()[of.len()] == b'/'
}

/// The heaviest subtrees worth extracting, heaviest first: a node with a
/// descendant over [`NODE_BUDGET_CHARS`] gives way to that descendant, and
/// no node is named with one inside or around it. The layout's own node is
/// never one.
pub fn heaviest(sizes: &[NodeSize], n: usize) -> Vec<&NodeSize> {
    let over: Vec<&str> = sizes
        .iter()
        .filter(|s| s.chars > NODE_BUDGET_CHARS && !s.path.is_empty())
        .map(|s| s.path.as_str())
        .collect();
    let mut by_size: Vec<&NodeSize> = sizes.iter().filter(|s| !s.path.is_empty()).collect();
    by_size.sort_by(|a, b| b.chars.cmp(&a.chars).then(a.path.cmp(&b.path)));
    let mut picked: Vec<&NodeSize> = Vec::new();
    for s in by_size {
        if picked.len() == n {
            break;
        }
        if over.iter().any(|o| within(o, &s.path)) {
            continue;
        }
        if picked
            .iter()
            .any(|p| within(&s.path, &p.path) || within(&p.path, &s.path))
        {
            continue;
        }
        picked.push(s);
    }
    picked
}

/// Warnings for a layout's stored node `root`: past [`LAYOUT_BUDGET_CHARS`]
/// in all, or with a subtree past [`NODE_BUDGET_CHARS`], naming the
/// heaviest subtrees by path. Never an error: the write is made.
pub fn warnings(name: &str, root: &Value) -> Vec<String> {
    let sizes = measure(root);
    let total = sizes.first().map_or(0, |n| n.chars);
    let over_layout = total > LAYOUT_BUDGET_CHARS;
    let over_node = sizes
        .iter()
        .any(|s| !s.path.is_empty() && s.chars > NODE_BUDGET_CHARS);
    if !over_layout && !over_node {
        return Vec::new();
    }
    let heavy: Vec<String> = heaviest(&sizes, HEAVIEST)
        .iter()
        .map(|s| {
            let what = match &s.name {
                Some(n) => format!("{} {n}", s.node_type),
                None => s.node_type.clone(),
            };
            format!("{} ({what}, {} chars)", s.path, s.chars)
        })
        .collect();
    let why = if over_layout {
        format!("layout {name} is {total} characters stored, over the {LAYOUT_BUDGET_CHARS} budget")
    } else {
        format!("layout {name} has a node over the {NODE_BUDGET_CHARS}-character budget")
    };
    vec![format!(
        "{why}: agents can't read it whole. Heaviest subtrees: {}. Extract each into a component \
         (define_component, then {{\"type\": \"core://Use\", \"component\": \"pod:<name>\"}} in its place) \
         or a layout of its own; read big layouts with get_layout {{outline: true}} and {{pointer}}.",
        heavy.join(", ")
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(n: usize) -> Value {
        json!({ "type": "core://Text", "value_expr": "x".repeat(n) })
    }

    #[test]
    fn sizes_add_up_to_the_compact_json() {
        let root = json!({ "type": "core://Column", "id": "top", "children": [
            text(10),
            { "type": "core://Box", "tag": "b", "content": { "type": "core://Use", "component": "core:pill", "args": { "text": "é/~" } } },
            { "ref": "@me/tile" },
        ] });
        let s = measure(&root);
        for n in &s {
            assert_eq!(n.chars, chars(root.pointer(&n.path).unwrap()), "{}", n.path);
        }
        assert_eq!(s[0].children, 3);
        assert_eq!(s[0].depth, 2);
        assert_eq!(s[0].name.as_deref(), Some("top"));
        let b = s.iter().find(|n| n.path == "/children/1").unwrap();
        assert_eq!((b.node_type.as_str(), b.children, b.level), ("Box", 1, 1));
        let r = s.iter().find(|n| n.path == "/children/2").unwrap();
        assert_eq!(
            (r.node_type.as_str(), r.name.as_deref()),
            ("ref", Some("@me/tile"))
        );
    }

    #[test]
    fn a_root_that_isnt_a_node_is_listed() {
        let s = measure(&json!({ "a": [text(3)] }));
        assert_eq!(s[0].node_type, "layout");
        assert_eq!((s[1].path.as_str(), s[1].level), ("/a/0", 1));
    }

    #[test]
    fn outlines_stop_at_their_depth() {
        let root = json!({ "type": "core://Column", "children": [
            { "type": "core://Row", "children": [text(1), text(2)] }
        ] });
        let (o, capped) = outline(&root, 1);
        assert!(!capped);
        assert_eq!(o.len(), 2);
        assert_eq!(o[1]["path"], "/children/0");
        assert_eq!(o[1]["children"], 2);
    }

    #[test]
    fn small_layouts_dont_warn() {
        assert!(
            warnings(
                "home",
                &json!({ "type": "core://Column", "children": [text(100)] })
            )
            .is_empty()
        );
    }

    #[test]
    fn heavy_layouts_name_their_heaviest_subtrees() {
        let root = json!({ "type": "core://Column", "children": [
            { "type": "core://Column", "id": "outer", "children": [text(6_000), text(10)] },
            text(4_000),
            text(3_000),
            text(2_500),
        ] });
        let w = warnings("home", &root);
        assert_eq!(w.len(), 1, "{w:?}");
        let w = &w[0];
        assert!(w.contains("over the 15000 budget"), "{w}");
        // The heavy text, not the column around it.
        assert!(w.contains("/children/0/children/0 (Text,"), "{w}");
        assert!(!w.contains("/children/0 (Column"), "{w}");
        assert!(w.contains("/children/1 (Text,"), "{w}");
        assert!(w.contains("define_component"), "{w}");
    }

    #[test]
    fn one_heavy_node_warns_under_the_layout_budget() {
        let w = warnings(
            "c-x",
            &json!({ "type": "core://Column", "children": [text(5_200)] }),
        );
        assert!(
            w[0].contains("has a node over the 5000-character budget"),
            "{}",
            w[0]
        );
        assert!(w[0].contains("/children/0"), "{}", w[0]);
    }
}
