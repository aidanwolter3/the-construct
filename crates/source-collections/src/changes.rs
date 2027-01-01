//! Changing a collection's definition (decision `collections`): the change
//! ops of a change set, and restoring an older version, each turned into a
//! new definition plus the fields whose stored values must be converted.
//!
//! | Op | Effect |
//! |---|---|
//! | `{op: add_field, name, type, options?, optional?, default?, compute?}` | a new field (optional or with a default: existing rows read empty or the default; a computed one is then computed for them) |
//! | `{op: rename_field, field, to}` | a new name; the old one stays an alias |
//! | `{op: remove_field, field}` | soft removal: hidden, data kept for the purge window |
//! | `{op: restore_field, field}` | undo a removal (its data comes back) |
//! | `{op: update_field, field, type?, collection?, options?, optional?, unique?, default?, compute?}` | values converted row by row; what doesn't fit is kept aside (`compute: null` stops computing; values stay); text to `ref` resolves each value by the target's row ids and unique text fields |
//! | `{op: recompute_field, field}` | compute the field again for every row now (e.g. after changing how it computes; lookups and counts already follow the rows they read; a value only the model could answer stays) |
//! | `{op: set_order, field?, descending?}` | the list order: a field or a list of fields, first key first (none: oldest first) |
//! | `{op: set_title, title}` | the collection's title |
//! | `{op: add_reminder, field, title, body?, at?, where?, unless?, label?, app?}` | notify when a row's date is reached (decision `collection-reminders`) |
//! | `{op: update_reminder, reminder, ...}` | change what it names |
//! | `{op: remove_reminder, reminder}` | stop it |
//! | `{op: set_filler, filler}` | add a filler, or change the one `filler.id` names (decision `collection-fillers`; [`crate::filler::parse`]) |
//! | `{op: remove_filler, filler, keep_rows?}` | stop that filler; a `replace` filler's rows are deleted (restorable) unless `keep_rows: true`, which hands them to people, no longer locked; an `upsert` or per-row filler's rows stay |
//! | `{op: add_alert, ...}`, `{op: update_alert, alert, ...}`, `{op: remove_alert, alert}` | notify when a row matches ([`crate::alerts`]) |
//! | `{op: set_action, action}` | add an insert-from-query action, or replace the one of that name ([`crate::actions`]) |
//! | `{op: remove_action, action}` | remove the action of that name |
//! | `{op: set_view, view}` | add a view, or replace the one of that name ([`crate::views`]) |
//! | `{op: remove_view, view}` | remove the view of that name |
//!
//! A system collection (one a built-in app owns) refuses renaming, removing
//! and retyping its fields.

use serde_json::Value;

use crate::model::{self, Definition, Defs, Field};

/// A new definition, the ids of the fields whose values must be converted
/// (their type or options changed), of the fields to compute for existing
/// rows (their `compute` is new or changed) and of the fields to compute
/// again for every row (`recompute_field`).
#[derive(Debug, Clone, PartialEq)]
pub struct Planned {
    pub def: Definition,
    pub convert: Vec<String>,
    pub compute: Vec<String>,
    pub recompute: Vec<String>,
    /// Rules collections a learning lookup named that don't exist yet,
    /// made with the change ([`model::rules_to_create`]).
    pub created: Vec<Definition>,
}

impl Planned {
    /// The fillers new or changed against `before` (a fill then starts).
    pub fn fillers_changed(&self, before: &Definition) -> Vec<String> {
        self.def
            .fillers
            .iter()
            .filter(|f| crate::filler::find(before, &f.id) != Some(*f))
            .map(|f| f.id.clone())
            .collect()
    }
}

/// The field an op names (by name or alias, live or, for `restore_field`,
/// removed).
fn find<'a>(def: &'a mut Definition, name: &str, removed: bool) -> Result<&'a mut Field, String> {
    let names: Vec<String> = def
        .fields
        .iter()
        .filter(|f| f.live() != removed)
        .map(|f| f.name.clone())
        .collect();
    def.fields
        .iter_mut()
        .filter(|f| f.live() != removed)
        .find(|f| f.answers_to(name))
        .ok_or_else(|| {
            format!(
                "no {}field '{name}' (fields: {})",
                if removed { "removed " } else { "" },
                names.join(", ")
            )
        })
}

/// Apply change `ops` to `def` (`others`: every collection's live
/// definition, which lookups read). `Err((op index, why))`.
#[allow(clippy::too_many_arguments)]
pub fn plan(
    def: &Definition,
    ops: &[Value],
    others: &Defs,
    now: i64,
    max_chars: usize,
    max_fields: usize,
    allow_private: bool,
) -> Result<Planned, (usize, String)> {
    let mut def = def.clone();
    let before = def.clone();
    let mut recompute = Vec::new();
    let mut others = others.clone();
    let mut created = Vec::new();
    for (i, op) in ops.iter().enumerate() {
        apply_op(
            &mut def,
            op,
            (&mut others, &mut created),
            &mut recompute,
            now,
            max_chars,
            allow_private,
        )
        .map_err(|e| (i, e))?;
    }
    model::check_definition(&def, max_fields).map_err(|e| (ops.len().saturating_sub(1), e))?;
    let compute = to_compute(&before, &def);
    recompute.retain(|id| !compute.contains(id));
    Ok(Planned {
        convert: to_convert(&before, &def),
        compute,
        recompute,
        created,
        def,
    })
}

fn to_compute(before: &Definition, after: &Definition) -> Vec<String> {
    after
        .live_fields()
        .filter(|f| {
            f.computed()
                && before.by_id(&f.id).is_none_or(|b| {
                    !b.live()
                        || b.compute != f.compute
                        || b.kind != f.kind
                        || b.options != f.options
                })
        })
        .map(|f| f.id.clone())
        .collect()
}

fn to_convert(before: &Definition, after: &Definition) -> Vec<String> {
    after
        .fields
        .iter()
        .filter(|f| {
            before.by_id(&f.id).is_some_and(|b| {
                b.kind != f.kind || b.options != f.options || b.collection != f.collection
            })
        })
        .map(|f| f.id.clone())
        .collect()
}

fn apply_op(
    def: &mut Definition,
    op: &Value,
    (others, created): (&mut Defs, &mut Vec<Definition>),
    recompute: &mut Vec<String>,
    now: i64,
    max_chars: usize,
    allow_private: bool,
) -> Result<(), String> {
    let arg = |k: &str| op[k].as_str().map(str::trim).unwrap_or("");
    let name = op["op"].as_str().unwrap_or("");
    if def.system.is_some()
        && (matches!(name, "rename_field" | "remove_field")
            || (name == "update_field"
                && ["type", "options", "optional"]
                    .iter()
                    .any(|k| op.get(*k).is_some())))
    {
        return Err(format!(
            "'{}' belongs to the {} app, which depends on its fields: they can't be renamed, removed or retyped (add a field instead)",
            def.name,
            def.system.as_ref().map_or("", |s| s.app.as_str())
        ));
    }
    match name {
        "add_field" => {
            let id = format!("f{}", def.next_field);
            let field = model::parse_field(op, id, max_chars)?;
            if !field.optional && field.default.is_none() {
                return Err(format!(
                    "a new field must be optional or have a default: existing {} have no '{}'",
                    def.title.to_lowercase(),
                    field.name
                ));
            }
            if def.field(&field.name).is_some() {
                return Err(format!("there is already a field '{}'", field.name));
            }
            def.next_field += 1;
            let id = field.id.clone();
            def.fields.push(field);
            model::set_compute_creating(def, &id, op.get("compute"), others, created, max_chars)?;
        }
        "rename_field" => {
            let to = arg("to").to_owned();
            if !model::valid_name(&to) || model::SYSTEM_FIELDS.contains(&to.as_str()) {
                return Err(format!(
                    "'{to}' is not a field name ([a-z][a-z0-9_]*, not a system field)"
                ));
            }
            let name = arg("field").to_owned();
            if let Some(other) = def.field(&to)
                && !other.answers_to(&name)
            {
                return Err(format!("'{to}' is already the field '{}'", other.name));
            }
            let f = find(def, &name, false)?;
            if f.name != to {
                let old = std::mem::replace(&mut f.name, to.clone());
                f.aliases.retain(|a| *a != to);
                if !f.aliases.contains(&old) {
                    f.aliases.push(old);
                }
            }
        }
        "remove_field" => {
            let f = find(def, arg("field"), false)?;
            f.removed_at = Some(now);
            let id = f.id.clone();
            def.order_by.retain(|o| *o != id);
        }
        "restore_field" => {
            let name = arg("field").to_owned();
            let f = find(def, &name, true)?;
            if f.purged {
                return Err(format!(
                    "the data of '{}' was purged; it can't come back (add a new field)",
                    f.name
                ));
            }
            f.removed_at = None;
            let restored = f.clone();
            if let Some(n) = std::iter::once(&restored.name)
                .chain(&restored.aliases)
                .find(|n| {
                    def.live_fields()
                        .any(|o| o.id != restored.id && o.answers_to(n))
                })
            {
                return Err(format!(
                    "'{n}' is now another field's name; rename that one first"
                ));
            }
        }
        "update_field" => {
            let f = find(def, arg("field"), false)?;
            if let Some(t) = op.get("type").and_then(Value::as_str) {
                f.kind = model::Kind::parse(t).ok_or_else(|| {
                    format!("type '{t}' is not one of {}", model::Kind::ALL.join(", "))
                })?;
            }
            model::set_options(f, op.get("options"))?;
            model::set_ref(f, op.get("collection"))?;
            model::set_unique(f, op.get("unique"))?;
            if f.kind == model::Kind::Ref {
                if op.get("default").is_some_and(|d| !d.is_null()) {
                    return Err(format!("field '{}': a ref has no default", f.name));
                }
                f.default = None;
            }
            if let Some(o) = op.get("optional").and_then(Value::as_bool) {
                f.optional = o;
            }
            model::set_default(f, op.get("default"), max_chars)?;
            if !f.optional && f.default.is_none() && op.get("optional") == Some(&Value::Bool(false))
            {
                return Err(format!(
                    "a field made required needs a default: existing rows may have no '{}'",
                    f.name
                ));
            }
            let id = f.id.clone();
            model::set_compute_creating(def, &id, op.get("compute"), others, created, max_chars)?;
        }
        "recompute_field" => {
            let f = find(def, arg("field"), false)?;
            if !f.computed() {
                return Err(format!("field '{}' is not computed", f.name));
            }
            if !recompute.contains(&f.id) {
                recompute.push(f.id.clone());
            }
        }
        "set_order" => {
            let names = model::order_names(op.get("field"))?;
            def.order_by = model::resolve_order(def, &names)?;
            def.descending = op["descending"].as_bool().unwrap_or(false);
        }
        "set_title" => {
            def.title = arg("title").to_owned();
        }
        "add_reminder" => crate::remind::add(def, op, now)?,
        "update_reminder" => crate::remind::update(def, op)?,
        "remove_reminder" => crate::remind::remove(def, op)?,
        "set_filler" => {
            let Some(spec) = op.get("filler").filter(|f| f.is_object()) else {
                return Err(
                    "set_filler needs \"filler\": a filler spec (with \"id\" to change one)".into(),
                );
            };
            match spec.get("id").and_then(Value::as_str).map(str::trim) {
                Some(id) if !id.is_empty() => {
                    let Some(i) = def.fillers.iter().position(|f| f.id == id) else {
                        return Err(format!(
                            "no filler '{id}' (fillers: {})",
                            def.fillers
                                .iter()
                                .map(|f| format!("{} ({})", f.id, f.title))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ));
                    };
                    let f =
                        crate::filler::parse_in(def, others, spec, id.to_owned(), allow_private)?;
                    def.fillers[i] = f;
                }
                _ => {
                    let f = crate::filler::parse_in(
                        def,
                        others,
                        spec,
                        crate::db::new_id("s"),
                        allow_private,
                    )?;
                    def.fillers.push(f);
                }
            }
        }
        "remove_filler" => {
            let id = arg("filler").to_owned();
            if op.get("keep_rows").is_some_and(|v| !v.is_boolean()) {
                return Err("remove_filler.keep_rows is true or false".into());
            }
            let before = def.fillers.len();
            def.fillers.retain(|f| f.id != id);
            if def.fillers.len() == before {
                return Err(format!("no filler '{id}'"));
            }
            // Its alerts go with it.
            def.alerts
                .retain(|a| a.filler.as_deref() != Some(id.as_str()));
        }
        "add_alert" => {
            crate::alerts::add(def, op, now)?;
        }
        "update_alert" => crate::alerts::update(def, op)?,
        "remove_alert" => crate::alerts::remove(def, op)?,
        "set_action" => {
            let spec = op.get("action").filter(|a| a.is_object()).ok_or_else(|| {
                "set_action needs \"action\": an action spec {name, source, match, ...}".to_owned()
            })?;
            let a = crate::actions::parse(def, spec, others)?;
            match def.actions.iter().position(|x| x.name == a.name) {
                Some(i) => def.actions[i] = a,
                None => def.actions.push(a),
            }
        }
        "remove_action" => {
            let n = arg("action").to_owned();
            let before = def.actions.len();
            def.actions.retain(|a| a.name != n);
            if def.actions.len() == before {
                return Err(format!(
                    "no action '{n}' (actions: {})",
                    def.actions
                        .iter()
                        .map(|a| a.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
        "set_view" => {
            let spec = op.get("view").filter(|v| v.is_object()).ok_or_else(|| {
                "set_view needs \"view\": a view spec {name, where?, date?, order_by?, descending?, limit?}"
                    .to_owned()
            })?;
            let v = crate::views::parse(def, spec)?;
            crate::views::set(def, v)?;
        }
        "remove_view" => crate::views::remove(def, arg("view"))?,
        other => {
            return Err(format!(
                "unknown op '{other}' (add_field, rename_field, remove_field, restore_field, update_field, recompute_field, set_order, set_title, add_reminder, update_reminder, remove_reminder, set_filler, remove_filler, add_alert, update_alert, remove_alert, set_action, remove_action, set_view, remove_view)"
            ));
        }
    }
    Ok(())
}

/// The definition that makes `old` (an earlier version) current again,
/// from `current`: fields keep their ids; a field removed since comes back
/// (with its data, unless purged); a field added since is soft-removed;
/// every name a field had stays an alias.
pub fn restore(
    current: &Definition,
    old: &Definition,
    now: i64,
    max_fields: usize,
) -> Result<Planned, String> {
    let mut def = old.clone();
    def.next_field = current.next_field.max(old.next_field);
    def.fields = current
        .fields
        .iter()
        .map(|cur| match old.by_id(&cur.id) {
            Some(o) => {
                let mut f = o.clone();
                let mut aliases: Vec<String> = cur.aliases.clone();
                for a in o.aliases.iter().chain([&cur.name]) {
                    if !aliases.contains(a) {
                        aliases.push(a.clone());
                    }
                }
                aliases.retain(|a| *a != f.name);
                f.aliases = aliases;
                if cur.purged {
                    f.purged = true;
                    f.removed_at = cur.removed_at;
                }
                f
            }
            None => {
                let mut f = cur.clone();
                if f.removed_at.is_none() {
                    f.removed_at = Some(now);
                }
                f
            }
        })
        .collect();
    let order: Vec<String> = def
        .order_by
        .iter()
        .filter(|id| def.by_id(id).is_some_and(Field::live))
        .cloned()
        .collect();
    def.order_by = order;
    // A computed field whose source is gone again stops computing.
    let gone: Vec<String> = def
        .fields
        .iter()
        .filter(|f| {
            f.compute_sources()
                .iter()
                .any(|id| !def.by_id(id).is_some_and(Field::live))
        })
        .map(|f| f.id.clone())
        .collect();
    for f in def.fields.iter_mut().filter(|f| gone.contains(&f.id)) {
        f.compute.clear();
    }
    // So does a reminder (an old version's reminders come back with it).
    let live: Vec<String> = def
        .fields
        .iter()
        .filter(|f| f.live())
        .map(|f| f.id.clone())
        .collect();
    def.reminders
        .retain(|r| r.sources().iter().all(|id| live.contains(id)));
    // Fillers and alerts that no longer fit the fields stop (set them
    // again).
    let fits: Vec<crate::filler::Filler> = def
        .fillers
        .iter()
        .filter(|f| {
            let mut one = def.clone();
            one.fillers = vec![(*f).clone()];
            one.alerts.clear();
            crate::filler::check(&one, u32::MAX).is_ok()
        })
        .cloned()
        .collect();
    def.fillers = fits;
    let keep: Vec<crate::alerts::Alert> = def
        .alerts
        .iter()
        .filter(|a| {
            let mut one = def.clone();
            one.alerts = vec![(*a).clone()];
            crate::alerts::check(&one).is_ok()
        })
        .cloned()
        .collect();
    def.alerts = keep;
    // So do views that read a field that is gone again.
    let views: Vec<crate::views::View> = def
        .views
        .iter()
        .filter(|v| {
            v.sources()
                .iter()
                .all(|id| def.by_id(id).is_some_and(Field::live))
        })
        .cloned()
        .collect();
    def.views = views;
    model::check_definition(&def, max_fields)?;
    Ok(Planned {
        convert: to_convert(current, &def),
        compute: to_compute(current, &def),
        recompute: Vec::new(),
        created: Vec::new(),
        def,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// [`plan`] with no other collections.
    fn plan_(
        def: &Definition,
        ops: &[Value],
        now: i64,
        max_chars: usize,
        max_fields: usize,
    ) -> Result<Planned, (usize, String)> {
        plan(
            def,
            ops,
            &Defs::default(),
            now,
            max_chars,
            max_fields,
            false,
        )
    }

    fn todos() -> Definition {
        let fields = [
            json!({"name": "title", "type": "text"}),
            json!({"name": "done", "type": "bool", "default": false}),
            json!({"name": "due", "type": "date", "optional": true}),
        ];
        Definition {
            name: "todos".into(),
            title: "Todos".into(),
            fields: fields
                .iter()
                .enumerate()
                .map(|(i, s)| model::parse_field(s, format!("f{}", i + 1), 99).unwrap())
                .collect(),
            order_by: Vec::new(),
            descending: false,
            next_field: 4,
            reminders: Vec::new(),
            fillers: Vec::new(),
            alerts: Vec::new(),
            system: None,
            actions: Vec::new(),
            views: Vec::new(),
            keep: None,
            snapshots: Vec::new(),
        }
    }

    #[test]
    fn ops_add_rename_remove_and_retype() {
        let p = plan_(
            &todos(),
            &[
                json!({"op": "add_field", "name": "priority", "type": "choice", "options": ["low", "high"], "default": "low"}),
                json!({"op": "rename_field", "field": "due", "to": "deadline"}),
                json!({"op": "remove_field", "field": "done"}),
                json!({"op": "update_field", "field": "title", "type": "number"}),
                json!({"op": "set_order", "field": "deadline"}),
            ],
            100,
            99,
            10,
        )
        .unwrap();
        let d = &p.def;
        assert_eq!(d.field("priority").unwrap().id, "f4");
        assert_eq!(d.next_field, 5);
        assert_eq!(
            d.field("due").unwrap().name,
            "deadline",
            "the old name is an alias"
        );
        assert!(d.field("done").is_none() && d.is_removed_name("done"));
        assert_eq!(d.order_by, vec!["f3".to_owned()]);
        assert_eq!(p.convert, vec!["f1".to_owned()]);
        // Renaming back drops the alias.
        let back = plan_(
            d,
            &[json!({"op": "rename_field", "field": "deadline", "to": "due"})],
            1,
            99,
            10,
        )
        .unwrap();
        assert_eq!(
            back.def.field("due").unwrap().aliases,
            vec!["deadline".to_owned()]
        );
    }

    #[test]
    fn orders_take_several_fields_and_computed_fields_are_reported() {
        let p = plan_(
            &todos(),
            &[
                json!({"op": "add_field", "name": "kind", "type": "choice",
                       "options": ["home", "work"], "default": "home",
                       "compute": {"kind": "model", "from": "title", "prompt": "Where is the task done?"}}),
                json!({"op": "add_field", "name": "label", "type": "text", "optional": true,
                       "compute": {"kind": "expr", "expr": "entity.title + \" (\" + entity.kind + \")\""}}),
                json!({"op": "set_order", "field": ["kind", "done"]}),
            ],
            1,
            99,
            10,
        );
        // A computed field can't read another computed field (yet).
        assert!(p.unwrap_err().1.contains("computed itself"));
        let p = plan_(
            &todos(),
            &[
                json!({"op": "add_field", "name": "kind", "type": "choice",
                       "options": ["home", "work"], "default": "home",
                       "compute": {"kind": "model", "from": "title", "prompt": "Where is the task done?"}}),
                json!({"op": "add_field", "name": "label", "type": "text", "optional": true,
                       "compute": {"kind": "expr", "expr": "entity.done ? \"done: \" + entity.title : entity.title"}}),
                json!({"op": "set_order", "field": ["kind", "done"]}),
            ],
            1,
            99,
            10,
        )
        .unwrap();
        assert_eq!(p.def.order_by, vec!["f4".to_owned(), "f2".to_owned()]);
        assert_eq!(p.compute, vec!["f4".to_owned(), "f5".to_owned()]);
        // Removing an order field drops it from the order; the rest stays.
        let p2 = plan_(
            &p.def,
            &[
                json!({"op": "set_order", "field": "done"}),
                json!({"op": "remove_field", "field": "done"}),
            ],
            2,
            99,
            10,
        );
        assert!(
            p2.unwrap_err().1.contains("which is removed"),
            "a source can't be removed while a field computes from it"
        );
        let p2 = plan_(
            &p.def,
            &[json!({"op": "remove_field", "field": "due"})],
            2,
            99,
            10,
        )
        .unwrap();
        assert!(
            p2.compute.is_empty(),
            "unchanged computes are not reported again"
        );
        // Changing a choice's options recomputes it.
        let p2 = plan_(
            &p.def,
            &[json!({"op": "update_field", "field": "kind", "options": ["home", "work", "errand"]})],
            2,
            99,
            10,
        )
        .unwrap();
        assert_eq!(p2.compute, vec!["f4".to_owned()]);
        // Stop computing, then the order goes back to oldest first.
        let p3 = plan_(
            &p.def,
            &[
                json!({"op": "update_field", "field": "kind", "compute": null}),
                json!({"op": "set_order"}),
            ],
            3,
            99,
            10,
        )
        .unwrap();
        assert!(p3.def.field("kind").unwrap().compute.is_empty());
        assert!(p3.def.order_by.is_empty());
        for bad in [
            json!({"op": "set_order", "field": ["done", "nope"]}),
            json!({"op": "set_order", "field": ["done", "done"]}),
            json!({"op": "add_field", "name": "x", "type": "text",
                   "compute": {"kind": "expr", "expr": "entity.title"}}),
            json!({"op": "add_field", "name": "x", "type": "text", "optional": true,
                   "compute": {"kind": "expr", "expr": "entity.title *"}}),
        ] {
            assert!(
                plan_(&todos(), std::slice::from_ref(&bad), 1, 99, 10).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn bad_ops_name_the_op() {
        let cases = [
            json!({"op": "add_field", "name": "notes", "type": "text"}),
            json!({"op": "add_field", "name": "title", "type": "text", "optional": true}),
            json!({"op": "rename_field", "field": "due", "to": "title"}),
            json!({"op": "rename_field", "field": "nope", "to": "x"}),
            json!({"op": "remove_field", "field": "nope"}),
            json!({"op": "restore_field", "field": "title"}),
            json!({"op": "update_field", "field": "due", "optional": false}),
            json!({"op": "explode"}),
        ];
        for op in cases {
            let ok = json!({"op": "set_title", "title": "Tasks"});
            let err = plan_(&todos(), &[ok, op.clone()], 1, 99, 10).unwrap_err();
            assert_eq!(err.0, 1, "{op}: {}", err.1);
        }
        let all_gone = [
            json!({"op": "remove_field", "field": "title"}),
            json!({"op": "remove_field", "field": "done"}),
            json!({"op": "remove_field", "field": "due"}),
        ];
        assert!(plan_(&todos(), &all_gone, 1, 99, 10).is_err());
    }

    #[test]
    fn restore_brings_back_removed_fields_and_removes_new_ones() {
        let v1 = todos();
        let v2 = plan_(
            &v1,
            &[
                json!({"op": "remove_field", "field": "due"}),
                json!({"op": "add_field", "name": "priority", "type": "number", "default": 1}),
                json!({"op": "rename_field", "field": "title", "to": "name"}),
                json!({"op": "update_field", "field": "done", "type": "text"}),
            ],
            5,
            99,
            10,
        )
        .unwrap()
        .def;
        let r = restore(&v2, &v1, 9, 10).unwrap();
        assert!(r.def.field("due").is_some(), "removed field is back");
        assert!(r.def.field("priority").is_none() && r.def.is_removed_name("priority"));
        let title = r.def.field("title").unwrap();
        assert_eq!(title.aliases, vec!["name".to_owned()]);
        assert_eq!(r.convert, vec!["f2".to_owned()]);
        assert_eq!(r.def.next_field, 5);
        // A purged field stays gone.
        let mut v2p = v2.clone();
        v2p.fields[2].purged = true;
        let r = restore(&v2p, &v1, 9, 10).unwrap();
        assert!(r.def.field("due").is_none());
    }

    #[test]
    fn views_are_set_replaced_and_removed() {
        let upcoming = json!({"op": "set_view", "view": {"name": "upcoming",
            "where": {"field": "done", "equals": false},
            "date": {"field": "due", "from_days": 0}, "order_by": "due", "limit": 3}});
        let p = plan_(&todos(), &[upcoming], 0, 99, 10).unwrap();
        assert_eq!(p.def.views.len(), 1);
        assert_eq!(p.def.views[0].order_by, ["f3"]);
        // Same name: replaced.
        let p = plan_(
            &p.def,
            &[json!({"op": "set_view", "view": {"name": "upcoming", "limit": 5}})],
            0,
            99,
            10,
        )
        .unwrap();
        assert_eq!(p.def.views.len(), 1);
        assert_eq!(p.def.views[0].limit, Some(5));
        assert!(p.def.views[0].date.is_none());
        // A rename keeps it (ids); removing the field it reads is refused.
        let dated = json!({"op": "set_view", "view": {"name": "soon",
            "date": {"field": "due", "from_days": 0, "to_days": 7}}});
        let p = plan_(
            &p.def,
            &[
                dated,
                json!({"op": "rename_field", "field": "due", "to": "deadline"}),
            ],
            0,
            99,
            10,
        )
        .unwrap();
        assert_eq!(p.def.views[1].describe(&p.def)["date"]["field"], "deadline");
        let (_, e) = plan_(
            &p.def,
            &[json!({"op": "remove_field", "field": "deadline"})],
            0,
            99,
            10,
        )
        .unwrap_err();
        assert!(e.contains("view 'soon' reads 'deadline'"), "{e}");
        let p = plan_(
            &p.def,
            &[json!({"op": "remove_view", "view": "soon"})],
            0,
            99,
            10,
        )
        .unwrap();
        assert_eq!(crate::views::names(&p.def), ["upcoming"]);
        let (_, e) = plan_(
            &p.def,
            &[json!({"op": "remove_view", "view": "soon"})],
            0,
            99,
            10,
        )
        .unwrap_err();
        assert!(e.contains("no view 'soon' (views: upcoming)"), "{e}");
        let (_, e) = plan_(&p.def, &[json!({"op": "set_view"})], 0, 99, 10).unwrap_err();
        assert!(e.contains("set_view needs"), "{e}");
    }
}
