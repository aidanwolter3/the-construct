//! `lookup` computes (decision `collection-lookups`): a field's value from
//! the rows of another collection, kept as editable rules (`section_rules`:
//! `pattern` → `section`). The input (the row's `from` field) is matched
//! against each rule's key, and the best match's value is the answer:
//!
//! - `exact`: the whole input, ignoring case and spacing;
//! - `contains`: the key's words appear in the input as whole words, in
//!   order ("milk" matches "Oat milk", not "Buttermilk");
//! - `regex`: the key is a regular expression found in the input (lowercase,
//!   spaces collapsed; case-insensitive). The `regex` crate matches in
//!   linear time; a pattern is at most [`MAX_PATTERN_CHARS`] and compiles
//!   within [`REGEX_SIZE_LIMIT`], and the patterns of a collection's lookups
//!   together within [`MAX_REGEX_BYTES`], the oldest first. An invalid one,
//!   or one past that, is skipped (and reported by `describe_collection`).
//!
//! When several rules match, the longest key wins ("coconut milk" over
//! "milk"), then the oldest rule (by `created_at`; deleted rows never
//! match). The `value` may be the row's system `id` ([`model::ROW_ID`]):
//! the answer is then the matched row's id, as text. With `learn`, a later kind's answer (the
//! model's) and a hand edit of the field become rules (see [`learn`]).

use regex_automata::{meta, nfa::thompson::WhichCaptures, util::syntax};
use rusqlite::Connection;
use serde_json::{Map, Value, json};

use crate::Caps;
use crate::db::{self, Row};
use crate::model::{self, Compute, Definition, Match};

/// Longest `regex` key.
pub const MAX_PATTERN_CHARS: usize = 200;
/// What one compiled `regex` key may take (bytes), so no pattern is costly.
pub const REGEX_SIZE_LIMIT: usize = 64 * 1024;
/// What the compiled `regex` keys of one collection's lookups may take
/// together (bytes), shared evenly by its regex lookups
/// ([`regex_budget`]). Any pod may hold thousands of rules, a few
/// characters can compile to a hundred kilobytes, and all of a lookup's are
/// held while a write is computed.
pub const MAX_REGEX_BYTES: usize = 16 << 20;
/// Most skipped rules [`report`] lists of a lookup (it counts them all).
const MAX_REPORTED: usize = 50;

/// One compiled `regex` key.
#[derive(Debug, Clone)]
enum Pattern {
    /// `^text$` as [`learned_key`] writes it: the normalized input itself,
    /// so nothing to compile.
    Text(String),
    Regex(meta::Regex),
}

impl Pattern {
    fn is_match(&self, norm: &str) -> bool {
        match self {
            Pattern::Text(t) => t == norm,
            Pattern::Regex(re) => re.is_match(norm),
        }
    }

    /// About the memory it takes: what it compiled to, and as much again
    /// for what matching it keeps.
    fn bytes(&self) -> usize {
        match self {
            Pattern::Text(t) => t.len(),
            Pattern::Regex(re) => 2 * re.memory_usage(),
        }
    }
}

/// What the compiled `regex` keys of one lookup of `def` may take
/// ([`MAX_REGEX_BYTES`]).
pub fn regex_budget(def: &Definition) -> usize {
    let lookups = def
        .live_fields()
        .flat_map(|f| &f.compute)
        .filter(|c| {
            matches!(
                c,
                Compute::Lookup {
                    mode: Match::Regex,
                    ..
                }
            )
        })
        .count();
    MAX_REGEX_BYTES / lookups.max(1)
}

/// One rule: a row of the lookup's collection.
#[derive(Debug, Clone)]
struct Rule {
    /// The row it is.
    row_id: String,
    /// The key as normalized text ([`model::cache_key`]).
    norm: String,
    words: Vec<String>,
    regex: Option<Pattern>,
    value: Value,
}

/// A rule whose key can't be used (a `regex` that doesn't compile, or is
/// past what a lookup's may take).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invalid {
    pub row_id: String,
    pub key: String,
    pub error: String,
}

/// The rules of one lookup, ready to match.
#[derive(Debug, Clone, Default)]
pub struct Rules {
    mode: Match,
    rules: Vec<Rule>,
    pub invalid: Vec<Invalid>,
}

/// The words of `s`: its runs of letters and digits, lowercase.
fn words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// A value as a key or an input text (`None`: empty).
pub fn text_of(v: &Value) -> Option<String> {
    let s = match v {
        Value::Null => return None,
        Value::String(s) => s.trim().to_owned(),
        other => other.to_string(),
    };
    (!s.is_empty()).then_some(s)
}

/// The key a count matches a row by: its key field's text, and for a
/// datetime field the day it falls on (`YYYY-MM-DD`, its stored wall clock),
/// so a date counts the rows that start on it (decision `range-filler`).
pub fn count_key(kind: crate::model::Kind, v: &Value) -> Option<String> {
    let s = text_of(v)?;
    if kind == crate::model::Kind::Datetime
        && let Some(day) = s.get(..10).filter(|d| {
            d.bytes().enumerate().all(|(i, b)| {
                if i == 4 || i == 7 {
                    b == b'-'
                } else {
                    b.is_ascii_digit()
                }
            })
        })
    {
        return Some(day.to_owned());
    }
    Some(s)
}

/// A regex key compiled with the limits.
fn compile(key: &str) -> Result<Pattern, String> {
    if key.chars().count() > MAX_PATTERN_CHARS {
        return Err(format!(
            "a pattern is at most {MAX_PATTERN_CHARS} characters"
        ));
    }
    if let Some(text) = learned_text(key) {
        return Ok(Pattern::Text(text));
    }
    // Only whether it matches is asked: without groups, and without the
    // engine for them, whose own limit is a megabyte.
    meta::Builder::new()
        .configure(
            meta::Config::new()
                .nfa_size_limit(Some(REGEX_SIZE_LIMIT))
                .hybrid_cache_capacity(REGEX_SIZE_LIMIT)
                .onepass(false)
                .which_captures(WhichCaptures::Implicit),
        )
        .syntax(syntax::Config::new().case_insensitive(true))
        .build(key)
        .map(Pattern::Regex)
        .map_err(|e| match (e.syntax_error(), e.size_limit()) {
            (Some(s), _) => s.to_string(),
            (None, Some(n)) => format!("compiled, it is larger than {n} bytes"),
            (None, None) => e.to_string(),
        })
}

/// [`compile`], taking what it costs from `left`; once that is spent nothing
/// more is compiled. A pattern that fails costs what it may have compiled.
fn compile_within(key: &str, left: &mut usize) -> Result<Pattern, String> {
    let full = || {
        "this lookup's patterns take too much memory together: use fewer or simpler ones, or match contains".to_owned()
    };
    if let Some(text) = learned_text(key) {
        return Ok(Pattern::Text(text));
    }
    if *left == 0 {
        return Err(full());
    }
    let compiled = compile(key);
    let cost = compiled.as_ref().map_or(REGEX_SIZE_LIMIT, Pattern::bytes);
    let fits = cost <= *left;
    *left = if fits { *left - cost } else { 0 };
    match compiled {
        Ok(_) if !fits => Err(full()),
        c => c,
    }
}

/// The input a [`learned_key`] of a `regex` lookup matches, when `key` is
/// one.
fn learned_text(key: &str) -> Option<String> {
    let inner = key.strip_prefix('^')?.strip_suffix('$')?;
    let mut text = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        text.push(if c == '\\' { chars.next()? } else { c });
    }
    (!text.is_empty() && learned_key(Match::Regex, &text) == key).then_some(text)
}

impl Rules {
    /// The rules of lookup `compute` (empty for another kind, or when its
    /// collection or fields are gone). Its `regex` keys take at most
    /// `budget` bytes ([`regex_budget`] of the definition it is in); the
    /// rest, the newest rules, are [`Rules::invalid`].
    pub fn load(conn: &Connection, compute: &Compute, budget: usize) -> rusqlite::Result<Rules> {
        let Compute::Lookup {
            collection,
            key,
            value,
            mode,
            ..
        } = compute
        else {
            return Ok(Rules::default());
        };
        let mut out = Rules {
            mode: *mode,
            ..Rules::default()
        };
        let Some((_, other)) = db::latest_def(conn, collection)? else {
            return Ok(out);
        };
        // `None`: the key is the row's id (a lookup through a ref field).
        let kf = if key == model::ROW_ID {
            None
        } else {
            match other.by_id(key).filter(|f| f.live()) {
                Some(f) => Some(f),
                None => return Ok(out),
            }
        };
        // `None`: the value is the matched row's id (`model::ROW_ID`).
        let vf = if value == model::ROW_ID {
            None
        } else {
            match other.by_id(value).filter(|f| f.live()) {
                Some(f) => Some(f),
                None => return Ok(out),
            }
        };
        let mut left = budget;
        for r in db::all_rows(conn, collection, false)? {
            let k = match kf {
                Some(kf) => r.values.get(&kf.id).and_then(text_of),
                None => Some(r.id.clone()),
            };
            let Some(k) = k else {
                continue;
            };
            let v = match vf {
                Some(vf) => r
                    .values
                    .get(&vf.id)
                    .cloned()
                    .unwrap_or_else(|| vf.empty_value()),
                None => json!(r.id),
            };
            if text_of(&v).is_none() {
                continue;
            }
            let regex = if *mode == Match::Regex {
                match compile_within(&k, &mut left) {
                    Ok(re) => Some(re),
                    Err(error) => {
                        out.invalid.push(Invalid {
                            row_id: r.id.clone(),
                            key: k,
                            error,
                        });
                        continue;
                    }
                }
            } else {
                None
            };
            out.rules.push(Rule {
                row_id: r.id.clone(),
                norm: model::cache_key(&k),
                words: words(&k),
                regex,
                value: v,
            });
        }
        Ok(out)
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// The value of the best rule matching `input`: the longest key, then
    /// the oldest rule.
    pub fn find(&self, input: &str) -> Option<&Value> {
        self.best(input).map(|r| &r.value)
    }

    /// The row of the best rule matching `input` ([`Rules::find`]).
    pub fn find_row(&self, input: &str) -> Option<&str> {
        self.best(input).map(|r| r.row_id.as_str())
    }

    fn best(&self, input: &str) -> Option<&Rule> {
        let norm = model::cache_key(input);
        if norm.is_empty() {
            return None;
        }
        let input_words = words(input);
        let mut best: Option<&Rule> = None;
        for r in &self.rules {
            let hit = match self.mode {
                Match::Exact => r.norm == norm,
                Match::Contains => {
                    !r.words.is_empty()
                        && input_words
                            .windows(r.words.len())
                            .any(|w| w == r.words.as_slice())
                }
                Match::Regex => r.regex.as_ref().is_some_and(|re| re.is_match(&norm)),
            };
            if hit && best.is_none_or(|b| r.norm.chars().count() > b.norm.chars().count()) {
                best = Some(r);
            }
        }
        best
    }
}

/// The keys of changed rules, ready to match inputs; `None` when as `regex`
/// keys they take more than `budget` bytes ([`regex_budget`]).
pub fn matchers(mode: Match, keys: &[String], budget: usize) -> Option<Vec<KeyMatcher>> {
    let mut left = budget;
    let mut out = Vec::with_capacity(keys.len());
    for k in keys {
        let regex = if mode == Match::Regex {
            let p = compile_within(k, &mut left);
            if left == 0 {
                return None;
            }
            p.ok()
        } else {
            None
        };
        out.push(KeyMatcher::with(mode, k, regex));
    }
    Some(out)
}

/// One rule key ready to match inputs under a mode, as [`Rules::find`]
/// matches (an invalid `regex` key matches nothing).
#[derive(Debug, Clone)]
pub struct KeyMatcher {
    mode: Match,
    norm: String,
    words: Vec<String>,
    regex: Option<Pattern>,
}

impl KeyMatcher {
    pub fn new(mode: Match, key: &str) -> Self {
        let regex = (mode == Match::Regex).then(|| compile(key).ok()).flatten();
        Self::with(mode, key, regex)
    }

    fn with(mode: Match, key: &str, regex: Option<Pattern>) -> Self {
        Self {
            mode,
            norm: model::cache_key(key),
            words: words(key),
            regex,
        }
    }

    /// Whether the key matches `input`.
    pub fn matches(&self, input: &str) -> bool {
        let norm = model::cache_key(input);
        if norm.is_empty() {
            return false;
        }
        match self.mode {
            Match::Exact => self.norm == norm,
            Match::Contains => {
                !self.words.is_empty()
                    && words(input)
                        .windows(self.words.len())
                        .any(|w| w == self.words.as_slice())
            }
            Match::Regex => self.regex.as_ref().is_some_and(|re| re.is_match(&norm)),
        }
    }
}

/// Whether a rule with key `key` matches `input` under `mode`.
pub fn key_matches(mode: Match, key: &str, input: &str) -> bool {
    KeyMatcher::new(mode, key).matches(input)
}

/// The key a learned rule gets for `input`: the normalized input; for a
/// `regex` lookup, that text escaped and anchored (`^oat milk$`), so it
/// matches only that input, as an `exact` rule would.
pub fn learned_key(mode: Match, input: &str) -> String {
    let norm = model::cache_key(input);
    match mode {
        Match::Regex => format!("^{}$", regex::escape(&norm)),
        Match::Exact | Match::Contains => norm,
    }
}

/// Who wrote what [`learn`] puts in a rule: its key (the input) and its
/// value (the answer). `None`: a person.
#[derive(Debug, Clone, Copy, Default)]
pub struct Learned<'a> {
    pub key: Option<&'a str>,
    pub value: Option<&'a str>,
}

/// Teach lookup `compute` that `input` answers `value` (a value of the
/// computed field), inside the write: a rule (key: [`learned_key`], value)
/// is added to its collection, unless its rules already answer that. A rule
/// with that key already there is changed only when `overwrite` (a hand
/// edit; a model never replaces a rule). Within the caps, else nothing is
/// learned. Answers whether a rule was added or changed. `budget`:
/// [`regex_budget`] of the field's definition. `writers`: who the
/// key and the value count as in the rule (a person: `None`), recorded as
/// for any write ([`db::note_writes`]), so what Claude or a page wrote
/// doesn't become the owner's by being learned.
#[allow(clippy::too_many_arguments)]
pub fn learn(
    conn: &Connection,
    compute: &Compute,
    input: &str,
    value: &Value,
    writers: Learned<'_>,
    budget: usize,
    overwrite: bool,
    now: i64,
    caps: Caps,
) -> rusqlite::Result<bool> {
    let Compute::Lookup {
        collection,
        key,
        value: value_id,
        mode,
        ..
    } = compute
    else {
        return Ok(false);
    };
    let Some((_, other)) = db::latest_def(conn, collection)? else {
        return Ok(false);
    };
    let (Some(kf), Some(vf)) = (
        other.by_id(key).filter(|f| f.live()).cloned(),
        other.by_id(value_id).filter(|f| f.live()).cloned(),
    ) else {
        return Ok(false);
    };
    let Some(v) = model::coerce(&vf, value, caps.text_chars).ok().flatten() else {
        return Ok(false);
    };
    let k = learned_key(*mode, input);
    if k.is_empty() || k.chars().count() > caps.text_chars {
        return Ok(false);
    }
    let same_key = |r: &Row| {
        r.values
            .get(&kf.id)
            .and_then(text_of)
            .is_some_and(|t| model::cache_key(&t) == model::cache_key(&k))
    };
    let rows = db::all_rows(conn, collection, false)?;
    if let Some(mut r) = rows.into_iter().find(same_key) {
        if !overwrite || r.values.get(&vf.id) == Some(&v) {
            return Ok(false);
        }
        let before = r.values.clone();
        r.values.insert(vf.id.clone(), v);
        r.updated_at = now;
        db::save_row(conn, collection, &r)?;
        db::note_writes(conn, collection, Some(&before), &r, writers.value, now)?;
        return Ok(true);
    }
    if Rules::load(conn, compute, budget)?.find(input) == Some(&v) {
        return Ok(false);
    }
    let mut values = Map::new();
    values.insert(kf.id.clone(), json!(k));
    values.insert(vf.id.clone(), v);
    let bytes = Value::Object(values.clone()).to_string().len() as i64;
    if crate::check_usage(conn, caps, 1, bytes)?.is_err() {
        tracing::info!(collection, "a lookup rule was not learned: the pod is full");
        return Ok(false);
    }
    let row = Row {
        id: db::new_id("r"),
        client_id: None,
        values,
        created_at: now,
        updated_at: now,
        deleted_at: None,
        filler: None,
    };
    db::insert_row(conn, collection, &row)?;
    for (field, writer) in [(&kf.id, writers.key), (&vf.id, writers.value)] {
        if let Some(w) = writer {
            db::note_field_writer(conn, collection, &row.id, field, w, now)?;
        }
    }
    Ok(true)
}

/// For `describe_collection`: each lookup of `def` with its collection, its
/// number of usable rules, how many it skips and the first of those (`{id,
/// key, error}`).
pub fn report(conn: &Connection, def: &Definition) -> rusqlite::Result<Vec<Value>> {
    let mut out = Vec::new();
    let budget = regex_budget(def);
    for f in def.live_fields() {
        for c in &f.compute {
            let Compute::Lookup { collection, .. } = c else {
                continue;
            };
            let rules = Rules::load(conn, c, budget)?;
            let invalid: Vec<Value> = rules
                .invalid
                .iter()
                .take(MAX_REPORTED)
                .map(|i| json!({ "id": i.row_id, "key": i.key, "error": i.error }))
                .collect();
            out.push(json!({ "field": f.name, "collection": collection,
                "rules": rules.len(),
                "invalid": rules.invalid.len(), "invalid_rules": invalid }));
        }
    }
    Ok(out)
}

/// How many lookups [`drawn_writer`] follows into other collections.
const MAX_HOPS: usize = 3;

/// Who last wrote field `id` of `row` (of `def`, its records `writers`)
/// beyond the writers `kept` accepts, for withholding what a drawing shows
/// (`others_fields`): [`db::writer_beyond`], except that a field computed by
/// one lookup is the writer of what it copied, found through the row it
/// matched: the first other writer of this row's input, the matched row's
/// key or its value (itself resolved the same way, up to [`MAX_HOPS`]
/// collections away). A lookup that matches no row copies nothing. So a
/// lookup of the owner's own rows, or of a `range` filler's
/// ([`db::pod_made`]), stays plain, while one of a filler's or a model's
/// text is still theirs (issue #289).
pub fn drawn_writer(
    conn: &Connection,
    def: &Definition,
    row: &Map<String, Value>,
    writers: &std::collections::BTreeMap<String, String>,
    id: &str,
    kept: &dyn Fn(&str) -> bool,
) -> rusqlite::Result<Option<String>> {
    resolve(conn, def, row, writers, id, kept, 0, &mut Vec::new())
}

#[allow(clippy::too_many_arguments)]
fn resolve(
    conn: &Connection,
    def: &Definition,
    row: &Map<String, Value>,
    writers: &std::collections::BTreeMap<String, String>,
    id: &str,
    kept: &dyn Fn(&str) -> bool,
    hops: usize,
    seen: &mut Vec<String>,
) -> rusqlite::Result<Option<String>> {
    let lookup = def.by_id(id).and_then(|f| match f.compute.as_slice() {
        [c @ Compute::Lookup { .. }] => Some(c),
        _ => None,
    });
    let (
        Some(
            c @ Compute::Lookup {
                from,
                collection,
                key,
                value,
                ..
            },
        ),
        true,
    ) = (lookup, hops < MAX_HOPS)
    else {
        return Ok(db::writer_beyond(def, row, writers, id, kept));
    };
    // A record other than the lookup's own (a model's or Claude's hand
    // edit of the field) is that writer's.
    if let Some(w) = writers
        .get(id)
        .filter(|w| *w != db::WRITER_DERIVED && !kept(w) && !db::pod_made(def, w, id))
    {
        return Ok(Some(w.clone()));
    }
    let mark = format!("{}#{id}", def.name);
    if seen.contains(&mark) {
        return Ok(Some(db::WRITER_DERIVED.to_owned()).filter(|w| !kept(w)));
    }
    seen.push(mark);
    if let Some(w) = resolve(conn, def, row, writers, from, kept, hops, seen)? {
        return Ok(Some(w));
    }
    let input = row
        .get(from.as_str())
        .cloned()
        .or_else(|| def.by_id(from).map(|f| f.empty_value()))
        .and_then(|v| text_of(&v));
    let Some(input) = input else {
        return Ok(None);
    };
    let rules = Rules::load(conn, c, regex_budget(def))?;
    let Some(matched) = rules.find_row(&input) else {
        return Ok(None);
    };
    let Some((_, other)) = db::latest_def(conn, collection)? else {
        return Ok(None);
    };
    let Some(other_row) = db::row(conn, collection, matched)? else {
        return Ok(None);
    };
    let other_writers = db::row_writers(conn, collection, matched)?;
    for f in [key, value] {
        if f == model::ROW_ID {
            continue;
        }
        if let Some(w) = resolve(
            conn,
            &other,
            &other_row.values,
            &other_writers,
            f,
            kept,
            hops + 1,
            seen,
        )? {
            return Ok(Some(w));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(mode: Match, pairs: &[(&str, &str)]) -> Rules {
        let mut out = Rules {
            mode,
            ..Rules::default()
        };
        for (k, v) in pairs {
            let regex = (mode == Match::Regex).then(|| compile(k).unwrap());
            out.rules.push(Rule {
                norm: model::cache_key(k),
                words: words(k),
                regex,
                value: json!(v),
                row_id: String::new(),
            });
        }
        out
    }

    #[test]
    fn contains_matches_whole_words_and_the_longest_key_wins() {
        let r = rules(
            Match::Contains,
            &[
                ("milk", "Dairy"),
                ("coconut milk", "Pantry"),
                ("cucumber", "Produce"),
            ],
        );
        assert_eq!(r.find("Oat Milk"), Some(&json!("Dairy")));
        assert_eq!(r.find("  coconut   MILK (can)"), Some(&json!("Pantry")));
        assert_eq!(r.find("English cucumber"), Some(&json!("Produce")));
        assert_eq!(r.find("Buttermilk"), None, "whole words only");
        assert_eq!(r.find("cucumbers"), None);
        assert_eq!(r.find(""), None);
    }

    #[test]
    fn exact_ignores_case_and_spacing() {
        let r = rules(Match::Exact, &[("oat milk", "Dairy")]);
        assert_eq!(r.find(" Oat  MILK "), Some(&json!("Dairy")));
        assert_eq!(r.find("oat milk 2%"), None);
    }

    #[test]
    fn regex_matches_case_insensitively_and_bad_patterns_are_refused() {
        let r = rules(
            Match::Regex,
            &[
                ("cucumbers?", "Produce"),
                ("^(english )?cucumbers?$", "Deli"),
            ],
        );
        assert_eq!(r.find("English Cucumber"), Some(&json!("Deli")));
        assert_eq!(r.find("pickled cucumbers"), Some(&json!("Produce")));
        assert!(compile("(unclosed").is_err());
        assert!(compile(&"a".repeat(MAX_PATTERN_CHARS + 1)).is_err());
        // Big repetitions exceed the size limit instead of costing time.
        assert!(compile("(\\w{100}){100}").is_err());
    }

    #[test]
    fn key_matches_agrees_with_find() {
        assert!(key_matches(Match::Contains, "milk", "Oat Milk"));
        assert!(!key_matches(Match::Contains, "milk", "Buttermilk"));
        assert!(key_matches(Match::Exact, "oat milk", " OAT  milk "));
        assert!(!key_matches(Match::Exact, "oat milk", "oat milk 2%"));
        assert!(key_matches(Match::Regex, "^cucumbers?$", "Cucumbers"));
        assert!(!key_matches(Match::Regex, "(unclosed", "(unclosed"));
        assert!(!key_matches(Match::Exact, "", ""));
    }

    #[test]
    fn learned_keys_match_only_their_input() {
        assert_eq!(learned_key(Match::Exact, " Oat  Milk "), "oat milk");
        assert_eq!(learned_key(Match::Regex, "Milk (2%)"), "^milk \\(2%\\)$");
        let re = compile(&learned_key(Match::Regex, "Milk (2%)")).unwrap();
        assert!(re.is_match("milk (2%)") && !re.is_match("oat milk (2%)"));
        // Nothing is compiled for one; any other pattern is a regex.
        assert!(matches!(re, Pattern::Text(_)));
        for key in [
            "^milk.$", "^a|b$", "^milk", "^Milk$", "^\\d$", "^$", "^milk\\$",
        ] {
            assert_eq!(learned_text(key), None, "{key}");
        }
    }

    /// A few characters can compile to a hundred kilobytes, and a pod may
    /// hold thousands of rules: together they are held to a size.
    #[test]
    fn regex_keys_together_are_held_to_a_size() {
        let held = |keys: &[String]| {
            let mut left = MAX_REGEX_BYTES;
            let kept: Vec<Pattern> = keys
                .iter()
                .filter_map(|k| compile_within(k, &mut left).ok())
                .collect();
            (kept.iter().map(Pattern::bytes).sum::<usize>(), kept.len())
        };
        let keys: Vec<String> = (0..5_000).map(|i| format!("(\\w){i}")).collect();
        let (bytes, n) = held(&keys);
        assert!(
            bytes <= MAX_REGEX_BYTES && n > 50 && n < 500,
            "{n}, {bytes}"
        );
        assert!(matchers(Match::Regex, &keys, MAX_REGEX_BYTES).is_none());
        assert!(matchers(Match::Contains, &keys, 0).is_some());
        // Learned rules are no patterns to compile: any number fits.
        let learned: Vec<String> = (0..5_000)
            .map(|i| learned_key(Match::Regex, &format!("item {i} (2%)")))
            .collect();
        assert_eq!(held(&learned).1, 5_000);
        // A pattern that fails costs too: compiling is what takes time.
        let mut left = MAX_REGEX_BYTES;
        compile_within("\\w{100}", &mut left).unwrap_err();
        assert_eq!(left, MAX_REGEX_BYTES - REGEX_SIZE_LIMIT);
    }
}
