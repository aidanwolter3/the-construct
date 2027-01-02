//! Live computes (decisions `live-computed-fields`, `collection-primitives`):
//! a `lookup`, `count` or `rollup` field follows the collection it reads. Every row write notes the row
//! and its state before ([`db::take_changed`]); before a transaction
//! commits, [`settle`] finds the computed fields of any collection that
//! read a changed row's collection and computes them again for the rows
//! whose answer could have changed:
//!
//! - a `lookup` whose `collection` is the changed row's: when the row was
//!   created, deleted or restored, or its `key` or `value` changed, the
//!   rows whose `from` matches its key before or after (by the lookup's
//!   match mode);
//! - a `count` whose `collection` is the changed row's: when the row was
//!   created, deleted or restored, or its `key` or a `where` field changed,
//!   the rows whose `from` equals its key before or after;
//! - a lookup through a ref (`via`; its key is the read row's id): when the
//!   row was created, deleted or restored, or its `value` changed, the rows
//!   whose ref holds its id;
//! - a `rollup` whose `collection` is the changed row's: when the row was
//!   created, deleted or restored, or its `via`, `field` or a `where` field
//!   changed, the rows its `via` pointed at before or after.
//!
//! A restored row's own lookups and counts are computed again too (they
//! didn't follow while it was deleted). The rows this changes are saved
//! like any other write (clients are told) and noted in turn, so a change
//! cascades in waves (a lookup into a count); after [`MAX_WAVES`] waves the
//! rest is dropped, so a cycle of computes ends. Only the collections that
//! read a changed one are read.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use pod_core::Pod;
use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::compute::{self, Job, Lookups};
use crate::db::{self, Row};
use crate::lookup;
use crate::model::{self, Compute, Definition, Match};
use crate::{Caps, NAME};

/// Waves of recomputing one transaction runs at most: a chain of computes
/// across collections is at most this long, and a cycle stops here.
pub const MAX_WAVES: usize = 8;

/// What [`settle`] did: the rows it changed and the model jobs it made.
#[derive(Debug, Default)]
#[must_use = "finish it after the commit"]
pub struct Followed {
    /// Rows saved with a new computed value.
    pub changed: usize,
    /// Model jobs, by collection.
    pub jobs: BTreeMap<String, Vec<Job>>,
    /// Every row the transaction changed (its own writes and the computes
    /// that followed them), by collection.
    pub rows: BTreeMap<String, BTreeSet<String>>,
}

impl Followed {
    /// After the commit: tell clients of the computes that followed (the
    /// caller tells them of its own writes) and ask the model.
    pub fn finish(self, pod: &Pod) {
        if self.changed > 0 {
            publish_rows(pod, &self.rows, None);
        }
        self.ask_model(pod);
    }

    /// After the commit: tell clients of every row the transaction changed
    /// in one event, except `writer` (the device whose write it was) when
    /// no compute followed it (it already shows what it wrote), and ask
    /// the model. With no rows changed: `event: data` unscoped.
    pub fn publish(self, pod: &Pod, writer: Option<&str>) {
        if self.rows.is_empty() {
            pod.publish_data_all(NAME);
        } else {
            let writer = writer.filter(|_| self.changed == 0);
            publish_rows(pod, &self.rows, writer);
        }
        self.ask_model(pod);
    }

    fn ask_model(self, pod: &Pod) {
        for (collection, jobs) in self.jobs {
            compute::spawn(pod, &collection, jobs);
        }
    }
}

/// Tell clients that `rows` changed (decision `scoped-data-events`):
/// `event: data` naming each collection and its row ids, which clients
/// match against the entity URIs (`collections://<c>/`) and query keys
/// (`collection:<c>`, and the `collection:<c>:...` ones) of their data.
/// `except_device` isn't told.
pub fn publish_rows(
    pod: &Pod,
    rows: &BTreeMap<String, BTreeSet<String>>,
    except_device: Option<&str>,
) {
    if rows.is_empty() {
        return;
    }
    let changes: Vec<Value> = rows
        .iter()
        .map(|(c, ids)| serde_json::json!({ "collection": c, "rows": ids }))
        .collect();
    let mut detail = Map::new();
    detail.insert("changes".into(), Value::Array(changes));
    let scope = pod_core::layouts::DataScope {
        uri_prefixes: rows.keys().map(|c| db::row_uri(c, "")).collect(),
        query_prefixes: rows.keys().map(|c| db::query_key(c)).collect(),
        detail,
    };
    pod.publish_data_scoped(NAME, scope, except_device);
    // Notifications read, deleted or switched off: the badge follows.
    if rows.keys().any(|c| crate::inbox::is_inbox(c))
        && let Ok(rt) = tokio::runtime::Handle::try_current()
    {
        let pod = pod.clone();
        rt.spawn(async move { pod.announce_unread().await });
    }
}

/// A computed field's kind that reads another collection.
#[derive(Debug, Clone)]
struct Dep {
    /// The collection of the computed field.
    collection: String,
    field: String,
    kind: usize,
}

/// A field's value in `values` (empty: its default).
fn value_of(def: &Definition, id: &str, values: &Map<String, Value>) -> Value {
    values
        .get(id)
        .cloned()
        .or_else(|| def.by_id(id).map(|f| f.empty_value()))
        .unwrap_or(Value::Null)
}

/// The fields of `def` that read another collection (a lookup or a count).
fn following(def: &Definition) -> Vec<String> {
    def.live_fields()
        .filter(|f| f.compute.iter().any(|c| c.reads().is_some()))
        .map(|f| f.id.clone())
        .collect()
}

/// Compute again the lookups and counts the rows changed in this
/// transaction may have changed, in waves, inside the transaction. Call it
/// before the commit, and [`Followed::finish`] after.
pub fn settle(tx: &Connection, now: i64, caps: Caps) -> rusqlite::Result<Followed> {
    let mut out = Followed::default();
    let mut defs: Option<HashMap<String, Definition>> = None;
    let mut deps: HashMap<String, Vec<Dep>> = HashMap::new();
    // Definitions changed in this transaction (an alert edited): what their
    // rows serve may have changed, so the subject computes that read them
    // follow (decision `notifications-in-a-collection`).
    let changed_defs: HashSet<String> = db::take_defs_changed(tx)?.into_iter().collect();
    let subjects = crate::subject::any(tx)?;
    if subjects && !changed_defs.is_empty() {
        crate::subject::follow(
            tx,
            &HashSet::new(),
            &changed_defs,
            false,
            now,
            caps.text_chars,
        )?;
    }
    for wave in 0.. {
        let changed = db::take_changed(tx)?;
        if changed.is_empty() {
            break;
        }
        for ch in &changed {
            out.rows
                .entry(ch.collection.clone())
                .or_default()
                .insert(ch.id.clone());
        }
        // A row that went takes its notifications with it; `read_at`
        // follows `read` (decision `notifications-in-a-collection`).
        crate::inbox::follow_changes(tx, &changed, now)?;
        // A row read by subject computes: they follow it.
        if subjects && wave < MAX_WAVES {
            let uris: HashSet<String> = changed
                .iter()
                .map(|ch| db::row_uri(&ch.collection, &ch.id))
                .collect();
            crate::subject::follow(tx, &uris, &HashSet::new(), false, now, caps.text_chars)?;
        }
        if wave >= MAX_WAVES {
            tracing::warn!(
                rows = changed.len(),
                "computed fields still changing after {MAX_WAVES} waves (a cycle?); stopped"
            );
            break;
        }
        let defs = match &mut defs {
            Some(d) => d,
            None => {
                let d = db::defs_by_name(tx)?;
                for def in d.values() {
                    for f in def.live_fields() {
                        for (i, c) in f.compute.iter().enumerate() {
                            if let Some(t) = c.reads() {
                                deps.entry(t.to_owned()).or_default().push(Dep {
                                    collection: def.name.clone(),
                                    field: f.id.clone(),
                                    kind: i,
                                });
                            }
                        }
                    }
                }
                defs.insert(d)
            }
        };
        if deps.is_empty() {
            // Nothing reads another collection: nothing to follow.
            break;
        }
        wave_step(tx, defs, &deps, changed, now, caps, &mut out)?;
    }
    keep(tx, &out, now)?;
    Ok(out)
}

/// The rows past a changed collection's [`model::Keep`] go for good:
/// beyond its newest `rows` live rows, or created more than `days` ago.
fn keep(tx: &Connection, out: &Followed, now: i64) -> rusqlite::Result<()> {
    for collection in out.rows.keys() {
        let Some((_, def)) = db::latest_def(tx, collection)? else {
            continue;
        };
        let Some(k) = def.keep else {
            continue;
        };
        let mut rows = db::all_rows(tx, collection, true)?;
        // Newest first.
        rows.reverse();
        let mut live = 0u32;
        for r in rows {
            let old = k.days > 0 && r.created_at < now - i64::from(k.days) * 86_400;
            let over = r.deleted_at.is_none() && {
                live += 1;
                k.rows > 0 && live > k.rows
            };
            if old || over {
                tx.execute(
                    "DELETE FROM collections_rows WHERE collection = ?1 AND id = ?2",
                    rusqlite::params![collection, r.id],
                )?;
                tx.execute(
                    "DELETE FROM collections_field_writers WHERE collection = ?1 AND row_id = ?2",
                    rusqlite::params![collection, r.id],
                )?;
            }
        }
    }
    Ok(())
}

/// One wave: the rows `changed` touched, recomputed where they read them.
fn wave_step(
    tx: &Connection,
    defs: &HashMap<String, Definition>,
    deps: &HashMap<String, Vec<Dep>>,
    changed: Vec<db::Changed>,
    now: i64,
    caps: Caps,
    out: &mut Followed,
) -> rusqlite::Result<()> {
    // (dependent collection, field id, kind) → the keys to match.
    let mut keys: BTreeMap<(String, String, usize), Vec<String>> = BTreeMap::new();
    // Collection → restored rows (their own lookups and counts).
    let mut restored: BTreeMap<String, HashSet<String>> = BTreeMap::new();
    for ch in changed {
        let Some(tdef) = defs.get(&ch.collection) else {
            continue;
        };
        let after = db::row(tx, &ch.collection, &ch.id)?
            .filter(|r| r.deleted_at.is_none())
            .map(|r| r.values);
        if ch.before == after {
            continue;
        }
        if ch.existed && ch.before.is_none() && after.is_some() {
            restored
                .entry(ch.collection.clone())
                .or_default()
                .insert(ch.id.clone());
        }
        let Some(ds) = deps.get(&ch.collection) else {
            continue;
        };
        let sides: Vec<&Map<String, Value>> = ch.before.iter().chain(after.iter()).collect();
        let live_changed = ch.before.is_none() != after.is_none();
        let differs = |id: &str| match (&ch.before, &after) {
            (Some(b), Some(a)) => value_of(tdef, id, b) != value_of(tdef, id, a),
            _ => true,
        };
        for dep in ds {
            let Some(c) = defs
                .get(&dep.collection)
                .and_then(|d| d.by_id(&dep.field))
                .and_then(|f| f.compute.get(dep.kind))
            else {
                continue;
            };
            // A count or a rollup by a datetime key matches by the day it
            // falls on.
            let count_kind = match c {
                Compute::Count { key, .. }
                | Compute::Rollup {
                    via: key,
                    from: Some(_),
                    ..
                } => tdef.by_id(key).map(|f| f.kind),
                _ => None,
            };
            let (key, relevant) = match c {
                Compute::Lookup { key, value, .. } => {
                    (key, live_changed || differs(key) || differs(value))
                }
                Compute::Count {
                    key, conditions, ..
                } => (
                    key,
                    live_changed || differs(key) || conditions.iter().any(|w| differs(&w.field)),
                ),
                Compute::Rollup {
                    via,
                    field,
                    conditions,
                    ..
                } => (
                    via,
                    live_changed
                        || differs(via)
                        || field.as_deref().is_some_and(differs)
                        || conditions.iter().any(|w| differs(&w.field)),
                ),
                Compute::Expr { .. } | Compute::Model { .. } | Compute::Subject { .. } => continue,
            };
            if !relevant {
                continue;
            }
            let entry = keys
                .entry((dep.collection.clone(), dep.field.clone(), dep.kind))
                .or_default();
            for side in &sides {
                // A lookup through a ref matches the read row's own id.
                let k = if key == model::ROW_ID {
                    Some(ch.id.clone())
                } else if let Some(kind) = count_kind {
                    lookup::count_key(kind, &value_of(tdef, key, side))
                } else {
                    lookup::text_of(&value_of(tdef, key, side))
                };
                if let Some(k) = k
                    && !entry.contains(&k)
                {
                    entry.push(k);
                }
            }
        }
    }
    let mut collections: Vec<&String> = keys.keys().map(|(c, _, _)| c).collect();
    collections.extend(restored.keys());
    collections.sort();
    collections.dedup();
    for name in collections {
        let Some(def) = defs.get(name) else {
            continue;
        };
        // This collection's kinds to match: field and which rows.
        let matching: Vec<(&String, Rows)> = keys
            .iter()
            .filter(|((c, _, _), _)| c == name)
            .filter_map(|((_, f, i), ks)| {
                let (from, mode) = match def.by_id(f)?.compute.get(*i)? {
                    Compute::Lookup { from, mode, .. } => (from, *mode),
                    Compute::Count { from, .. }
                    | Compute::Rollup {
                        from: Some(from), ..
                    } => (from, Match::Exact),
                    Compute::Rollup { from: None, .. } => {
                        return Some((f, Rows::Ids(ks.iter().cloned().collect())));
                    }
                    Compute::Expr { .. } | Compute::Model { .. } | Compute::Subject { .. } => {
                        return None;
                    }
                };
                if mode == Match::Exact {
                    let keys = ks.iter().map(|k| model::cache_key(k));
                    return Some((
                        f,
                        Rows::Keys(from, keys.filter(|k| !k.is_empty()).collect()),
                    ));
                }
                let rows = match lookup::matchers(mode, ks, lookup::regex_budget(def)) {
                    Some(ms) => Rows::From(from, ms),
                    None => Rows::Any(from),
                };
                Some((f, rows))
            })
            .collect();
        let back = restored.get(name);
        let own = following(def);
        let mut lookups = Lookups::default();
        for mut row in db::all_rows(tx, name, false)? {
            let mut fields: Vec<&str> = Vec::new();
            if back.is_some_and(|b| b.contains(&row.id)) {
                fields.extend(own.iter().map(String::as_str));
            }
            for (field_id, rows) in &matching {
                if fields.contains(&field_id.as_str()) {
                    continue;
                }
                let hit = match rows {
                    Rows::Ids(ids) => ids.contains(&row.id),
                    Rows::Keys(from, keys) => lookup::text_of(&value_of(def, from, &row.values))
                        .is_some_and(|input| keys.contains(&model::cache_key(&input))),
                    Rows::From(from, ms) => lookup::text_of(&value_of(def, from, &row.values))
                        .is_some_and(|input| ms.iter().any(|m| m.matches(&input))),
                    Rows::Any(from) => lookup::text_of(&value_of(def, from, &row.values)).is_some(),
                };
                if hit {
                    fields.push(field_id.as_str());
                }
            }
            if fields.is_empty() {
                continue;
            }
            let before = row.values.clone();
            if recompute_row(tx, def, &mut row, &fields, &mut lookups, caps, out)? {
                row.updated_at = now;
                db::save_row(tx, name, &row)?;
                // Values from other rows, which a filler may have written
                // (issue #289).
                db::note_writes(tx, name, Some(&before), &row, Some(db::WRITER_DERIVED), now)?;
                out.changed += 1;
            }
        }
    }
    Ok(())
}

/// Which rows of a collection a kind recomputes.
enum Rows<'a> {
    /// Those whose `from` is one of the normalized keys (an exact match:
    /// one look per row, however many keys changed).
    Keys(&'a String, HashSet<String>),
    /// Those whose `from` matches one of the keys.
    From(&'a String, Vec<lookup::KeyMatcher>),
    /// Those whose `from` isn't empty: more `regex` keys changed at once
    /// than are held compiled ([`lookup::MAX_REGEX_BYTES`]).
    Any(&'a String),
    /// Those with one of these ids (the rows a rollup's `via` points at).
    Ids(HashSet<String>),
}

/// Compute `fields` of `row` again; whether a value changed.
fn recompute_row(
    tx: &Connection,
    def: &Definition,
    row: &mut Row,
    fields: &[&str],
    lookups: &mut Lookups,
    caps: Caps,
    out: &mut Followed,
) -> rusqlite::Result<bool> {
    let mut dirty = false;
    // In the definition's order, so a compute that reads an earlier one
    // (decision `shopping-kit`) sees its new value and follows it.
    let mut changed: Vec<String> = Vec::new();
    for field in def.live_fields().filter(|f| f.computed()) {
        let listed = fields.contains(&field.id.as_str());
        let follows = field.compute_sources().iter().any(|s| changed.contains(s));
        if !listed && !follows {
            continue;
        }
        let old = row.values.get(&field.id).cloned();
        if let Some(job) = compute::recompute(tx, def, field, row, lookups, caps.text_chars)? {
            out.jobs.entry(def.name.clone()).or_default().push(job);
        }
        if row.values.get(&field.id) != old.as_ref() {
            dirty = true;
            changed.push(field.id.clone());
        }
    }
    Ok(dirty)
}
