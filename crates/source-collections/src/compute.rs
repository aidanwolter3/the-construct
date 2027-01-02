//! Computed fields (decisions `collection-computed-fields`,
//! `collection-lookups`): a field with `compute` gets its value from the
//! row's other fields whenever they change. `compute` is a list of kinds
//! tried in order (one kind is a list of one); the first that answers wins.
//!
//! - `expr`: an expression ([`crate::expr`]) evaluated inside the write,
//!   e.g. a label `entity.name + " (" + entity.quantity + ")"`.
//! - `lookup`: the value of the best matching rule, a row of another
//!   collection ([`crate::lookup`]), inside the write. With `learn`, a
//!   model's answer and a hand edit become rules there (instead of the
//!   per-input cache below).
//! - `count`: the number of rows of another collection whose key equals
//!   the row's `from` and that match its conditions, inside the write
//!   (a number field's only kind).
//! - `model`: a model's answer to the field's prompt about the source
//!   fields' values, e.g. a grocery item's store section from its name. The
//!   answer for the same inputs comes from `collections_computed` (keyed by
//!   the normalized source values) inside the write; without one, the row
//!   is stored with the field empty (it reads its default) and a background
//!   task asks the [`FieldModel`], caches the answer and updates the row. A
//!   write that sets the field by hand replaces the cached answer for its
//!   inputs, so the next row with those inputs gets the person's value.
//!   Without a model configured the field keeps its default (cached answers
//!   still apply). Inputs waiting for one field are asked about together,
//!   up to [`BATCH`] in one call ([`FieldModel::answer_batch`]); what a
//!   batch leaves unanswered is asked about alone. An input whose answer
//!   still fails is kept in `collections_compute_failures` and asked
//!   again by [`retry_failed`] with backoff, a few times (issue #230).
//!
//! A computed field still takes writes: a value set by hand stays until a
//! source field changes (or the write clears the field), and then the field
//! is computed again. A model, answering in the background, is always the
//! last kind of a list. Lookups and counts also follow the collection they
//! read: a change there computes the affected rows again
//! ([`crate::follow`], decision `live-computed-fields`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use pod_core::{BoxFuture, Pod};
use rusqlite::Connection;
use serde_json::{Map, Value, json};

use crate::db::{self, Row};
use crate::lookup::{self, Rules};
use crate::model::{self, Compute, Definition, Field, Kind};
use crate::{Caps, CollectionsAdapter};

/// What a `model` compute asks.
#[derive(Clone)]
pub struct Question<'a> {
    /// The pod asking (the agent module counts the call against it).
    pub pod: &'a Pod,
    /// The field's prompt ("Which grocery store section is this item in?").
    pub prompt: &'a str,
    /// The source fields' names and values, in order.
    pub inputs: &'a [(String, String)],
    /// The answer's type, and a choice's options.
    pub kind: Kind,
    pub options: &'a [String],
}

/// Several inputs of one field asked about in one call: `q.inputs` names
/// the source fields (their values unused), `items` holds each input's
/// values in that order.
#[derive(Clone)]
pub struct Batch<'a> {
    pub q: Question<'a>,
    pub items: &'a [Vec<String>],
}

/// Answers a [`Question`] with text (coerced to the field's type after).
/// `None`: no answer (an error); the field keeps its default.
pub trait FieldModel: Send + Sync + std::fmt::Debug {
    fn answer<'a>(&'a self, q: Question<'a>) -> BoxFuture<'a, Option<String>>;

    /// Answer every item of `b` in one call: one text per item, in order
    /// (`None` for an item it didn't answer). `None` (the default): this
    /// model answers one at a time.
    fn answer_batch<'a>(&'a self, b: Batch<'a>) -> BoxFuture<'a, Option<Vec<Option<String>>>> {
        let _ = b;
        Box::pin(async { None })
    }
}

/// Most inputs asked about in one call (a text answer: [`TEXT_BATCH`]).
pub const BATCH: usize = 50;
/// Most inputs of a text field in one call (longer answers).
pub const TEXT_BATCH: usize = 10;

/// How many inputs of a `kind` field one call asks about.
pub fn batch_size(kind: Kind) -> usize {
    if kind == Kind::Text {
        TEXT_BATCH
    } else {
        BATCH
    }
}

/// The `feature` of `model` computes' calls (metrics, budgets).
const LLM_FEATURE: &str = "collections";

/// What an answer of `kind` is ("exactly one of these options ...").
fn answer_shape(q: &Question<'_>) -> String {
    match q.kind {
        Kind::Choice => format!(
            "exactly one of these options and nothing else:\n{}",
            q.options.join("\n")
        ),
        Kind::Number => "a number and nothing else".into(),
        Kind::Bool => "true or false and nothing else".into(),
        Kind::Date => "a date as YYYY-MM-DD and nothing else".into(),
        Kind::Datetime => "a date and time as YYYY-MM-DDTHH:MM and nothing else".into(),
        Kind::Text | Kind::Ref => "the text only, with no preamble".into(),
        Kind::Quantity => "an amount and a unit (such as 1 1/2 cups) and nothing else".into(),
    }
}

/// The prompt a [`Question`] sends.
pub fn prompt_text(q: &Question<'_>) -> String {
    let inputs: Vec<String> = q.inputs.iter().map(|(n, v)| format!("{n}: {v}")).collect();
    format!(
        "{}\n\n{}\n\nAnswer with {}.",
        q.prompt,
        inputs.join("\n"),
        answer_shape(q)
    )
}

/// The prompt a [`Batch`] sends: the question once, then the items
/// numbered from 1, each as its fields' names and values.
pub fn batch_prompt_text(b: &Batch<'_>) -> String {
    let items: Vec<String> = b
        .items
        .iter()
        .enumerate()
        .map(|(i, values)| {
            let fields: Map<String, Value> =
                b.q.inputs
                    .iter()
                    .map(|(n, _)| n.clone())
                    .zip(values.iter().map(|v| json!(v)))
                    .collect();
            format!("{}. {}", i + 1, Value::Object(fields))
        })
        .collect();
    format!(
        "{}\n\nAnswer this for each numbered item below, with {} for each.\n\n{}\n\n\
         Reply with JSON: {{\"answers\": [{{\"item\": <its number>, \"answer\": <the answer, as text>}}, ...]}}, \
         one entry per item.",
        b.q.prompt,
        answer_shape(&b.q),
        items.join("\n")
    )
}

/// The structured-output schema of a batch answer.
fn batch_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "answers": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "item": { "type": "integer" },
                        "answer": { "type": "string" },
                    },
                    "required": ["item", "answer"],
                    "additionalProperties": false,
                },
            },
        },
        "required": ["answers"],
        "additionalProperties": false,
    })
}

/// A batch answer's text as one answer per item (`n` items, numbered from
/// 1): `{"answers": [{item, answer}]}`, or a map from number to answer;
/// the JSON may sit in a code fence. An item it misses (or answers twice)
/// is `None`.
pub fn parse_batch(text: &str, n: usize) -> Vec<Option<String>> {
    let mut out = vec![None; n];
    let (Some(start), Some(end)) = (text.find('{'), text.rfind('}')) else {
        return out;
    };
    let Ok(Value::Object(o)) = serde_json::from_str::<Value>(&text[start..=end.max(start)]) else {
        return out;
    };
    let as_text = |v: &Value| match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        Value::Number(_) | Value::Bool(_) => Some(v.to_string()),
        _ => None,
    };
    let mut seen = vec![0u32; n];
    let mut put = |i: Option<usize>, v: Option<String>| {
        if let Some(i) = i.filter(|i| (1..=n).contains(i)) {
            seen[i - 1] += 1;
            out[i - 1] = if seen[i - 1] == 1 { v } else { None };
        }
    };
    match o.get("answers") {
        Some(Value::Array(a)) => {
            for e in a {
                let i = match &e["item"] {
                    Value::Number(x) => x.as_u64().map(|x| x as usize),
                    Value::String(s) => s.trim().parse().ok(),
                    _ => None,
                };
                put(i, as_text(&e["answer"]));
            }
        }
        _ => {
            for (k, v) in &o {
                put(k.trim().trim_end_matches('.').parse().ok(), as_text(v));
            }
        }
    }
    out
}

/// The pod's [`FieldModel`]: a cheap-tier task for the agent module
/// ([`construct_agent::Agent`]: the `model` jack, daily budgets, retries).
#[derive(Debug, Clone)]
pub struct PodModel {
    agent: Arc<construct_agent::Agent>,
}

impl PodModel {
    pub fn new(agent: Arc<construct_agent::Agent>) -> Self {
        Self { agent }
    }

    /// Over [`construct_agent::Agent::from_env`]; `None` unless the server
    /// names a cheap model ([`construct_agent::CHEAP_MODEL_VAR`]).
    pub fn from_env() -> Option<Arc<dyn FieldModel>> {
        let agent = construct_agent::Agent::from_env()?;
        agent.model(construct_agent::Tier::Cheap)?;
        Some(Arc::new(Self::new(agent)))
    }
}

impl FieldModel for PodModel {
    fn answer<'a>(&'a self, q: Question<'a>) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let task = construct_agent::Task::new(
                LLM_FEATURE,
                construct_agent::Tier::Cheap,
                prompt_text(&q),
            )
            .max_tokens(if q.kind == Kind::Text { 300 } else { 32 });
            match self.agent.run(q.pod.store(), task).await {
                Ok(out) => {
                    let t = out.text();
                    (!t.trim().is_empty()).then_some(t)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "computing a collection field failed");
                    None
                }
            }
        })
    }

    fn answer_batch<'a>(&'a self, b: Batch<'a>) -> BoxFuture<'a, Option<Vec<Option<String>>>> {
        Box::pin(async move {
            let per = if b.q.kind == Kind::Text { 300 } else { 40 };
            let tokens = (b.items.len() as u32 * per + 200).min(16_000);
            let task = construct_agent::Task::new(
                LLM_FEATURE,
                construct_agent::Tier::Cheap,
                batch_prompt_text(&b),
            )
            .max_tokens(tokens)
            .schema(batch_schema());
            match self.agent.run(b.q.pod.store(), task).await {
                Ok(out) => Some(parse_batch(&out.text(), b.items.len())),
                Err(e) => {
                    tracing::warn!(error = %e, "computing collection fields in a batch failed");
                    None
                }
            }
        })
    }
}

/// A model's answer as a value of `field`: text trimmed; other types also
/// without surrounding quotes or a final period. `None`: it isn't one.
pub fn coerce_answer(field: &Field, answer: &str, max_chars: usize) -> Option<Value> {
    let a = answer.trim();
    let a = if field.kind == Kind::Text {
        a
    } else {
        a.trim_matches(|c: char| c == '"' || c == '\'' || c == '.' || c == '`')
            .trim()
    };
    model::coerce(field, &json!(a), max_chars).ok().flatten()
}

/// One row field to compute with the model in the background.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub row_id: String,
    pub field_id: String,
    /// The source values (as text, in `from` order) and their cache key.
    pub inputs: Vec<String>,
    pub key: String,
    /// The input of a lookup that learns the answer (its `from` value).
    pub learn_input: Option<String>,
}

/// A value as text for a model or a cache key (`None`: empty).
fn as_text(v: &Value) -> Option<String> {
    let s = match v {
        Value::Null => return None,
        Value::String(s) => s.trim().to_owned(),
        other => other.to_string(),
    };
    (!s.is_empty()).then_some(s)
}

/// A field's value in `values` (empty: its default).
fn value_of(def: &Definition, id: &str, values: &Map<String, Value>) -> Value {
    values
        .get(id)
        .cloned()
        .or_else(|| def.by_id(id).and_then(|f| f.default.clone()))
        .unwrap_or(Value::Null)
}

/// A `model` compute's inputs in `values` and their cache key; `None` when
/// every source is empty (nothing to ask about).
fn inputs(
    def: &Definition,
    from: &[String],
    values: &Map<String, Value>,
) -> Option<(Vec<String>, String)> {
    let texts: Vec<String> = from
        .iter()
        .map(|id| as_text(&value_of(def, id, values)).unwrap_or_default())
        .collect();
    if texts.iter().all(String::is_empty) {
        return None;
    }
    let key = texts
        .iter()
        .map(|t| model::cache_key(t))
        .collect::<Vec<_>>()
        .join("\u{1f}");
    Some((texts, key))
}

/// What the sources of `compute` read in `values`, to tell whether they
/// changed.
fn source_state(def: &Definition, field: &Field, values: &Map<String, Value>) -> Vec<Value> {
    field
        .compute_sources()
        .iter()
        .map(|id| value_of(def, id, values))
        .collect()
}

/// A cached answer that still fits `field`.
fn cached(
    conn: &Connection,
    def: &Definition,
    field: &Field,
    key: &str,
    max_chars: usize,
) -> rusqlite::Result<Option<Value>> {
    let Some(v) = db::computed(conn, &def.name, &field.id, key)? else {
        return Ok(None);
    };
    Ok(model::coerce(field, &v, max_chars).ok().flatten())
}

/// Evaluate an `expr` kind `c` of `field` over `values`: its value, or
/// `None` (empty) when it has none or it doesn't fit the type.
pub fn eval_expr(
    def: &Definition,
    field: &Field,
    c: &Compute,
    values: &Map<String, Value>,
    max_chars: usize,
) -> Option<Value> {
    let e = c.parsed()?;
    let v = crate::expr::eval(&e, &|id| value_of(def, id, values)).ok()?;
    model::coerce(field, &v, max_chars).ok().flatten()
}

/// The rules of each lookup kind and the counts of each count kind,
/// loaded once per write, backfill or wave of [`crate::follow`].
#[derive(Debug, Default)]
pub struct Lookups {
    rules: BTreeMap<(String, usize), Rules>,
    rollups: BTreeMap<(String, usize), Rolled>,
}

/// One rollup or count: the values it aggregates, by group, and the answers
/// worked out so far. Any number of rows may share a group (a rollup by
/// key), so a group is aggregated once, not once for each of them.
#[derive(Debug, Default)]
struct Rolled {
    groups: HashMap<String, Vec<Value>>,
    answers: HashMap<String, Option<Value>>,
}

impl Lookups {
    /// What rollup or count kind `i` of `field` answers for the rows of
    /// `group` (an id, or a normalized key; `None`: no rows), as the field
    /// stores it.
    fn rolled_up(
        &mut self,
        conn: &Connection,
        field: &Field,
        i: usize,
        op: model::RollupOp,
        group: Option<String>,
        max_chars: usize,
    ) -> rusqlite::Result<Option<Value>> {
        let k = (field.id.clone(), i);
        if !self.rollups.contains_key(&k) {
            let rolled = Rolled {
                groups: rollup_index(conn, &field.compute[i])?,
                ..Rolled::default()
            };
            self.rollups.insert(k.clone(), rolled);
        }
        let rolled = self.rollups.get_mut(&k).expect("inserted above");
        let aggregated = |values: &[Value]| {
            aggregate(op, field.kind, values)
                .and_then(|v| model::coerce(field, &v, max_chars).ok().flatten())
        };
        // No rows: nothing to remember, and any number of such groups.
        let Some((group, values)) = group.and_then(|g| rolled.groups.get(&g).map(|v| (g, v)))
        else {
            return Ok(aggregated(&[]));
        };
        Ok(rolled
            .answers
            .entry(group)
            .or_insert_with(|| aggregated(values))
            .clone())
    }

    fn rules(
        &mut self,
        conn: &Connection,
        def: &Definition,
        field: &Field,
        i: usize,
    ) -> rusqlite::Result<&Rules> {
        let k = (field.id.clone(), i);
        if !self.rules.contains_key(&k) {
            let r = Rules::load(conn, &field.compute[i], lookup::regex_budget(def))?;
            self.rules.insert(k.clone(), r);
        }
        Ok(&self.rules[&k])
    }
}

/// The rows a rollup or a count reads, grouped by the id their `via` holds
/// or by their normalized key (see [`Lookups::rolled_up`]: the rolled-up
/// field's values, or `true` per row without a field; empty for another
/// kind, or when the collection or that field is gone).
fn rollup_index(
    conn: &Connection,
    compute: &Compute,
) -> rusqlite::Result<HashMap<String, Vec<Value>>> {
    let mut out: HashMap<String, Vec<Value>> = HashMap::new();
    let (collection, key, by_key, field, conditions) = match compute {
        Compute::Rollup {
            collection,
            via,
            from,
            field,
            conditions,
            ..
        } => (collection, via, from.is_some(), field.as_ref(), conditions),
        Compute::Count {
            collection,
            key,
            conditions,
            ..
        } => (collection, key, true, None, conditions),
        _ => return Ok(out),
    };
    let Some((_, other)) = db::latest_def(conn, collection)? else {
        return Ok(out);
    };
    let Some(kf) = other.by_id(key).filter(|f| f.live()) else {
        return Ok(out);
    };
    let vf = field.and_then(|f| other.by_id(f)).filter(|f| f.live());
    for r in db::all_rows(conn, collection, false)? {
        let held = r.values.get(&kf.id);
        let group = if by_key {
            let v = held.cloned().unwrap_or_else(|| kf.empty_value());
            lookup::count_key(kf.kind, &v).map(|k| model::cache_key(&k))
        } else {
            held.and_then(Value::as_str).map(str::to_owned)
        };
        let Some(group) = group else {
            continue;
        };
        if !conditions.iter().all(|c| c.matches(&other, &r.values)) {
            continue;
        }
        let v = match vf {
            Some(f) => r
                .values
                .get(&f.id)
                .cloned()
                .unwrap_or_else(|| f.empty_value()),
            None => json!(true),
        };
        out.entry(group).or_default().push(v);
    }
    Ok(out)
}

/// A rollup's answer over `values` (see [`model::RollupOp`]) for a field of
/// kind `kind`; `None`: empty.
pub fn aggregate(op: model::RollupOp, kind: Kind, values: &[Value]) -> Option<Value> {
    use model::RollupOp as Op;
    let numbers = || {
        values
            .iter()
            .filter_map(|v| v.as_f64().filter(|x| x.is_finite()))
    };
    match op {
        Op::Count => Some(json!(values.len())),
        Op::Any => Some(json!(!values.is_empty())),
        Op::Sum => {
            let qs: Vec<crate::quantity::Quantity> = values
                .iter()
                .filter_map(crate::quantity::from_value)
                .collect();
            if kind == Kind::Quantity {
                let s = crate::quantity::sum(&qs);
                return (!s.parts.is_empty()).then(|| s.to_value());
            }
            Some(model::number_value(numbers().sum::<f64>()))
        }
        Op::Min => numbers().reduce(f64::min).map(model::number_value),
        Op::Max => numbers().reduce(f64::max).map(model::number_value),
        Op::List => {
            let mut seen: HashSet<String> = HashSet::new();
            let mut out: Vec<String> = Vec::new();
            for v in values {
                let t = match v {
                    Value::Null => continue,
                    Value::String(s) => s.trim().to_owned(),
                    other if crate::quantity::from_value(other).is_some() => {
                        crate::quantity::text_of(other)
                    }
                    other => other.to_string(),
                };
                if !t.is_empty() && seen.insert(model::cache_key(&t)) {
                    out.push(t);
                }
            }
            (!out.is_empty()).then(|| json!(out.join(", ")))
        }
    }
}

/// What computing a field gave.
#[derive(Debug, Clone, PartialEq)]
enum Answer {
    /// A value now (an expression, a rule or a cached model answer).
    Now(Value),
    /// The model must be asked.
    Later(Job),
    /// No kind answered: the field reads its default.
    None,
}

/// Compute `field` over `row`'s values (the field itself left out, but
/// for an expression's): each
/// kind in order until one answers.
fn answer(
    conn: &Connection,
    def: &Definition,
    field: &Field,
    row: &Row,
    lookups: &mut Lookups,
    max_chars: usize,
) -> rusqlite::Result<Answer> {
    let mut values = row.values.clone();
    // An expression may read the field's own last value (a running lowest,
    // a first price seen: decision `research-per-row`); other kinds never
    // see it.
    if !field
        .compute
        .iter()
        .all(|c| matches!(c, Compute::Expr { .. }))
    {
        values.remove(&field.id);
    }
    // `entity.id` in an expression: the row's own id (never a field id).
    values.insert(model::ROW_ID.to_owned(), json!(row.id));
    let learning = field.learning_lookup();
    for (i, c) in field.compute.iter().enumerate() {
        match c {
            Compute::Expr { .. } => {
                if let Some(v) = eval_expr(def, field, c, &values, max_chars) {
                    return Ok(Answer::Now(v));
                }
            }
            Compute::Lookup { from, .. } => {
                let Some(input) = lookup::text_of(&value_of(def, from, &values)) else {
                    continue;
                };
                let found = lookups.rules(conn, def, field, i)?.find(&input).cloned();
                if let Some(v) =
                    found.and_then(|v| model::coerce(field, &v, max_chars).ok().flatten())
                {
                    return Ok(Answer::Now(v));
                }
            }
            Compute::Subject { from, value } => {
                let uri = value_of(def, from, &values);
                if let Some(v) = subject_value(conn, uri.as_str().unwrap_or(""), value)?
                    .and_then(|v| model::coerce(field, &v, max_chars).ok().flatten())
                {
                    return Ok(Answer::Now(v));
                }
            }
            Compute::Count { .. } | Compute::Rollup { .. } => {
                let (op, from) = match c {
                    Compute::Rollup { op, from, .. } => (*op, from.as_ref()),
                    Compute::Count { from, .. } => (model::RollupOp::Count, Some(from)),
                    _ => unreachable!("matched above"),
                };
                let group = match from {
                    Some(from) => {
                        lookup::text_of(&value_of(def, from, &values)).map(|t| model::cache_key(&t))
                    }
                    None => Some(row.id.clone()),
                };
                return Ok(
                    match lookups.rolled_up(conn, field, i, op, group, max_chars)? {
                        Some(v) => Answer::Now(v),
                        None => Answer::None,
                    },
                );
            }
            Compute::Model { from, .. } => {
                let Some((texts, key)) = inputs(def, from, &values) else {
                    continue;
                };
                // With a learning lookup, its rules are what was learned.
                if learning.is_none()
                    && let Some(v) = cached(conn, def, field, &key, max_chars)?
                {
                    return Ok(Answer::Now(v));
                }
                let learn_input = match learning {
                    Some(Compute::Lookup { from, .. }) => {
                        lookup::text_of(&value_of(def, from, &values))
                    }
                    _ => None,
                };
                return Ok(Answer::Later(Job {
                    row_id: row.id.clone(),
                    field_id: field.id.clone(),
                    inputs: texts,
                    key,
                    learn_input,
                }));
            }
        }
    }
    Ok(Answer::None)
}

/// What the live row entity URI `uri` names serves as `name` (as clients
/// get it: its fields by name and the derived names, e.g. `alert_matched`);
/// `None` when it names no live row of a collection, or the row serves no
/// such value ([`Compute::Subject`]).
pub(crate) fn subject_value(
    conn: &Connection,
    uri: &str,
    name: &str,
) -> rusqlite::Result<Option<Value>> {
    let Some((collection, id)) = uri
        .strip_prefix("collections://")
        .and_then(|r| r.split_once('/'))
        .filter(|(c, id)| !c.is_empty() && !id.is_empty() && !id.contains('/'))
    else {
        return Ok(None);
    };
    let Some((_, def)) = db::latest_def(conn, collection)? else {
        return Ok(None);
    };
    let Some(row) = db::row(conn, collection, id)?.filter(|r| r.deleted_at.is_none()) else {
        return Ok(None);
    };
    let rec = db::row_record(&def, &row, pod_core::util::now_secs());
    Ok(rec.0.get(name).cloned().filter(|v| !v.is_null()))
}

/// Compute `field` of `row` now: the field is set to the answer, or left
/// empty (its default) until a [`Job`] is answered.
pub(crate) fn recompute(
    conn: &Connection,
    def: &Definition,
    field: &Field,
    row: &mut Row,
    lookups: &mut Lookups,
    max_chars: usize,
) -> rusqlite::Result<Option<Job>> {
    let a = answer(conn, def, field, row, lookups, max_chars)?;
    row.values.remove(&field.id);
    Ok(match a {
        Answer::Now(v) => {
            row.values.insert(field.id.clone(), v);
            None
        }
        Answer::Later(job) => Some(job),
        Answer::None => None,
    })
}

/// After a write to `row` (its values `before` the write, `None` for a
/// create; `write`: the names it set), inside the write's transaction. A
/// computed field is computed again when a create leaves it empty, when the
/// write clears it, or when a source field changed and the write doesn't
/// set it. A field set by hand teaches its learning lookup (a rule), else
/// its model's cache. `writer` is who the write counts as
/// ([`db::note_writes`]): the rule it teaches is theirs too. Answers the
/// jobs for [`spawn`].
#[allow(clippy::too_many_arguments)]
pub fn after_write(
    conn: &Connection,
    def: &Definition,
    before: Option<&Map<String, Value>>,
    row: &mut Row,
    write: &Map<String, Value>,
    writer: Option<&str>,
    now: i64,
    caps: Caps,
) -> rusqlite::Result<Vec<Job>> {
    let mut jobs = Vec::new();
    let mut lookups = Lookups::default();
    for field in def.live_fields() {
        if !field.computed() {
            continue;
        }
        let written = write
            .iter()
            .find(|(n, _)| def.field(n).is_some_and(|f| f.id == field.id))
            .map(|(_, v)| v);
        let cleared =
            written.is_some_and(|v| v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()));
        if written.is_some() && !cleared {
            // A value set by hand: kept, and the answer for these inputs
            // from now on.
            if let Some(v) = row.values.get(&field.id) {
                teach(conn, def, field, before, row, v, writer, now, caps)?;
            }
            continue;
        }
        let needed = cleared
            || match before {
                None => true,
                Some(b) => source_state(def, field, b) != source_state(def, field, &row.values),
            };
        if needed
            && let Some(job) = recompute(conn, def, field, row, &mut lookups, caps.text_chars)?
        {
            jobs.push(job);
        }
    }
    Ok(jobs)
}

/// `writer` set `field` to `v` in `row` (its values `before` the write): a
/// learning lookup gets (or changes) the rule for its input; else a model
/// remembers the answer.
#[allow(clippy::too_many_arguments)]
fn teach(
    conn: &Connection,
    def: &Definition,
    field: &Field,
    before: Option<&Map<String, Value>>,
    row: &Row,
    v: &Value,
    writer: Option<&str>,
    now: i64,
    caps: Caps,
) -> rusqlite::Result<()> {
    let values = &row.values;
    if let Some(c @ Compute::Lookup { from, .. }) = field.learning_lookup() {
        if let Some(input) = lookup::text_of(&value_of(def, from, values)) {
            // The input is this write's, or whoever wrote it before (the
            // write's own records come after this).
            let mut writers = db::row_writers(conn, &def.name, &row.id)?;
            for id in values.keys() {
                if before.and_then(|b| b.get(id)) != values.get(id) {
                    match writer {
                        Some(w) => writers.insert(id.clone(), w.to_owned()),
                        None => writers.remove(id),
                    };
                }
            }
            let key = db::writer_of(def, values, &writers, from);
            let learned = lookup::Learned {
                key: key.as_deref(),
                value: writer,
            };
            lookup::learn(
                conn,
                c,
                &input,
                v,
                learned,
                lookup::regex_budget(def),
                true,
                now,
                caps,
            )?;
        }
        return Ok(());
    }
    if let Some((from, _)) = field.model_step()
        && let Some((_, key)) = inputs(def, from, values)
    {
        db::remember_computed(conn, &def.name, &field.id, &key, v, db::SOURCE_EDIT, now)?;
    }
    Ok(())
}

/// Keep who wrote what `before`'s computes put in the rows, when `after`
/// computes a field another way or not at all, inside `tx` and before
/// [`backfill`]. The values stay, but a computed value has no record of its
/// own: whose it is reads from the definition ([`db::writer_of`]), so without
/// this what Claude's expression, a model or another row gave would become
/// the owner's (decision `mcp-access-levels`). Rows in the trash count too:
/// they can come back.
pub fn keep_writers(
    tx: &Connection,
    before: &Definition,
    after: &Definition,
    now: i64,
) -> rusqlite::Result<()> {
    let changed: Vec<&Field> = before
        .fields
        .iter()
        .filter(|f| f.computed() && after.by_id(&f.id).is_none_or(|a| a.compute != f.compute))
        .collect();
    if changed.is_empty() {
        return Ok(());
    }
    let writers = db::field_writers(tx, &before.name)?;
    let none = Default::default();
    for r in db::all_rows(tx, &before.name, true)? {
        let recorded = writers.get(&r.id).unwrap_or(&none);
        for f in &changed {
            if r.values.get(&f.id).is_some_and(|v| !v.is_null())
                && let Some(w) = db::writer_of(before, &r.values, recorded, &f.id)
            {
                db::note_field_writer(tx, &before.name, &r.id, &f.id, &w, now)?;
            }
        }
    }
    Ok(())
}

/// After a change that adds or changes field `field_id`'s compute (`all`:
/// or asks to compute it again), inside `tx`. A field computed only by
/// expressions or by a count is computed for every live row. Otherwise a
/// value already there may be a person's: an empty field is computed (a model job, at
/// most `limit`); with `all`, a row with a value gets what an expression,
/// a rule or the cache answers now, and keeps its value when only the model
/// could answer. A learning lookup first learns the field's cached model
/// answers as rules. A value computed here is `writer`'s; with none, whose it
/// is reads from the new compute, so an older record of it goes.
#[allow(clippy::too_many_arguments)]
pub fn backfill(
    tx: &Connection,
    def: &Definition,
    field_id: &str,
    all: bool,
    writer: Option<&str>,
    limit: usize,
    now: i64,
    caps: Caps,
) -> rusqlite::Result<Vec<Job>> {
    let max_chars = caps.text_chars;
    let Some(field) = def.by_id(field_id).filter(|f| f.live() && f.computed()) else {
        return Ok(Vec::new());
    };
    if let Some(c) = field.learning_lookup() {
        learn_cache(tx, def, field, c, now, caps)?;
    }
    let only_expr = field.compute.iter().all(|c| {
        matches!(
            c,
            Compute::Expr { .. } | Compute::Count { .. } | Compute::Rollup { .. }
        )
    });
    let mut lookups = Lookups::default();
    let mut jobs = Vec::new();
    for mut r in db::all_rows(tx, &def.name, false)? {
        let old = r.values.get(&field.id).cloned();
        if only_expr || old.is_none() {
            match recompute(tx, def, field, &mut r, &mut lookups, max_chars)? {
                Some(job) if jobs.len() < limit => jobs.push(job),
                _ => {}
            }
        } else if all && let Answer::Now(v) = answer(tx, def, field, &r, &mut lookups, max_chars)? {
            r.values.insert(field.id.clone(), v);
        }
        if r.values.get(&field.id) != old.as_ref() {
            db::save_row_values(tx, &def.name, &r)?;
            if let Some(w) = writer {
                db::note_field_writer(tx, &def.name, &r.id, &field.id, w, now)?;
            }
        }
        if writer.is_none() && (only_expr || r.values.get(&field.id) != old.as_ref()) {
            db::clear_field_writer(tx, &def.name, &r.id, &field.id)?;
        }
    }
    Ok(jobs)
}

/// Learn `field`'s cached model answers (one source, the lookup's) as
/// rules of lookup `c`: what was learned before the lookup becomes visible
/// and editable. People's answers replace rules; models' don't. The cache
/// doesn't say whose the inputs were, nor whether Claude gave an answer, so
/// the rules count as made from other rows ([`db::WRITER_DERIVED`]).
fn learn_cache(
    tx: &Connection,
    def: &Definition,
    field: &Field,
    c: &Compute,
    now: i64,
    caps: Caps,
) -> rusqlite::Result<()> {
    let Compute::Lookup { from, .. } = c else {
        return Ok(());
    };
    if field.model_step().map(|(f, _)| f) != Some(std::slice::from_ref(from)) {
        return Ok(());
    }
    for (key, value, source) in db::computed_answers(tx, &def.name, &field.id)? {
        if let Some(v) = model::coerce(field, &value, caps.text_chars).ok().flatten() {
            let edit = source == db::SOURCE_EDIT;
            let learned = lookup::Learned {
                key: Some(db::WRITER_DERIVED),
                value: Some(if edit {
                    db::WRITER_DERIVED
                } else {
                    db::WRITER_MODEL
                }),
            };
            lookup::learn(
                tx,
                c,
                &key,
                &v,
                learned,
                lookup::regex_budget(def),
                edit,
                now,
                caps,
            )?;
        }
    }
    Ok(())
}

/// Inputs of one field waiting for the model, with the rows that need them.
#[derive(Debug, Clone)]
struct Pending {
    key: String,
    texts: Vec<String>,
    learn_input: Option<String>,
    row_ids: Vec<String>,
}

/// Ask the model for `jobs` of `collection` in the background (each
/// distinct input once, up to [`batch_size`] inputs of a field per call),
/// cache the answers and update the rows that still need them. An input
/// that gets no answer is recorded for [`retry_failed`]. Without a model,
/// nothing happens.
pub fn spawn(pod: &Pod, collection: &str, jobs: Vec<Job>) {
    if jobs.is_empty() {
        return;
    }
    let Some(adapter) = pod.adapter::<CollectionsAdapter>() else {
        return;
    };
    let Some(field_model) = adapter.model.clone() else {
        return;
    };
    let caps = adapter.caps();
    let weak = Arc::downgrade(pod);
    let collection = collection.to_owned();
    // Started by a scoped credential's call: held to its fetch limit.
    let limit = pod_core::grant::fetch_limit();
    tokio::spawn(pod_core::grant::with_fetch_limit(limit, async move {
        let Some(pod) = weak.upgrade() else { return };
        // Model work needs the pod's `model` jack (decision `jacks`).
        let allowed = pod_core::jacks::core_plugged(pod.store(), pod_core::jacks::MODEL);
        drop(pod);
        if !allowed {
            return;
        }
        // field id → key → its inputs and rows, in a stable order.
        let mut fields: BTreeMap<String, BTreeMap<String, Pending>> = BTreeMap::new();
        for j in jobs {
            fields
                .entry(j.field_id)
                .or_default()
                .entry(j.key.clone())
                .or_insert_with(|| Pending {
                    key: j.key,
                    texts: j.inputs,
                    learn_input: j.learn_input,
                    row_ids: Vec::new(),
                })
                .row_ids
                .push(j.row_id);
        }
        for (field_id, pending) in fields {
            let pending: Vec<Pending> = pending.into_values().collect();
            if !answer_field(&weak, &*field_model, &collection, &field_id, pending, caps).await {
                return;
            }
        }
    }));
}

/// Ask about `pending` inputs of field `field_id`, a batch at a time, and
/// store each batch's answers and failures in one transaction. `false`:
/// the pod is gone.
async fn answer_field(
    weak: &std::sync::Weak<pod_core::AppState>,
    field_model: &dyn FieldModel,
    collection: &str,
    field_id: &str,
    pending: Vec<Pending>,
    caps: Caps,
) -> bool {
    let max_chars = caps.text_chars;
    let Some(pod) = weak.upgrade() else {
        return false;
    };
    let name = collection.to_owned();
    let Ok(Some((_, def))) = pod
        .blocking(move |s| s.with_conn(|c| db::latest_def(c, &name)))
        .await
    else {
        return false;
    };
    drop(pod);
    let Some(field) = def.by_id(field_id).filter(|f| f.live()).cloned() else {
        return true;
    };
    let Some((from, prompt)) = field.model_step().map(|(f, p)| (f.to_vec(), p.to_owned())) else {
        return true;
    };
    let pending: Vec<Pending> = pending
        .into_iter()
        .filter(|p| p.texts.len() == from.len())
        .collect();
    let names: Vec<String> = from.iter().map(|id| def.name_of(id)).collect();
    for chunk in pending.chunks(batch_size(field.kind)) {
        let mut answers: Vec<Option<Value>> = vec![None; chunk.len()];
        if chunk.len() > 1 {
            let items: Vec<Vec<String>> = chunk.iter().map(|p| p.texts.clone()).collect();
            let named: Vec<(String, String)> =
                names.iter().map(|n| (n.clone(), String::new())).collect();
            let Some(pod) = weak.upgrade() else {
                return false;
            };
            let batch = field_model
                .answer_batch(Batch {
                    q: Question {
                        pod: &pod,
                        prompt: &prompt,
                        inputs: &named,
                        kind: field.kind,
                        options: &field.options,
                    },
                    items: &items,
                })
                .await;
            drop(pod);
            if let Some(texts) = batch {
                for (a, t) in answers.iter_mut().zip(texts) {
                    *a = t.and_then(|t| coerce_answer(&field, &t, max_chars));
                }
            }
        }
        // What the batch missed (or a batch of one): asked alone.
        for (p, a) in chunk.iter().zip(answers.iter_mut()) {
            if a.is_some() {
                continue;
            }
            let named: Vec<(String, String)> =
                names.iter().cloned().zip(p.texts.iter().cloned()).collect();
            let Some(pod) = weak.upgrade() else {
                return false;
            };
            let answer = field_model
                .answer(Question {
                    pod: &pod,
                    prompt: &prompt,
                    inputs: &named,
                    kind: field.kind,
                    options: &field.options,
                })
                .await;
            drop(pod);
            *a = answer.and_then(|t| coerce_answer(&field, &t, max_chars));
            if a.is_none() {
                tracing::info!(collection, field = field.name, "no computed value");
            }
        }
        let Some(pod) = weak.upgrade() else {
            return false;
        };
        let (name, fid) = (collection.to_owned(), field_id.to_owned());
        let done: Vec<(Pending, Option<Value>)> = chunk.iter().cloned().zip(answers).collect();
        let updated = pod
            .blocking(move |s| {
                s.transaction(|tx| {
                    let now = pod_core::util::now_secs();
                    let mut n = 0;
                    for (p, value) in &done {
                        match value {
                            Some(v) => {
                                n += store_answer(tx, &name, &fid, p, v.clone(), now, caps)?;
                                db::clear_compute_failure(tx, &name, &fid, &p.key)?;
                            }
                            None => {
                                db::record_compute_failure(
                                    tx, &name, &fid, &p.key, &p.row_ids, now,
                                )?;
                            }
                        }
                    }
                    // The rows and rules it changed move what reads them.
                    let followed = crate::follow::settle(tx, now, caps)?;
                    Ok((n, followed))
                })
            })
            .await;
        match updated {
            Ok((0, followed)) => followed.finish(&pod),
            // The rows it answered and those that followed, in one
            // event (decision `scoped-data-events`).
            Ok((_, followed)) => followed.publish(&pod, None),
            Err(e) => tracing::warn!(?e, "storing a computed value failed"),
        }
    }
    true
}

/// Store the model's `value` for `p` (an input of field `field_id`): learned
/// as a rule or cached, and set on the rows still waiting for it. The rows
/// and rules it changed.
fn store_answer(
    tx: &Connection,
    name: &str,
    field_id: &str,
    p: &Pending,
    value: Value,
    now: i64,
    caps: Caps,
) -> rusqlite::Result<usize> {
    let max_chars = caps.text_chars;
    let Some((_, def)) = db::latest_def(tx, name)? else {
        return Ok(0);
    };
    let Some(field) = def.by_id(field_id).filter(|f| f.live()) else {
        return Ok(0);
    };
    let Some((from, _)) = field.model_step() else {
        return Ok(0);
    };
    let mut n = 0;
    let value = match (field.learning_lookup(), &p.learn_input) {
        // Learned as a rule; a rule may answer already (a person's, which
        // wins).
        (Some(c), Some(input)) => {
            // The rule's key is the text of the rows that asked: theirs
            // whoever wrote it.
            let mut key = None;
            if let Compute::Lookup { from, .. } = c {
                for id in &p.row_ids {
                    let writers = db::row_writers(tx, name, id)?;
                    let values = db::row(tx, name, id)?.map(|r| r.values).unwrap_or_default();
                    key = db::writer_of(&def, &values, &writers, from);
                    if key.is_some() {
                        break;
                    }
                }
            }
            let learned = lookup::Learned {
                key: key.as_deref(),
                value: Some(db::WRITER_MODEL),
            };
            if lookup::learn(
                tx,
                c,
                input,
                &value,
                learned,
                lookup::regex_budget(&def),
                false,
                now,
                caps,
            )? {
                n += 1;
            }
            Rules::load(tx, c, lookup::regex_budget(&def))?
                .find(input)
                .and_then(|v| model::coerce(field, v, max_chars).ok().flatten())
                .unwrap_or(value)
        }
        (Some(_), None) => value,
        (None, _) => {
            db::remember_computed(tx, name, &field.id, &p.key, &value, db::SOURCE_MODEL, now)?;
            // The cache may hold a person's answer now (it wins).
            cached(tx, &def, field, &p.key, max_chars)?.unwrap_or(value)
        }
    };
    let mut seen = HashSet::new();
    for id in &p.row_ids {
        if !seen.insert(id.clone()) {
            continue;
        }
        let Some(mut r) = db::row(tx, name, id)? else {
            continue;
        };
        // Changed meanwhile: set by hand, or other inputs.
        if r.deleted_at.is_some()
            || r.values.contains_key(&field.id)
            || inputs(&def, from, &r.values).map(|(_, k)| k).as_deref() != Some(p.key.as_str())
        {
            continue;
        }
        let before = r.values.clone();
        r.values.insert(field.id.clone(), value.clone());
        r.updated_at = now;
        db::save_row(tx, name, &r)?;
        db::note_writes(tx, name, Some(&before), &r, Some(db::WRITER_MODEL), now)?;
        n += 1;
    }
    Ok(n)
}

/// Ask again about the inputs whose answer failed and whose next try is
/// due at `now` (on the pod's start and hourly after). A row answered
/// meanwhile (by hand, a new rule or the cache) is set or skipped, and an
/// input no row waits on any more is forgotten; the rest go to [`spawn`],
/// which counts another attempt for each that fails again.
pub async fn retry_failed(pod: &Pod, now: i64) {
    let Some(adapter) = pod.adapter::<CollectionsAdapter>() else {
        return;
    };
    if adapter.model.is_none() {
        return;
    }
    let caps = adapter.caps();
    let found = pod
        .blocking(move |s| {
            s.transaction(|tx| {
                let mut jobs: BTreeMap<String, Vec<Job>> = BTreeMap::new();
                let mut defs: HashMap<String, Option<Definition>> = HashMap::new();
                let mut lookups: HashMap<String, Lookups> = HashMap::new();
                for f in db::due_compute_failures(tx, now)? {
                    if !defs.contains_key(&f.collection) {
                        let d = db::latest_def(tx, &f.collection)?.map(|(_, d)| d);
                        defs.insert(f.collection.clone(), d);
                    }
                    let def = defs[&f.collection].as_ref();
                    let Some((def, field)) = def.and_then(|d| {
                        d.by_id(&f.field_id)
                            .filter(|x| x.live() && x.model_step().is_some())
                            .map(|x| (d, x))
                    }) else {
                        db::clear_compute_failure(tx, &f.collection, &f.field_id, &f.key)?;
                        continue;
                    };
                    let from = field
                        .model_step()
                        .map(|(f, _)| f.to_vec())
                        .unwrap_or_default();
                    let lk = lookups.entry(f.collection.clone()).or_default();
                    let mut waiting = false;
                    for id in &f.row_ids {
                        let Some(mut r) = db::row(tx, &f.collection, id)? else {
                            continue;
                        };
                        if r.deleted_at.is_some()
                            || r.values.contains_key(&field.id)
                            || inputs(def, &from, &r.values).map(|(_, k)| k).as_deref()
                                != Some(f.key.as_str())
                        {
                            continue;
                        }
                        let before = r.values.clone();
                        match recompute(tx, def, field, &mut r, lk, caps.text_chars)? {
                            Some(job) => {
                                waiting = true;
                                jobs.entry(f.collection.clone()).or_default().push(job);
                            }
                            None if r.values.contains_key(&field.id) => {
                                r.updated_at = now;
                                db::save_row(tx, &f.collection, &r)?;
                                // A retried model answer (decision `agents-cap-v3`).
                                db::note_writes(
                                    tx,
                                    &f.collection,
                                    Some(&before),
                                    &r,
                                    Some(db::WRITER_MODEL),
                                    now,
                                )?;
                            }
                            None => {}
                        }
                    }
                    if !waiting {
                        db::clear_compute_failure(tx, &f.collection, &f.field_id, &f.key)?;
                    }
                }
                let followed = crate::follow::settle(tx, now, caps)?;
                Ok((jobs, followed))
            })
        })
        .await;
    match found {
        Ok((jobs, followed)) => {
            if followed.rows.is_empty() {
                followed.finish(pod);
            } else {
                followed.publish(pod, None);
            }
            for (c, j) in jobs {
                spawn(pod, &c, j);
            }
        }
        Err(e) => tracing::warn!(?e, "retrying computed values failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prompt_names_the_inputs_and_the_answer_type() {
        let inputs = vec![("name".to_owned(), "Oat milk".to_owned())];
        let options = vec!["Produce".to_owned(), "Dairy".to_owned()];
        let pod: Pod = std::sync::Arc::new(pod_core::AppState::in_memory(Vec::new()));
        let q = Question {
            pod: &pod,
            prompt: "Which grocery store section is this item in?",
            inputs: &inputs,
            kind: Kind::Choice,
            options: &options,
        };
        let p = prompt_text(&q);
        assert!(p.starts_with("Which grocery store section"), "{p}");
        assert!(
            p.contains("name: Oat milk") && p.contains("Produce\nDairy"),
            "{p}"
        );
        let text = Question {
            kind: Kind::Text,
            ..q.clone()
        };
        assert!(prompt_text(&text).contains("the text only"));
    }

    #[test]
    fn a_batch_prompt_numbers_its_items_and_its_answer_is_read_back() {
        let names = vec![("name".to_owned(), String::new())];
        let options = vec!["Produce".to_owned(), "Dairy".to_owned()];
        let pod: Pod = std::sync::Arc::new(pod_core::AppState::in_memory(Vec::new()));
        let items = vec![vec!["Oat \"milk\"".to_owned()], vec!["Apples".to_owned()]];
        let b = Batch {
            q: Question {
                pod: &pod,
                prompt: "Which section?",
                inputs: &names,
                kind: Kind::Choice,
                options: &options,
            },
            items: &items,
        };
        let p = batch_prompt_text(&b);
        assert!(p.starts_with("Which section?"), "{p}");
        assert!(p.contains("1. {\"name\":\"Oat \\\"milk\\\"\"}"), "{p}");
        assert!(
            p.contains("2. {\"name\":\"Apples\"}") && p.contains("Produce\nDairy"),
            "{p}"
        );

        let a =
            r#"{"answers": [{"item": 2, "answer": "Produce"}, {"item": 1, "answer": "Dairy"}]}"#;
        assert_eq!(
            parse_batch(a, 2),
            vec![Some("Dairy".to_owned()), Some("Produce".to_owned())]
        );
        // A map in a code fence; missing, repeated, out of range and empty
        // items are unanswered.
        let a = "```json\n{\"1\": \"Dairy\", \"3\": \"Produce\", \"4\": \"\"}\n```";
        assert_eq!(
            parse_batch(a, 4),
            vec![
                Some("Dairy".to_owned()),
                None,
                Some("Produce".to_owned()),
                None
            ]
        );
        let a = r#"{"answers": [{"item": 1, "answer": "Dairy"}, {"item": 1, "answer": "Produce"}, {"item": 9, "answer": "x"}]}"#;
        assert_eq!(parse_batch(a, 2), vec![None, None]);
        assert_eq!(parse_batch("no idea", 2), vec![None, None]);
    }

    #[test]
    fn answers_are_coerced_to_the_field_type() {
        let choice = model::parse_field(
            &json!({"name": "s", "type": "choice", "options": ["Produce", "Dairy"]}),
            "f1".into(),
            99,
        )
        .unwrap();
        assert_eq!(
            coerce_answer(&choice, " \"dairy.\" ", 99),
            Some(json!("Dairy"))
        );
        assert_eq!(coerce_answer(&choice, "Hardware", 99), None);
        let text =
            model::parse_field(&json!({"name": "t", "type": "text"}), "f2".into(), 99).unwrap();
        assert_eq!(
            coerce_answer(&text, "  Two cups, sifted.\n", 99),
            Some(json!("Two cups, sifted."))
        );
        let n =
            model::parse_field(&json!({"name": "n", "type": "number"}), "f3".into(), 99).unwrap();
        assert_eq!(coerce_answer(&n, "3.", 99), Some(json!(3)));
    }
}
