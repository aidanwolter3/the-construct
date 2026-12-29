//! The Collections tables (`collections_*`) and what reads and writes them.
//!
//! - `collections_defs`: every version of every definition (the latest
//!   is the live one); a collection exists once it has a version.
//! - `collections_rows`: rows, values as JSON keyed by field id, soft
//!   deleted (`deleted_at`), and the client's create id for idempotent
//!   retries from the outbox.
//! - `collections_aside`: values a type change couldn't convert, kept so
//!   nothing is lost (and put back when a later change can read them).
//! - `collections_edits` / `collections_edit_rows`: Claude's row edits and
//!   action calls, each row's state before and after (and its collection
//!   when it isn't the edit's), so an edit undoes as one step; an action
//!   call's `client_id` answers a retry with the same edit.
//! - `collections_computed`: answers for `model`-computed fields (decision
//!   `collection-computed-fields`) as JSON, by collection, field id and the
//!   normalized source values, so each input is asked about once; a
//!   person's edit of the field replaces the answer.
//! - `collections_fills`: each filler's fill state (decision
//!   `collection-fillers`): validators and body hash of the last fetch,
//!   health, the next scheduled fill and an agent's fills today. Rows a
//!   filler wrote carry its id (`collections_rows.filler`).
//! - `collections_alerts_sent`: which row an alert already notified about.
//! - `collections_secrets`: values fetch recipes send in headers
//!   (`{secret:<name>}`), sealed with the server key; never shown back,
//!   and sent only to the `host` each was stored for (none: rows from
//!   before hosts, sent nowhere until set again).
//! - `collections_reminders_sent`: which row a reminder (decision
//!   `collection-reminders`) already notified about, for which date, so
//!   each fires once even after the core's notification retention.
//! - `collections_compute_failures`: inputs of `model`-computed fields
//!   whose answer failed (an error, or an answer that doesn't fit), the
//!   rows waiting on each, how often it was tried and when to try again
//!   (issue #230), so no row keeps its default for good.
//! - `collections_staged`: the edits of an `edit_rows` preview under its
//!   confirm token, for [`STAGED_SECS`], so the confirming call can name
//!   the token alone.
//! - `collections_deleted`: deleted collections (decision
//!   `collections`, issue #107). Their definitions, rows and fill state
//!   stay, hidden from everything that reads live definitions, until
//!   restored or purged after [`crate::KEEP_SECS`].

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashSet};

use pod_core::store::Step;
use protocol::{DataBundle, EntityRecord};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Map, Value, json};

use crate::model::{self, Definition, Field, Kind};

/// The adapter's migrations, by name (decision `named-migrations`): add
/// steps at the end; never rename, edit or remove one that shipped.
pub static MIGRATIONS: &[Step] = &[
    // 1: the schema.
    Step::sql("schema", SCHEMA),
    // 2: computed field answers (decision `collection-computed-fields`).
    Step::sql("computed_fields", COMPUTED),
    // 3: reminders already sent (decision `collection-reminders`).
    Step::sql("reminders", REMINDERS),
    // 4: fill state and secrets (decision `collection-fillers`).
    Step::sql("fills", FILLS),
    // 5: the host each secret may be sent to (security audit: a secret went
    // to any URL a recipe named).
    Step::sql("secret_hosts", SECRET_HOSTS),
    // 6: items a fill left out as past (`upcoming`), so a page listing only
    // past events doesn't read as a broken recipe (issue #131).
    Step::sql("fill_past", FILL_PAST),
    // 7: deleted collections, restorable for 30 days (issue #107).
    Step::sql("deleted_collections", DELETED),
    // 8: edits spanning collections (an action's parent and child rows) and
    // the client id of an action call, so a retried call is applied once
    // (decision `collection-primitives`).
    Step::sql("action_edits", ACTION_EDITS),
    // 9: what each row of a per-row filler was last filled from (decision
    // `web-and-agent-modules`: `refresh: once`, unchanged pages skip the
    // model), and the old on/off settings as jack locks (decision `jacks`):
    // `collections.model = 0` locks the `model` jack, `collections.fill =
    // 0` the `web` jack.
    Step::sql("row_fills_and_jack_locks", ROW_FILLS_AND_JACK_LOCKS),
    // 10: the edits of an edit_rows preview, kept under its confirm token
    // so the confirming call needn't send them again.
    Step::sql("staged_edits", STAGED),
    // 11: model answers that failed, retried with backoff (issue #230).
    Step::sql("compute_failures", COMPUTE_FAILURES),
    // 12: who last wrote each field a filler or a model wrote (issue #243,
    // decision `agents-cap-v3`): a person's write of the field clears it.
    Step::sql("field_writers", FIELD_WRITERS),
    // 13: the notifications stored before their writer was recorded
    // (security audit: a stranger's comment counted as the owner's text).
    Step::sql("notification_writers", NOTIFICATION_WRITERS),
];

const COMPUTE_FAILURES: &str = "
CREATE TABLE collections_compute_failures (
    collection  TEXT NOT NULL,
    field_id    TEXT NOT NULL,
    key         TEXT NOT NULL,
    row_ids     TEXT NOT NULL,
    attempts    INTEGER NOT NULL,
    next_at     INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    PRIMARY KEY (collection, field_id, key)
) WITHOUT ROWID;
";

const FIELD_WRITERS: &str = "
CREATE TABLE collections_field_writers (
    collection TEXT NOT NULL,
    row_id     TEXT NOT NULL,
    field_id   TEXT NOT NULL,
    writer     TEXT NOT NULL,
    at         INTEGER NOT NULL,
    PRIMARY KEY (collection, row_id, field_id)
) WITHOUT ROWID;
";

/// The fields of `inbox::OTHERS_FIELDS`, by the ids `notifications` gives
/// them (a system collection's fields are never renamed or removed).
const NOTIFICATION_WRITERS: &str = "
INSERT OR IGNORE INTO collections_field_writers (collection, row_id, field_id, writer, at)
SELECT r.collection, r.id, v.key, 'notification', r.created_at
FROM collections_rows r, json_each(r.values_json) v
WHERE r.collection = 'notifications' AND v.type <> 'null'
  AND v.key IN ('f1', 'f2', 'f7', 'f8', 'f9', 'f10', 'f11');
";

/// The writer [`note_writes`] records for a model's computed answer.
pub const WRITER_MODEL: &str = "model";

/// The writer of a value that came from other rows: a lookup, count or
/// rollup's recompute ([`crate::follow`]), or a value an action copied from
/// a row that a filler or a model wrote ([`crate::actions`]). Untrusted, as
/// a filler's or a model's writes are (issue #289).
pub const WRITER_DERIVED: &str = "derived";

/// The writer of what Claude writes through an MCP connection below
/// outward access (decision `mcp-access-levels`): untrusted like a model's,
/// so a row it queued doesn't start an agent run, and text it copied from a
/// filler's rows doesn't become a person's.
pub const WRITER_CLAUDE: &str = "claude";

/// The writer of what a source put in a notification (its title, text,
/// picture and target): often a stranger's words, such as a comment on the
/// owner's post, so never the owner's (decision `mcp-grants`).
pub const WRITER_NOTIFICATION: &str = "notification";

/// Who a person-side write (a layout's, an MCP tool's) counts as right now:
/// [`WRITER_CLAUDE`] inside an MCP call below outward access, else `None`,
/// a person (the owner's devices, or Claude with outward access). Read it
/// before the write moves to a blocking thread.
pub fn current_writer() -> Option<&'static str> {
    pod_core::mcp::below_outward().then_some(WRITER_CLAUDE)
}

/// The writer [`note_writes`] records for filler `id`'s writes.
pub fn filler_writer(id: &str) -> String {
    format!("filler:{id}")
}

/// Record who wrote the fields of `after` that differ from `before` (none:
/// a new row). `writer` is a filler ([`filler_writer`]), a model
/// ([`WRITER_MODEL`]) or Claude below outward access ([`WRITER_CLAUDE`]);
/// `None` is a person (or Claude with outward access), whose write clears
/// the field's record. A field with no record was last written
/// by a person (decision `agents-cap-v3`).
pub fn note_writes(
    tx: &Connection,
    collection: &str,
    before: Option<&Map<String, Value>>,
    after: &Row,
    writer: Option<&str>,
    now: i64,
) -> rusqlite::Result<()> {
    let empty = Map::new();
    let before = before.unwrap_or(&empty);
    let changed = after
        .values
        .iter()
        .filter(|(k, v)| before.get(*k) != Some(*v))
        .map(|(k, _)| k)
        .chain(before.keys().filter(|k| !after.values.contains_key(*k)));
    for field in changed {
        match writer {
            Some(w) => note_field_writer(tx, collection, &after.id, field, w, now)?,
            None => clear_field_writer(tx, collection, &after.id, field)?,
        }
    }
    Ok(())
}

/// The fields of `collection`'s rows that a filler or a model wrote last:
/// `row id -> (field id -> writer)` ([`note_writes`]).
pub fn field_writers(
    conn: &Connection,
    collection: &str,
) -> rusqlite::Result<std::collections::HashMap<String, std::collections::BTreeMap<String, String>>>
{
    let mut stmt = conn.prepare_cached(
        "SELECT row_id, field_id, writer FROM collections_field_writers WHERE collection = ?1",
    )?;
    let mut out: std::collections::HashMap<String, std::collections::BTreeMap<String, String>> =
        Default::default();
    for r in stmt.query_map([collection], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })? {
        let (row, field, writer) = r?;
        out.entry(row).or_default().insert(field, writer);
    }
    Ok(out)
}

/// The fields of row `row_id` of `collection` that a filler or a model
/// wrote last: `field id -> writer` ([`field_writers`] for one row).
pub fn row_writers(
    conn: &Connection,
    collection: &str,
    row_id: &str,
) -> rusqlite::Result<std::collections::BTreeMap<String, String>> {
    let mut stmt = conn.prepare_cached(
        "SELECT field_id, writer FROM collections_field_writers
         WHERE collection = ?1 AND row_id = ?2",
    )?;
    stmt.query_map([collection, row_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
}

/// Record `writer` for field `field_id` of row `row_id` (one field of
/// [`note_writes`]).
pub fn note_field_writer(
    tx: &Connection,
    collection: &str,
    row_id: &str,
    field_id: &str,
    writer: &str,
    now: i64,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT OR REPLACE INTO collections_field_writers
         (collection, row_id, field_id, writer, at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![collection, row_id, field_id, writer, now],
    )?;
    Ok(())
}

/// Forget who wrote field `field_id` of row `row_id`.
pub fn clear_field_writer(
    tx: &Connection,
    collection: &str,
    row_id: &str,
    field_id: &str,
) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM collections_field_writers
         WHERE collection = ?1 AND row_id = ?2 AND field_id = ?3",
        params![collection, row_id, field_id],
    )?;
    Ok(())
}

/// Who last wrote field `id` of a row of `def` whose records are `writers`
/// ([`row_writers`]), as a guard on that text reads it (issue #289): its
/// record, else [`WRITER_DERIVED`] for a field computed from other rows (a
/// lookup, count, rollup or subject, whose sources a filler may have
/// written), else, for an expression or a model's answer, the first
/// untrusted writer of the fields it reads. A computed field is resolved
/// through its sources even when it has no record of its own: a person's
/// write that recomputes it clears its record ([`note_writes`]), though
/// its text may still be another writer's. What Claude's definition gives
/// the row below outward access ([`Definition::sign`]) is Claude's: the
/// default of a field `values` (the row's) leaves empty, and what an
/// expression or a model computes. `None`: a person (or Claude).
pub fn writer_of(
    def: &Definition,
    values: &Map<String, Value>,
    writers: &std::collections::BTreeMap<String, String>,
    id: &str,
) -> Option<String> {
    writer_beyond(def, values, writers, id, |_| false)
}

/// Whether record `writer` of field `id` is the pod's own work: a `range`
/// filler of `def` that maps that field (decision `range-filler`) makes its
/// values from today's date alone, with no network and no model, so what it
/// writes is no one else's text. A record of a filler since removed, or
/// changed to another kind, stays the filler's.
pub fn pod_made(def: &Definition, writer: &str, id: &str) -> bool {
    writer.strip_prefix("filler:").is_some_and(|f| {
        def.fillers
            .iter()
            .any(|x| x.id == f && x.is_range() && x.mapped().iter().any(|m| m == id))
    })
}

/// [`writer_of`], skipping the writers `kept` accepts: the first other
/// writer of field `id` or of what it is computed from.
pub fn writer_beyond(
    def: &Definition,
    values: &Map<String, Value>,
    writers: &std::collections::BTreeMap<String, String>,
    id: &str,
    kept: impl Fn(&str) -> bool,
) -> Option<String> {
    fn go(
        def: &Definition,
        values: &Map<String, Value>,
        writers: &std::collections::BTreeMap<String, String>,
        id: &str,
        kept: &dyn Fn(&str) -> bool,
        seen: &mut Vec<String>,
    ) -> Option<String> {
        if let Some(w) = writers
            .get(id)
            .filter(|w| !kept(w) && !pod_made(def, w, id))
        {
            return Some(w.clone());
        }
        if seen.iter().any(|s| s == id) {
            return None;
        }
        seen.push(id.to_owned());
        let field = def.by_id(id)?;
        let claudes = (field.claude_default && !values.contains_key(id)) || field.claude_compute;
        if claudes && !kept(WRITER_CLAUDE) {
            return Some(WRITER_CLAUDE.to_owned());
        }
        if field
            .compute
            .iter()
            .any(|c| c.reads().is_some() || matches!(c, model::Compute::Subject { .. }))
        {
            return Some(WRITER_DERIVED.to_owned()).filter(|w| !kept(w));
        }
        field
            .compute
            .iter()
            .filter(|c| {
                matches!(
                    c,
                    model::Compute::Expr { .. } | model::Compute::Model { .. }
                )
            })
            .flat_map(model::Compute::sources)
            .find_map(|s| go(def, values, writers, &s, kept, seen))
    }
    go(def, values, writers, id, &kept, &mut Vec::new())
}

const STAGED: &str = "
CREATE TABLE collections_staged (
    token      TEXT PRIMARY KEY NOT NULL,
    collection TEXT NOT NULL,
    edits_json TEXT NOT NULL,
    note       TEXT NOT NULL,
    created_at INTEGER NOT NULL
) WITHOUT ROWID;
";

const ROW_FILLS_AND_JACK_LOCKS: &str = "
CREATE TABLE collections_row_fills (
    collection  TEXT NOT NULL,
    filler      TEXT NOT NULL,
    row_id      TEXT NOT NULL,
    source      TEXT NOT NULL,
    content_key TEXT NOT NULL,
    filled_at   INTEGER NOT NULL,
    PRIMARY KEY (collection, filler, row_id)
) WITHOUT ROWID;
INSERT OR REPLACE INTO pod_settings (key, value)
    SELECT 'jack.model', 'locked' FROM pod_settings WHERE key = 'collections.model' AND value = '0';
INSERT OR REPLACE INTO pod_settings (key, value)
    SELECT 'jack.web', 'locked' FROM pod_settings WHERE key = 'collections.fill' AND value = '0';
";

const ACTION_EDITS: &str = "
ALTER TABLE collections_edit_rows ADD COLUMN collection TEXT;
ALTER TABLE collections_edits ADD COLUMN client_id TEXT;
CREATE UNIQUE INDEX collections_edits_client
    ON collections_edits (client_id) WHERE client_id IS NOT NULL;
";

const DELETED: &str = "
CREATE TABLE collections_deleted (
    name       TEXT PRIMARY KEY NOT NULL,
    deleted_at INTEGER NOT NULL
);
";

/// Leaves out deleted collections (`collections_deleted`).
const LIVE: &str = "NOT IN (SELECT name FROM collections_deleted)";

const FILL_PAST: &str = "ALTER TABLE collections_fills ADD COLUMN last_past INTEGER;";

const SECRET_HOSTS: &str = "ALTER TABLE collections_secrets ADD COLUMN host TEXT;";

const FILLS: &str = "
ALTER TABLE collections_rows ADD COLUMN filler TEXT;
CREATE TABLE collections_fills (
    collection   TEXT NOT NULL,
    filler       TEXT NOT NULL,
    fingerprint  TEXT NOT NULL DEFAULT '',
    next_at      INTEGER,
    etag         TEXT,
    last_modified TEXT,
    content_hash TEXT,
    last_fill_at INTEGER,
    last_ok_at   INTEGER,
    last_error   TEXT,
    failures     INTEGER NOT NULL DEFAULT 0,
    empty_runs   INTEGER NOT NULL DEFAULT 0,
    last_rows    INTEGER,
    last_skipped INTEGER,
    day          TEXT,
    day_fills    INTEGER NOT NULL DEFAULT 0,
    quiet_next   INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (collection, filler)
);
CREATE TABLE collections_alerts_sent (
    collection TEXT NOT NULL,
    alert      TEXT NOT NULL,
    row_id     TEXT NOT NULL,
    sent_at    INTEGER NOT NULL,
    PRIMARY KEY (collection, alert, row_id)
);
CREATE TABLE collections_secrets (
    name       TEXT PRIMARY KEY NOT NULL,
    value      TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);
";

const REMINDERS: &str = "
CREATE TABLE collections_reminders_sent (
    collection TEXT NOT NULL,
    reminder   TEXT NOT NULL,
    row_id     TEXT NOT NULL,
    date       TEXT NOT NULL,
    sent_at    INTEGER NOT NULL,
    PRIMARY KEY (collection, reminder, row_id, date)
);
";

const COMPUTED: &str = "
CREATE TABLE collections_computed (
    collection TEXT NOT NULL,
    field_id   TEXT NOT NULL,
    key        TEXT NOT NULL,
    value      TEXT NOT NULL,
    source     TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (collection, field_id, key)
);
";

const SCHEMA: &str = "
CREATE TABLE collections_defs (
    name       TEXT NOT NULL,
    version    INTEGER NOT NULL,
    def_json   TEXT NOT NULL,
    note       TEXT NOT NULL,
    author     TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (name, version)
);
CREATE TABLE collections_rows (
    collection  TEXT NOT NULL,
    id          TEXT NOT NULL,
    client_id   TEXT,
    values_json TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    deleted_at  INTEGER,
    PRIMARY KEY (collection, id)
);
CREATE UNIQUE INDEX collections_rows_client
    ON collections_rows (collection, client_id) WHERE client_id IS NOT NULL;
CREATE TABLE collections_aside (
    collection  TEXT NOT NULL,
    row_id      TEXT NOT NULL,
    field_id    TEXT NOT NULL,
    value_json  TEXT NOT NULL,
    def_version INTEGER NOT NULL,
    created_at  INTEGER NOT NULL,
    PRIMARY KEY (collection, row_id, field_id)
);
CREATE TABLE collections_edits (
    id         TEXT PRIMARY KEY NOT NULL,
    collection TEXT NOT NULL,
    note       TEXT NOT NULL,
    count      INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    undone_at  INTEGER
);
CREATE TABLE collections_edit_rows (
    edit_id     TEXT NOT NULL,
    row_id      TEXT NOT NULL,
    before_json TEXT,
    after_json  TEXT NOT NULL,
    PRIMARY KEY (edit_id, row_id)
);
";

/// Definition versions kept per collection (the oldest are pruned).
pub const MAX_DEF_VERSIONS: i64 = 500;

/// A random id: `prefix` and 10 base32 characters.
pub fn new_id(prefix: &str) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut buf = [0u8; 10];
    getrandom::fill(&mut buf).expect("OS random number generator");
    let tail: String = buf
        .iter()
        .map(|b| ALPHABET[usize::from(*b) % 32] as char)
        .collect();
    format!("{prefix}{tail}")
}

// ---------- definitions ----------

fn parse_def(json: &str) -> rusqlite::Result<Definition> {
    serde_json::from_str(json).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })
}

/// The live definition of `name` and its version (`None` when it doesn't
/// exist or is deleted).
pub fn latest_def(conn: &Connection, name: &str) -> rusqlite::Result<Option<(i64, Definition)>> {
    if deleted_at(conn, name)?.is_some() {
        return Ok(None);
    }
    newest_def(conn, name)
}

/// The newest definition of `name`, deleted or not.
fn newest_def(conn: &Connection, name: &str) -> rusqlite::Result<Option<(i64, Definition)>> {
    let row: Option<(i64, String)> = conn
        .query_row(
            "SELECT version, def_json FROM collections_defs WHERE name = ?1
             ORDER BY version DESC LIMIT 1",
            [name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    row.map(|(v, j)| Ok((v, parse_def(&j)?))).transpose()
}

/// Every collection's live definition, keyed by name.
pub fn defs_by_name(conn: &Connection) -> rusqlite::Result<model::Defs> {
    Ok(all_defs(conn)?
        .into_iter()
        .map(|(_, d)| (d.name.clone(), d))
        .collect())
}

/// Every collection's live definition, by name.
pub fn all_defs(conn: &Connection) -> rusqlite::Result<Vec<(i64, Definition)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT d.version, d.def_json FROM collections_defs d
         WHERE d.version = (SELECT MAX(version) FROM collections_defs WHERE name = d.name)
           AND d.name NOT IN (SELECT name FROM collections_deleted)
         ORDER BY d.name",
    )?;
    let rows: Vec<(i64, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    rows.into_iter()
        .map(|(v, j)| Ok((v, parse_def(&j)?)))
        .collect()
}

// ---------- deleted collections ----------

/// When `name` was deleted, if it is.
pub fn deleted_at(conn: &Connection, name: &str) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT deleted_at FROM collections_deleted WHERE name = ?1",
        [name],
        |r| r.get(0),
    )
    .optional()
}

/// A deleted collection: when it was deleted and its last definition.
pub fn deleted_def(
    conn: &Connection,
    name: &str,
) -> rusqlite::Result<Option<(i64, i64, Definition)>> {
    let Some(at) = deleted_at(conn, name)? else {
        return Ok(None);
    };
    Ok(newest_def(conn, name)?.map(|(v, d)| (at, v, d)))
}

/// Every deleted collection, newest first: `(deleted_at, version, def)`.
pub fn deleted_defs(conn: &Connection) -> rusqlite::Result<Vec<(i64, i64, Definition)>> {
    let names: Vec<String> = conn
        .prepare_cached("SELECT name FROM collections_deleted ORDER BY deleted_at DESC, name")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for n in names {
        out.extend(deleted_def(conn, &n)?);
    }
    Ok(out)
}

/// Delete collection `name` (restorable with [`undelete`]).
pub fn mark_deleted(tx: &Connection, name: &str, now: i64) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT OR REPLACE INTO collections_deleted (name, deleted_at) VALUES (?1, ?2)",
        params![name, now],
    )?;
    Ok(())
}

/// Bring deleted collection `name` back as it was.
pub fn undelete(tx: &Connection, name: &str) -> rusqlite::Result<()> {
    tx.execute("DELETE FROM collections_deleted WHERE name = ?1", [name])?;
    Ok(())
}

/// Remove everything of collection `name`; its name is free again.
fn drop_collection(tx: &Connection, name: &str) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM collections_edit_rows WHERE edit_id IN
         (SELECT id FROM collections_edits WHERE collection = ?1)",
        [name],
    )?;
    for table in [
        "collections_rows",
        "collections_aside",
        "collections_edits",
        "collections_computed",
        "collections_compute_failures",
        "collections_fills",
        "collections_alerts_sent",
        "collections_reminders_sent",
    ] {
        tx.execute(
            &format!("DELETE FROM {table} WHERE collection = ?1"),
            [name],
        )?;
    }
    tx.execute("DELETE FROM collections_defs WHERE name = ?1", [name])?;
    tx.execute("DELETE FROM collections_deleted WHERE name = ?1", [name])?;
    Ok(())
}

/// Version `version` of `name`'s definition.
pub fn def_version(
    conn: &Connection,
    name: &str,
    version: i64,
) -> rusqlite::Result<Option<Definition>> {
    let json: Option<String> = conn
        .query_row(
            "SELECT def_json FROM collections_defs WHERE name = ?1 AND version = ?2",
            params![name, version],
            |r| r.get(0),
        )
        .optional()?;
    json.map(|j| parse_def(&j)).transpose()
}

/// `{version, note, author, created_at}` of the newest `limit` versions.
pub fn def_history(conn: &Connection, name: &str, limit: i64) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = conn.prepare_cached(
        "SELECT version, note, author, created_at FROM collections_defs WHERE name = ?1
         ORDER BY version DESC LIMIT ?2",
    )?;
    stmt.query_map(params![name, limit], |r| {
        Ok(json!({
            "version": r.get::<_, i64>(0)?,
            "note": r.get::<_, String>(1)?,
            "author": r.get::<_, String>(2)?,
            "created_at": pod_core::layouts::rfc3339(r.get(3)?),
        }))
    })?
    .collect()
}

/// Append a definition version; the new version number.
pub fn append_def(
    tx: &Transaction<'_>,
    def: &Definition,
    note: &str,
    author: &str,
    now: i64,
) -> rusqlite::Result<i64> {
    let latest: i64 = tx.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM collections_defs WHERE name = ?1",
        [&def.name],
        |r| r.get(0),
    )?;
    let version = latest + 1;
    tx.execute(
        "INSERT INTO collections_defs (name, version, def_json, note, author, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            def.name,
            version,
            serde_json::to_string(def).expect("serializes"),
            note,
            author,
            now
        ],
    )?;
    tx.execute(
        "DELETE FROM collections_defs WHERE name = ?1 AND version <= ?2",
        params![def.name, version - MAX_DEF_VERSIONS],
    )?;
    // What its rows serve may have changed (an alert edited): the subject
    // computes that read them follow ([`crate::subject`]).
    tx.prepare_cached(DEFS_CHANGED)?.execute([])?;
    tx.execute(
        "INSERT OR IGNORE INTO temp.collections_defs_changed (name) VALUES (?1)",
        [&def.name],
    )?;
    Ok(version)
}

/// The definitions changed since the last [`take_defs_changed`] (a
/// temporary table, as [`take_changed`]'s).
const DEFS_CHANGED: &str =
    "CREATE TEMP TABLE IF NOT EXISTS collections_defs_changed (name TEXT PRIMARY KEY)";

/// The collections whose definitions changed since the last call (and
/// forget them).
pub fn take_defs_changed(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    conn.prepare_cached(DEFS_CHANGED)?.execute([])?;
    let out: Vec<String> = conn
        .prepare_cached("SELECT name FROM temp.collections_defs_changed")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    conn.prepare_cached("DELETE FROM temp.collections_defs_changed")?
        .execute([])?;
    Ok(out)
}

// ---------- rows ----------

/// A stored row.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub id: String,
    pub client_id: Option<String>,
    pub values: Map<String, Value>,
    pub created_at: i64,
    pub updated_at: i64,
    pub deleted_at: Option<i64>,
    /// The filler that wrote it (`None`: a person or Claude).
    pub filler: Option<String>,
}

impl Row {
    /// `{values, deleted_at}`: what an edit records before and after.
    pub fn state(&self) -> Value {
        json!({ "values": self.values, "deleted_at": self.deleted_at })
    }
}

fn row_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    let values_json: String = r.get(2)?;
    Ok(Row {
        id: r.get(0)?,
        client_id: r.get(1)?,
        values: serde_json::from_str(&values_json).unwrap_or_default(),
        created_at: r.get(3)?,
        updated_at: r.get(4)?,
        deleted_at: r.get(5)?,
        filler: r.get(6)?,
    })
}

const ROW_COLS: &str = "id, client_id, values_json, created_at, updated_at, deleted_at, filler";

/// Row `id` of `collection` (deleted or not).
pub fn row(conn: &Connection, collection: &str, id: &str) -> rusqlite::Result<Option<Row>> {
    conn.query_row(
        &format!("SELECT {ROW_COLS} FROM collections_rows WHERE collection = ?1 AND id = ?2"),
        params![collection, id],
        row_from,
    )
    .optional()
}

/// The row a create with client id `client_id` made.
pub fn row_by_client(
    conn: &Connection,
    collection: &str,
    client_id: &str,
) -> rusqlite::Result<Option<Row>> {
    conn.query_row(
        &format!(
            "SELECT {ROW_COLS} FROM collections_rows WHERE collection = ?1 AND client_id = ?2"
        ),
        params![collection, client_id],
        row_from,
    )
    .optional()
}

/// Every row of `collection` (`deleted`: also the deleted ones), unordered.
pub fn all_rows(conn: &Connection, collection: &str, deleted: bool) -> rusqlite::Result<Vec<Row>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {ROW_COLS} FROM collections_rows WHERE collection = ?1
         AND (?2 OR deleted_at IS NULL) ORDER BY created_at, rowid"
    ))?;
    stmt.query_map(params![collection, deleted], row_from)?
        .collect()
}

/// The live rows of `def`'s collection in its order: by each order field
/// in turn (empty last), then oldest first.
pub fn rows(conn: &Connection, def: &Definition) -> rusqlite::Result<Vec<Row>> {
    let mut rows = all_rows(conn, &def.name, false)?;
    let keys: Vec<&Field> = def.order_fields().collect();
    if !keys.is_empty() {
        // Stable: equal rows stay oldest first.
        rows.sort_by(|a, b| {
            keys.iter()
                .map(|f| compare_rows(f, a, b, def.descending))
                .find(|o| o.is_ne())
                .unwrap_or(Ordering::Equal)
        });
    }
    Ok(rows)
}

pub(crate) fn compare_rows(field: &Field, a: &Row, b: &Row, descending: bool) -> Ordering {
    let x = a
        .values
        .get(&field.id)
        .cloned()
        .or_else(|| field.default.clone());
    let y = b
        .values
        .get(&field.id)
        .cloned()
        .or_else(|| field.default.clone());
    match (x, y) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(x), Some(y)) => {
            let o = compare(field, &x, &y);
            if descending { o.reverse() } else { o }
        }
    }
}

/// Two values of `field`: a choice by the order of its options (a value
/// that is no longer an option after them).
fn compare(field: &Field, x: &Value, y: &Value) -> Ordering {
    match field.kind {
        Kind::Number => x
            .as_f64()
            .partial_cmp(&y.as_f64())
            .unwrap_or(Ordering::Equal),
        Kind::Bool => x.as_bool().cmp(&y.as_bool()),
        Kind::Choice => {
            let pos = |v: &Value| {
                field
                    .options
                    .iter()
                    .position(|o| Some(o.as_str()) == v.as_str())
                    .unwrap_or(field.options.len())
            };
            pos(x).cmp(&pos(y))
        }
        Kind::Text => x
            .as_str()
            .unwrap_or("")
            .to_lowercase()
            .cmp(&y.as_str().unwrap_or("").to_lowercase()),
        Kind::Date | Kind::Ref => x.as_str().cmp(&y.as_str()),
        Kind::Quantity => crate::quantity::text_of(x)
            .to_lowercase()
            .cmp(&crate::quantity::text_of(y).to_lowercase()),
        Kind::Datetime => match (model::instant(x), model::instant(y)) {
            (Some(a), Some(b)) => a.cmp(&b),
            _ => x.as_str().cmp(&y.as_str()),
        },
    }
}

/// The entity URI of row `id` of `collection`.
pub fn row_uri(collection: &str, id: &str) -> String {
    format!("collections://{collection}/{id}")
}

/// The query key of a collection's list.
pub fn query_key(collection: &str) -> String {
    format!("collection:{collection}")
}

/// A row as an entity: its fields ([`model::row_entity`]) and, with
/// fillers, `filler_id` and `filler_title`; with alerts, `alert_matched` and
/// `alert_names` (decision `collection-fillers`).
pub fn row_record(def: &Definition, r: &Row, now: i64) -> EntityRecord {
    let mut e = model::row_entity(
        def,
        &r.id,
        &r.values,
        &pod_core::layouts::rfc3339(r.created_at),
        &pod_core::layouts::rfc3339(r.updated_at),
    );
    let derived = def.derived_names();
    let mut put = |k: &str, v: Value| {
        if derived.iter().any(|d| d == k) {
            e.insert(k.to_owned(), v);
        }
    };
    if !def.fillers.is_empty() {
        let f = r
            .filler
            .as_deref()
            .and_then(|id| crate::filler::find(def, id));
        put("filler_id", json!(r.filler.clone().unwrap_or_default()));
        put("filler_title", json!(f.map_or("", |f| f.title.as_str())));
    }
    if !def.alerts.is_empty() {
        let names = crate::alerts::matching(def, r, now);
        put("alert_matched", json!(!names.is_empty()));
        put("alert_names", json!(names.join(", ")));
    }
    EntityRecord(e)
}

/// The query key of a collection's fillers.
pub fn fillers_key(collection: &str) -> String {
    format!("collection:{collection}:fillers")
}

/// The query key of a collection's rows some alert matches.
pub fn alerted_key(collection: &str) -> String {
    format!("collection:{collection}:alerted")
}

/// The query key of a collection's alerts (every alert entity, each with
/// its `filler_id`).
pub fn alerts_key(collection: &str) -> String {
    format!("collection:{collection}:alerts")
}

/// The fields of a filler entity ([`filler_record`]), for the layout
/// check of `${collections://<c>/fillers/<id>#<f>}`.
pub const FILLER_FIELDS: &[&str] = &[
    "id",
    "uri",
    "title",
    "kind",
    "url",
    "state",
    "detail",
    "failing",
    "refreshing",
    "can_check",
    "alert_count",
    "alerts_text",
];

/// The fields of an alert entity ([`alert_record`]).
pub const ALERT_FIELDS: &[&str] = &["id", "uri", "name", "summary", "filler_id"];

/// The entity URI of filler `id` of `collection`.
pub fn filler_uri(collection: &str, id: &str) -> String {
    format!("collections://{collection}/fillers/{id}")
}

/// The entity URI of alert `id` of `collection`.
pub fn alert_uri(collection: &str, id: &str) -> String {
    format!("collections://{collection}/alerts/{id}")
}

/// What a filler's entity needs besides its definition and state.
#[derive(Debug, Clone, Copy)]
pub struct FillerNow<'a> {
    pub now: i64,
    pub off: crate::fill::Off,
    /// Today in the pod's zone (`YYYY-MM-DD`).
    pub today: &'a str,
    /// The collection's fillers filling now.
    pub filling: &'a HashSet<String>,
}

/// A filler as an entity, for an app's list of sites: its title, kind,
/// URL, health (`state`, `detail`, `failing`), whether a fill of it is
/// running (`refreshing`), whether "check now" can fill it today
/// (`can_check`: false once an agent filled its `fills_per_day` times
/// today) and its alerts' names.
pub fn filler_record(
    def: &Definition,
    f: &crate::filler::Filler,
    st: &crate::fill::State,
    at: FillerNow,
) -> EntityRecord {
    let FillerNow { now, off, .. } = at;
    let (state, detail) = crate::fill::health_state(f, st, now, off, true);
    let names: Vec<String> = crate::alerts::of_filler(def, &f.id)
        .map(|a| a.name.clone())
        .collect();
    let alerts_text = if names.is_empty() {
        "No alerts yet".to_owned()
    } else {
        format!("Watching for {}", names.join(", "))
    };
    let mut e = Map::new();
    for (k, v) in [
        ("id", json!(f.id)),
        ("uri", json!(filler_uri(&def.name, &f.id))),
        ("title", json!(f.title)),
        ("kind", json!(f.kind())),
        ("url", json!(f.url().unwrap_or(""))),
        ("state", json!(state)),
        ("detail", json!(detail)),
        ("failing", json!(matches!(state, "failing" | "empty"))),
        ("refreshing", json!(at.filling.contains(&f.id))),
        (
            "can_check",
            json!(!off.stops(f) && !crate::fill::spent_today(f, st, at.today)),
        ),
        ("alert_count", json!(names.len())),
        ("alerts_text", json!(alerts_text)),
    ] {
        e.insert(k.to_owned(), v);
    }
    EntityRecord(e)
}

/// An alert as an entity: its name, summary (its rules, as the site
/// screen shows them) and filler (`filler_id`; empty for an alert on every
/// row). An alert watches at most one filler.
pub fn alert_record(def: &Definition, a: &crate::alerts::Alert) -> EntityRecord {
    let mut e = Map::new();
    for (k, v) in [
        ("id", json!(a.id)),
        ("uri", json!(alert_uri(&def.name, &a.id))),
        ("name", json!(a.name)),
        ("summary", json!(a.summary(def))),
        ("filler_id", json!(a.filler.clone().unwrap_or_default())),
    ] {
        e.insert(k.to_owned(), v);
    }
    EntityRecord(e)
}

/// Whether fillers are off on this pod: its `web` jack is unplugged
/// (decision `jacks`).
fn fills_off(conn: &Connection) -> rusqlite::Result<crate::fill::Off> {
    crate::fill::off_on(conn)
}

/// A collection's list as a `DataBundle`: each live row at
/// `collections://<name>/<id>`, in order under `collection:<name>`; with
/// fillers also `collection:<name>:fillers`, with alerts
/// `collection:<name>:alerted` (the rows an alert matches), its alerts as
/// `collection:<name>:alerts` (empty without), and each view
/// as `collection:<name>:view:<view>` (decision `collection-views`).
pub fn bundle(
    conn: &Connection,
    def: &Definition,
    filling: &HashSet<String>,
) -> rusqlite::Result<DataBundle> {
    let now = pod_core::util::now_secs();
    let mut data = DataBundle::default();
    let mut list = Vec::new();
    let mut alerted = Vec::new();
    let all = rows(conn, def)?;
    for r in &all {
        let uri = row_uri(&def.name, &r.id);
        let rec = row_record(def, r, now);
        if rec.0.get("alert_matched") == Some(&json!(true)) {
            alerted.push(uri.clone());
        }
        data.entities.insert(uri.clone(), rec);
        list.push(uri);
    }
    data.queries.insert(query_key(&def.name), list);
    if !def.views.is_empty() {
        let zone = crate::views::zone_on(conn)?;
        for v in &def.views {
            let uris = v
                .select(def, &all, &zone, now)
                .into_iter()
                .map(|r| row_uri(&def.name, &r.id))
                .collect();
            data.queries
                .insert(crate::views::key(&def.name, &v.name), uris);
        }
    }
    if !def.alerts.is_empty() {
        data.queries.insert(alerted_key(&def.name), alerted);
    }
    // Always present, so the last alert's removal empties the list.
    let mut alerts = Vec::new();
    for a in &def.alerts {
        let uri = alert_uri(&def.name, &a.id);
        data.entities.insert(uri.clone(), alert_record(def, a));
        alerts.push(uri);
    }
    data.queries.insert(alerts_key(&def.name), alerts);
    if !def.fillers.is_empty() {
        let off = fills_off(conn)?;
        let today = crate::fill::today_on(conn, now)?;
        let at = FillerNow {
            now,
            off,
            today: &today,
            filling,
        };
        let states = crate::fill::states(conn, def)?;
        let mut keys = Vec::new();
        for f in &def.fillers {
            let uri = filler_uri(&def.name, &f.id);
            let st = states.get(&f.id).cloned().unwrap_or_default();
            data.entities
                .insert(uri.clone(), filler_record(def, f, &st, at));
            keys.push(uri);
        }
        data.queries.insert(fillers_key(&def.name), keys);
    }
    Ok(data)
}

/// One filler's screen: the filler (a one-item list,
/// `collection:<c>:filler:<f>`), its rows (`…:rows`, in order) and its
/// alerts (`…:alerts`). `None`: no such filler.
pub fn filler_bundle(
    conn: &Connection,
    def: &Definition,
    filler: &str,
    filling: &HashSet<String>,
) -> rusqlite::Result<Option<DataBundle>> {
    let Some(f) = crate::filler::find(def, filler) else {
        return Ok(None);
    };
    let now = pod_core::util::now_secs();
    let off = fills_off(conn)?;
    let st = crate::fill::state(conn, &def.name, &f.id)?;
    let today = crate::fill::today_on(conn, now)?;
    let at = FillerNow {
        now,
        off,
        today: &today,
        filling,
    };
    let base = format!("collection:{}:filler:{}", def.name, f.id);
    let mut data = DataBundle::default();
    let uri = filler_uri(&def.name, &f.id);
    data.entities
        .insert(uri.clone(), filler_record(def, f, &st, at));
    data.queries.insert(base.clone(), vec![uri]);
    let mut list = Vec::new();
    for r in rows(conn, def)?
        .into_iter()
        .filter(|r| r.filler.as_deref() == Some(filler))
    {
        let uri = row_uri(&def.name, &r.id);
        data.entities.insert(uri.clone(), row_record(def, &r, now));
        list.push(uri);
    }
    data.queries.insert(format!("{base}:rows"), list);
    let mut alerts = Vec::new();
    for a in crate::alerts::of_filler(def, filler) {
        let uri = alert_uri(&def.name, &a.id);
        data.entities.insert(uri.clone(), alert_record(def, a));
        alerts.push(uri);
    }
    data.queries.insert(format!("{base}:alerts"), alerts);
    Ok(Some(data))
}

/// One row's screen: the row as a one-item list `collection:<c>:row:<id>`.
pub fn row_bundle(
    conn: &Connection,
    def: &Definition,
    id: &str,
) -> rusqlite::Result<Option<DataBundle>> {
    let Some(r) = row(conn, &def.name, id)?.filter(|r| r.deleted_at.is_none()) else {
        return Ok(None);
    };
    let mut data = DataBundle::default();
    let uri = row_uri(&def.name, &r.id);
    data.entities
        .insert(uri.clone(), row_record(def, &r, pod_core::util::now_secs()));
    data.queries
        .insert(format!("collection:{}:row:{}", def.name, r.id), vec![uri]);
    Ok(Some(data))
}

/// Live rows and their values' bytes across the pod's collections.
pub fn usage(conn: &Connection) -> rusqlite::Result<(i64, i64)> {
    conn.query_row(
        &format!(
            "SELECT COUNT(*), COALESCE(SUM(LENGTH(values_json)), 0) FROM collections_rows
             WHERE deleted_at IS NULL AND collection {LIVE}
               AND collection NOT IN ('{}', '{}')",
            crate::inbox::NOTIFICATIONS,
            crate::inbox::CHANNELS
        ),
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
}

// ---------- the rows a transaction changed ----------

/// The rows changed since the last [`take_changed`], each with its state
/// before its first change (`{values, deleted_at}`; null: it didn't exist),
/// for live computes ([`crate::follow`]). A temporary table: it belongs to
/// the connection, and its rows roll back with the transaction that wrote
/// them.
const CHANGED: &str = "CREATE TEMP TABLE IF NOT EXISTS collections_changed (
    collection TEXT NOT NULL,
    id TEXT NOT NULL,
    before_json TEXT,
    PRIMARY KEY (collection, id)
)";

fn record_change(
    conn: &Connection,
    collection: &str,
    id: &str,
    before: Option<&Row>,
) -> rusqlite::Result<()> {
    conn.prepare_cached(CHANGED)?.execute([])?;
    conn.prepare_cached(
        "INSERT OR IGNORE INTO temp.collections_changed (collection, id, before_json)
         VALUES (?1, ?2, ?3)",
    )?
    .execute(params![
        collection,
        id,
        before.map(|r| r.state().to_string())
    ])?;
    Ok(())
}

/// Note that row `id` of `collection` is about to change (or go): its
/// state now is what it was before. [`insert_row`], [`save_row`] and
/// [`save_row_values`] note their rows themselves.
pub fn note_change(conn: &Connection, collection: &str, id: &str) -> rusqlite::Result<()> {
    let before = row(conn, collection, id)?;
    record_change(conn, collection, id, before.as_ref())
}

/// A changed row: its collection, id, and its live values before the
/// change (`None`: it didn't exist or was deleted) and whether it existed,
/// deleted or not.
#[derive(Debug, Clone, PartialEq)]
pub struct Changed {
    pub collection: String,
    pub id: String,
    pub before: Option<Map<String, Value>>,
    pub existed: bool,
}

/// A dry run's rows (decision `journeys-and-dry-runs`): put back the rows
/// earlier steps of the walk would have written, as they were stored, so
/// this write reads them as if they existed. In the dry run's transaction,
/// which is rolled back.
pub fn put_overlay(conn: &Connection, rows: &[pod_core::dryrun::Row]) -> rusqlite::Result<()> {
    for r in rows {
        let s = &r.stored;
        conn.execute(
            "INSERT OR REPLACE INTO collections_rows
                 (collection, id, client_id, values_json, created_at, updated_at, deleted_at, filler)
             VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, ?7)",
            params![
                r.collection,
                r.id,
                s["values_json"].as_str().unwrap_or("{}"),
                s["created_at"].as_i64().unwrap_or(0),
                s["updated_at"].as_i64().unwrap_or(0),
                s["deleted_at"].as_i64(),
                s["filler"].as_str(),
            ],
        )?;
    }
    Ok(())
}

/// The rows written at or after `since` (unix seconds): what a dry run's
/// transaction touched, whichever step of it settled them.
pub fn rows_touched_since(
    conn: &Connection,
    since: i64,
) -> rusqlite::Result<std::collections::BTreeMap<String, std::collections::BTreeSet<String>>> {
    let mut out: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> =
        Default::default();
    let mut stmt = conn.prepare(
        "SELECT collection, id FROM collections_rows
         WHERE updated_at >= ?1 OR created_at >= ?1 OR COALESCE(deleted_at, 0) >= ?1",
    )?;
    for r in stmt.query_map([since], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })? {
        let (c, id) = r?;
        out.entry(c).or_default().insert(id);
    }
    Ok(out)
}

/// A row as stored: values JSON, created, updated, deleted, filler.
type StoredRow = (String, i64, i64, Option<i64>, Option<String>);

/// Record, for a dry run, every row the transaction changed and the live
/// ids of each collection they are in.
pub fn record_dry_run(
    conn: &Connection,
    rows: &std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
    dry: &pod_core::dryrun::DryRun,
) -> rusqlite::Result<()> {
    for (collection, ids) in rows {
        let def = latest_def(conn, collection)?.map(|(_, d)| d);
        for id in ids {
            let stored: Option<StoredRow> = conn
                .query_row(
                    "SELECT values_json, created_at, updated_at, deleted_at, filler
                     FROM collections_rows WHERE collection = ?1 AND id = ?2",
                    params![collection, id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?;
            let Some((values_json, created_at, updated_at, deleted_at, filler)) = stored else {
                continue;
            };
            // By name, as the row's entity has them.
            let values = (deleted_at.is_none())
                .then(|| serde_json::from_str::<Map<String, Value>>(&values_json).ok())
                .flatten()
                .map(|v| match &def {
                    Some(d) => crate::model::by_name(d, &v),
                    None => v,
                });
            dry.record(pod_core::dryrun::Row {
                collection: collection.clone(),
                id: id.clone(),
                uri: format!("collections://{collection}/{id}"),
                values,
                stored: serde_json::json!({ "values_json": values_json, "created_at": created_at,
                    "updated_at": updated_at, "deleted_at": deleted_at, "filler": filler }),
            });
        }
        let live: Vec<String> = {
            let mut stmt = conn.prepare_cached(
                "SELECT id FROM collections_rows WHERE collection = ?1 AND deleted_at IS NULL
                 ORDER BY created_at, id",
            )?;
            stmt.query_map([collection], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        dry.record_list(collection, live);
    }
    Ok(())
}

/// What a scoped credential's grant (decision `mcp-grants`) refuses among
/// the rows this transaction changed so far: a row of a collection it may
/// not write, or a row deleted where it may not delete. Read before the
/// computes that follow run (their writes are derived, not the call's).
pub fn grant_refusal(
    conn: &Connection,
    grant: &pod_core::grant::Grant,
) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached(CHANGED)?.execute([])?;
    let changed: Vec<(String, String, Option<String>)> = {
        let mut stmt = conn.prepare_cached(
            "SELECT collection, id, before_json FROM temp.collections_changed ORDER BY rowid",
        )?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    for (collection, id, before) in changed {
        if grant.shared_rows.contains(&collection) {
            return Ok(Some(format!(
                "writing rows of {collection}, which others see (a calendar feed or a public link \
                 shows them)"
            )));
        }
        if !grant.allows_rows(&collection) {
            return Ok(Some(format!("writing rows of {collection}")));
        }
        // An address it writes names a site the pod's screens use: a row's
        // link or image is fetched by a phone or a filler (decision
        // `mcp-grants`). Addresses the row already had stay.
        if let Some(hosts) = &grant.hosts
            && let Some(now) = row(conn, &collection, &id)?
        {
            let mut had = BTreeSet::new();
            if let Some(b) = before
                .as_deref()
                .and_then(|b| serde_json::from_str::<Value>(b).ok())
            {
                string_hosts(&b, &mut had);
            }
            let mut has = BTreeSet::new();
            string_hosts(&now.state(), &mut has);
            if let Some(h) = has.difference(&had).find(|h| !hosts.contains(*h)) {
                return Ok(Some(format!(
                    "writing a row of {collection} that names {h}, a site the pod's screens don't use"
                )));
            }
        }
        // A field a screen opens as an address opens one of the pod's own
        // screens (decision `mcp-grants`): a card can't be pointed anywhere
        // else. Values the row already had stay.
        if let Some(nav) = &grant.nav
            && let Some(now) = row(conn, &collection, &id)?
        {
            let had = before
                .as_deref()
                .and_then(|b| serde_json::from_str::<Value>(b).ok())
                .unwrap_or_default();
            let fields = latest_def(conn, &collection)?
                .map(|(_, d)| d.fields)
                .unwrap_or_default();
            for field in fields.iter().filter(|f| nav.fields.contains(&f.name)) {
                let (f, key) = (&field.name, &field.id);
                let v = now.values.get(key).and_then(Value::as_str).unwrap_or("");
                if v.is_empty() || had["values"][key].as_str() == Some(v) || nav.opens_a_screen(v) {
                    continue;
                }
                return Ok(Some(format!(
                    "writing a row of {collection} whose {f} {v:?} opens none of the pod's screens \
                     (it may only open one of them)"
                )));
            }
        }
        let was_live = before
            .and_then(|b| serde_json::from_str::<Value>(&b).ok())
            .is_some_and(|s| s["deleted_at"].is_null());
        if was_live && !grant.allows_delete(&collection) {
            let gone =
                row(conn, &collection, &id)?.is_none_or(|r| r.state()["deleted_at"].is_number());
            if gone {
                return Ok(Some(format!("deleting rows of {collection}")));
            }
        }
    }
    Ok(None)
}

/// Where the definitions stood before a transaction ([`new_hosts`]): the
/// newest definition's rowid.
pub fn defs_mark(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COALESCE(MAX(rowid), 0) FROM collections_defs",
        [],
        |r| r.get(0),
    )
}

/// The web hosts this transaction's writes below outward (decision
/// `mcp-access-levels`) made the pod's data name that it didn't: in a row's
/// field Claude wrote ([`WRITER_CLAUDE`]), or in a definition written since
/// `defs_mark` ([`defs_mark`]). A row's picture is fetched when the owner
/// opens a screen that draws it, so its address could carry what Claude
/// read out of the pod, with no tap. Known: the hosts the pod's live
/// screens name, every row's values that a person or a filler wrote
/// (deleted rows' too), each changed row's and definition's earlier state.
/// Answers (collection, host).
pub fn new_hosts(conn: &Connection, defs_mark: i64) -> rusqlite::Result<Vec<(String, String)>> {
    conn.prepare_cached(CHANGED)?.execute([])?;
    let changed: Vec<(String, String, Option<String>)> = {
        let mut stmt = conn.prepare_cached(
            "SELECT collection, id, before_json FROM temp.collections_changed ORDER BY rowid",
        )?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    // What each change adds over its own earlier state.
    let mut candidates: Vec<(String, BTreeSet<String>)> = Vec::new();
    for (collection, id, before) in &changed {
        let Some(now) = row(conn, collection, id)? else {
            continue;
        };
        let writers = row_writers(conn, collection, id)?;
        let mut has = BTreeSet::new();
        for (field, v) in &now.values {
            if writers.get(field).map(String::as_str) == Some(WRITER_CLAUDE) {
                string_hosts(v, &mut has);
            }
        }
        if has.is_empty() {
            continue;
        }
        let mut had = BTreeSet::new();
        if let Some(b) = before
            .as_deref()
            .and_then(|b| serde_json::from_str::<Value>(b).ok())
        {
            string_hosts(&b, &mut had);
        }
        let new: BTreeSet<String> = has.difference(&had).cloned().collect();
        if !new.is_empty() {
            candidates.push((collection.clone(), new));
        }
    }
    let defs: Vec<(String, String)> = {
        let mut stmt = conn.prepare_cached(
            "SELECT name, def_json FROM collections_defs WHERE rowid > ?1 ORDER BY rowid",
        )?;
        stmt.query_map([defs_mark], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    for (name, def) in defs {
        let mut has = BTreeSet::new();
        if let Ok(v) = serde_json::from_str::<Value>(&def) {
            string_hosts(&v, &mut has);
        }
        if has.is_empty() {
            continue;
        }
        let mut had = BTreeSet::new();
        let mut stmt = conn.prepare_cached(
            "SELECT def_json FROM collections_defs WHERE name = ?1 AND rowid <= ?2",
        )?;
        for d in stmt.query_map(params![name, defs_mark], |r| r.get::<_, String>(0))? {
            if let Ok(v) = serde_json::from_str::<Value>(&d?) {
                string_hosts(&v, &mut had);
            }
        }
        let new: BTreeSet<String> = has.difference(&had).cloned().collect();
        if !new.is_empty() {
            candidates.push((name, new));
        }
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let mut known = pod_core::construct::edit_groups::screen_hosts(conn)?;
    let changed_rows: BTreeSet<(&str, &str)> = changed
        .iter()
        .map(|(c, i, _)| (c.as_str(), i.as_str()))
        .collect();
    {
        let mut writers: std::collections::HashMap<(String, String, String), String> =
            Default::default();
        let mut stmt = conn.prepare_cached(
            "SELECT collection, row_id, field_id, writer FROM collections_field_writers",
        )?;
        for r in stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })? {
            let (c, id, f, w) = r?;
            writers.insert((c, id, f), w);
        }
        let mut stmt =
            conn.prepare_cached("SELECT collection, id, values_json FROM collections_rows")?;
        for r in stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })? {
            let (c, id, values) = r?;
            if changed_rows.contains(&(c.as_str(), id.as_str())) {
                continue;
            }
            let Ok(Value::Object(values)) = serde_json::from_str::<Value>(&values) else {
                continue;
            };
            for (f, v) in values {
                if writers.get(&(c.clone(), id.clone(), f)).map(String::as_str)
                    != Some(WRITER_CLAUDE)
                {
                    string_hosts(&v, &mut known);
                }
            }
        }
    }
    Ok(candidates
        .into_iter()
        .flat_map(|(c, hs)| {
            hs.into_iter()
                .filter(|h| !known.contains(h))
                .map(move |h| (c.clone(), h))
        })
        .collect())
}

/// The web hosts every string in `v` names (`pod_core::grant::url_hosts`).
/// A value with a `${…}` binding in it is drawn as one more template (a
/// picture's `${row}` expands the bindings its value holds), so it is read
/// as an address built from them (`pod_core::grant::address_hosts`).
fn string_hosts(v: &Value, out: &mut BTreeSet<String>) {
    match v {
        Value::String(s) if s.contains("${") => out.extend(pod_core::grant::address_hosts(s)),
        Value::String(s) => out.extend(pod_core::grant::url_hosts(s)),
        Value::Array(a) => a.iter().for_each(|x| string_hosts(x, out)),
        Value::Object(o) => o.values().for_each(|x| string_hosts(x, out)),
        _ => {}
    }
}

/// The rows changed since the last call (and forget them).
pub fn take_changed(conn: &Connection) -> rusqlite::Result<Vec<Changed>> {
    conn.prepare_cached(CHANGED)?.execute([])?;
    let out: Vec<Changed> = {
        let mut stmt = conn.prepare_cached(
            "SELECT collection, id, before_json FROM temp.collections_changed ORDER BY rowid",
        )?;
        stmt.query_map([], |r| {
            let before: Option<String> = r.get(2)?;
            let state: Option<Value> = before.and_then(|b| serde_json::from_str(&b).ok());
            let live = state
                .as_ref()
                .filter(|s| s["deleted_at"].is_null())
                .and_then(|s| s["values"].as_object().cloned());
            Ok(Changed {
                collection: r.get(0)?,
                id: r.get(1)?,
                before: live,
                existed: state.is_some(),
            })
        })?
        .collect::<rusqlite::Result<_>>()?
    };
    conn.prepare_cached("DELETE FROM temp.collections_changed")?
        .execute([])?;
    Ok(out)
}

/// Insert a new row.
pub fn insert_row(tx: &Connection, collection: &str, row: &Row) -> rusqlite::Result<()> {
    record_change(tx, collection, &row.id, None)?;
    tx.execute(
        "INSERT INTO collections_rows (collection, id, client_id, values_json, created_at,
         updated_at, deleted_at, filler) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            collection,
            row.id,
            row.client_id,
            Value::Object(row.values.clone()).to_string(),
            row.created_at,
            row.updated_at,
            row.deleted_at,
            row.filler
        ],
    )?;
    Ok(())
}

/// Store a row's values and deleted state.
pub fn save_row(tx: &Connection, collection: &str, row: &Row) -> rusqlite::Result<()> {
    note_change(tx, collection, &row.id)?;
    tx.execute(
        "UPDATE collections_rows SET values_json = ?1, updated_at = ?2, deleted_at = ?3
         WHERE collection = ?4 AND id = ?5",
        params![
            Value::Object(row.values.clone()).to_string(),
            row.updated_at,
            row.deleted_at,
            collection,
            row.id
        ],
    )?;
    Ok(())
}

// ---------- computed answers ----------

/// A model gave the answer.
pub const SOURCE_MODEL: &str = "model";
/// A person (or Claude's row edit) set the field by hand.
pub const SOURCE_EDIT: &str = "edit";

/// The cached answer for field `field_id` of `collection` and inputs key
/// `key` (normalized source values, see [`model::cache_key`]).
pub fn computed(
    conn: &Connection,
    collection: &str,
    field_id: &str,
    key: &str,
) -> rusqlite::Result<Option<Value>> {
    let text: Option<String> = conn
        .query_row(
            "SELECT value FROM collections_computed WHERE collection = ?1 AND field_id = ?2 AND key = ?3",
            params![collection, field_id, key],
            |r| r.get(0),
        )
        .optional()?;
    Ok(text.and_then(|t| serde_json::from_str(&t).ok()))
}

/// Remember `value` as the answer for `key` (`source`: [`SOURCE_MODEL`] or
/// [`SOURCE_EDIT`]). A model's answer never replaces a person's.
pub fn remember_computed(
    conn: &Connection,
    collection: &str,
    field_id: &str,
    key: &str,
    value: &Value,
    source: &str,
    now: i64,
) -> rusqlite::Result<()> {
    if key.is_empty() {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO collections_computed (collection, field_id, key, value, source, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (collection, field_id, key) DO UPDATE SET
             value = excluded.value, source = excluded.source, updated_at = excluded.updated_at
         WHERE excluded.source = 'edit' OR collections_computed.source = 'model'",
        params![collection, field_id, key, value.to_string(), source, now],
    )?;
    Ok(())
}

/// Every cached answer of field `field_id` of `collection`: `(key, value,
/// source)`, oldest first.
pub fn computed_answers(
    conn: &Connection,
    collection: &str,
    field_id: &str,
) -> rusqlite::Result<Vec<(String, Value, String)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT key, value, source FROM collections_computed WHERE collection = ?1 AND field_id = ?2
         ORDER BY updated_at, key",
    )?;
    stmt.query_map(params![collection, field_id], |r| {
        let v: String = r.get(1)?;
        Ok((
            r.get::<_, String>(0)?,
            serde_json::from_str(&v).unwrap_or(Value::Null),
            r.get::<_, String>(2)?,
        ))
    })?
    .collect()
}

/// Cached answers per field id of `collection`.
pub fn computed_counts(
    conn: &Connection,
    collection: &str,
) -> rusqlite::Result<Vec<(String, i64)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT field_id, COUNT(*) FROM collections_computed WHERE collection = ?1 GROUP BY field_id",
    )?;
    stmt.query_map([collection], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
}

// ---------- failed model answers ----------

/// Model answers tried at most this often (the first try included).
pub const MAX_COMPUTE_ATTEMPTS: i64 = 5;
/// The wait before the first retry; it doubles after each failure.
pub const COMPUTE_RETRY_SECS: i64 = 30 * 60;
/// Rows remembered per failed input (more wait for a recompute).
const MAX_FAILED_ROWS: usize = 200;

/// The answer for `key` of field `field_id` failed for `row_ids`: one more
/// attempt counted, the rows added to those waiting, the next try backed
/// off.
pub fn record_compute_failure(
    conn: &Connection,
    collection: &str,
    field_id: &str,
    key: &str,
    row_ids: &[String],
    now: i64,
) -> rusqlite::Result<()> {
    let old: Option<(String, i64)> = conn
        .query_row(
            "SELECT row_ids, attempts FROM collections_compute_failures
             WHERE collection = ?1 AND field_id = ?2 AND key = ?3",
            params![collection, field_id, key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (mut rows, attempts) = match old {
        Some((text, n)) => (
            serde_json::from_str::<Vec<String>>(&text).unwrap_or_default(),
            n + 1,
        ),
        None => (Vec::new(), 1),
    };
    for id in row_ids {
        if rows.len() < MAX_FAILED_ROWS && !rows.contains(id) {
            rows.push(id.clone());
        }
    }
    let wait = COMPUTE_RETRY_SECS.saturating_mul(1 << (attempts - 1).clamp(0, 16));
    conn.execute(
        "INSERT OR REPLACE INTO collections_compute_failures
         (collection, field_id, key, row_ids, attempts, next_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            collection,
            field_id,
            key,
            json!(rows).to_string(),
            attempts,
            now.saturating_add(wait),
            now
        ],
    )?;
    Ok(())
}

/// The answer for `key` came (or nothing waits on it any more).
pub fn clear_compute_failure(
    conn: &Connection,
    collection: &str,
    field_id: &str,
    key: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM collections_compute_failures WHERE collection = ?1 AND field_id = ?2 AND key = ?3",
        params![collection, field_id, key],
    )?;
    Ok(())
}

/// Forget field `field_id`'s failures (its compute changed or is asked
/// again from the start).
pub fn clear_field_failures(
    conn: &Connection,
    collection: &str,
    field_id: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM collections_compute_failures WHERE collection = ?1 AND field_id = ?2",
        params![collection, field_id],
    )?;
    Ok(())
}

/// A failed answer due for another try.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueFailure {
    pub collection: String,
    pub field_id: String,
    pub key: String,
    pub row_ids: Vec<String>,
}

/// The failures due at `now` with attempts left, oldest first.
pub fn due_compute_failures(conn: &Connection, now: i64) -> rusqlite::Result<Vec<DueFailure>> {
    let mut stmt = conn.prepare_cached(
        "SELECT collection, field_id, key, row_ids FROM collections_compute_failures
         WHERE next_at <= ?1 AND attempts < ?2 ORDER BY updated_at, collection, field_id, key",
    )?;
    stmt.query_map(params![now, MAX_COMPUTE_ATTEMPTS], |r| {
        let rows: String = r.get(3)?;
        Ok(DueFailure {
            collection: r.get(0)?,
            field_id: r.get(1)?,
            key: r.get(2)?,
            row_ids: serde_json::from_str(&rows).unwrap_or_default(),
        })
    })?
    .collect()
}

/// Per field id of `collection`: `(rows waiting for a retry, rows whose
/// attempts ran out)`.
pub fn failure_counts(
    conn: &Connection,
    collection: &str,
) -> rusqlite::Result<Vec<(String, usize, usize)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT field_id, row_ids, attempts FROM collections_compute_failures
         WHERE collection = ?1 ORDER BY field_id",
    )?;
    let mut out: Vec<(String, usize, usize)> = Vec::new();
    let rows = stmt.query_map([collection], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    for r in rows {
        let (field, ids, attempts) = r?;
        let n = serde_json::from_str::<Vec<String>>(&ids).map_or(0, |v| v.len());
        if out.last().is_none_or(|(f, _, _)| *f != field) {
            out.push((field, 0, 0));
        }
        let last = out.last_mut().expect("pushed");
        if attempts < MAX_COMPUTE_ATTEMPTS {
            last.1 += n;
        } else {
            last.2 += n;
        }
    }
    Ok(out)
}

// ---------- type changes ----------

/// What converting a field's rows did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Conversion {
    pub field: String,
    pub converted: usize,
    /// Values that don't fit the new type, kept aside (not lost).
    pub set_aside: usize,
    /// Values kept aside earlier that fit again and were put back.
    pub restored: usize,
    /// A few values set aside, `{id, value}`.
    pub samples: Vec<Value>,
}

impl Conversion {
    pub fn to_json(&self, collection_title: &str) -> Value {
        let mut v = json!({
            "field": self.field, "converted": self.converted,
            "set_aside": self.set_aside, "restored": self.restored,
        });
        if self.set_aside > 0 {
            v["detail"] = json!(format!(
                "{} {} had {} values it couldn't read as the new type; they are kept aside (a later change back puts them back)",
                self.set_aside,
                collection_title.to_lowercase(),
                self.field
            ));
            v["samples"] = json!(self.samples);
        }
        v
    }
}

/// Convert field `new`'s values (every row, deleted ones too) to its type
/// and options; what doesn't fit is moved to `collections_aside`. Values
/// kept aside earlier that fit now come back to rows that are empty there.
pub fn convert_field(
    tx: &Transaction<'_>,
    collection: &str,
    new: &Field,
    def_version: i64,
    now: i64,
    max_chars: usize,
) -> rusqlite::Result<Conversion> {
    let mut report = Conversion {
        field: new.name.clone(),
        ..Conversion::default()
    };
    // A ref resolves text by its collection's row ids and unique fields.
    let target = match (&new.kind, &new.collection) {
        (Kind::Ref, Some(c)) => latest_def(tx, c)?.map(|(_, d)| d),
        _ => None,
    };
    let convert = |v: &Value| -> rusqlite::Result<Result<Option<Value>, String>> {
        if new.kind != Kind::Ref {
            return Ok(model::convert(new, v, max_chars));
        }
        let Some(t) = &target else {
            return Ok(Err("no collection".into()));
        };
        let text = match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => return Ok(Err("not text".into())),
        };
        Ok(crate::refs::resolve_text(tx, t, &text)?
            .map(|id| Some(json!(id)))
            .ok_or_else(|| "no such row".to_owned()))
    };
    for mut r in all_rows(tx, collection, true)? {
        let Some(v) = r.values.get(&new.id).cloned() else {
            continue;
        };
        match convert(&v)? {
            Ok(Some(c)) => {
                if c != v {
                    report.converted += 1;
                }
                r.values.insert(new.id.clone(), c);
            }
            Ok(None) => {
                r.values.remove(&new.id);
            }
            Err(_) => {
                tx.execute(
                    "INSERT OR REPLACE INTO collections_aside (collection, row_id, field_id,
                     value_json, def_version, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![collection, r.id, new.id, v.to_string(), def_version, now],
                )?;
                r.values.remove(&new.id);
                report.set_aside += 1;
                if report.samples.len() < 5 {
                    report.samples.push(json!({ "id": r.id, "value": v }));
                }
            }
        }
        save_row_values(tx, collection, &r)?;
    }
    // Put back what fits again.
    let aside: Vec<(String, String)> = {
        let mut stmt = tx.prepare_cached(
            "SELECT row_id, value_json FROM collections_aside WHERE collection = ?1 AND field_id = ?2",
        )?;
        stmt.query_map(params![collection, new.id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    for (row_id, value_json) in aside {
        let v: Value = serde_json::from_str(&value_json).unwrap_or(Value::Null);
        let Ok(Some(c)) = convert(&v)? else {
            continue;
        };
        let Some(mut r) = row(tx, collection, &row_id)? else {
            continue;
        };
        if r.values.contains_key(&new.id) {
            continue;
        }
        r.values.insert(new.id.clone(), c);
        save_row_values(tx, collection, &r)?;
        tx.execute(
            "DELETE FROM collections_aside WHERE collection = ?1 AND row_id = ?2 AND field_id = ?3",
            params![collection, row_id, new.id],
        )?;
        report.restored += 1;
    }
    Ok(report)
}

/// Store a row's values without touching `updated_at` (a definition change
/// is not an edit of the row).
pub fn save_row_values(tx: &Connection, collection: &str, row: &Row) -> rusqlite::Result<()> {
    note_change(tx, collection, &row.id)?;
    tx.execute(
        "UPDATE collections_rows SET values_json = ?1 WHERE collection = ?2 AND id = ?3",
        params![
            Value::Object(row.values.clone()).to_string(),
            collection,
            row.id
        ],
    )?;
    Ok(())
}

/// How many values are kept aside per field id of `collection`.
pub fn aside_counts(conn: &Connection, collection: &str) -> rusqlite::Result<Vec<(String, i64)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT field_id, COUNT(*) FROM collections_aside WHERE collection = ?1 GROUP BY field_id",
    )?;
    stmt.query_map([collection], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
}

// ---------- edits ----------

/// Record an edit of rows: `(row id, state before or None for a new row,
/// state after)`. Returns its id.
pub fn record_edit(
    tx: &Transaction<'_>,
    collection: &str,
    note: &str,
    changes: &[(String, Option<Value>, Value)],
    now: i64,
) -> rusqlite::Result<String> {
    let rows: Vec<EditRow> = changes
        .iter()
        .map(|(id, b, a)| EditRow {
            collection: collection.to_owned(),
            id: id.clone(),
            before: b.clone(),
            after: a.clone(),
        })
        .collect();
    record_edit_rows(tx, collection, note, &rows, None, now)
}

/// One row of an edit: its collection, id and state before (`None`: made
/// by the edit) and after.
#[derive(Debug, Clone, PartialEq)]
pub struct EditRow {
    pub collection: String,
    pub id: String,
    pub before: Option<Value>,
    pub after: Value,
}

/// Record an edit of rows of one or more collections (`collection`: the
/// one it is listed under), with the client id of the call that made it.
/// Returns its id.
pub fn record_edit_rows(
    tx: &Connection,
    collection: &str,
    note: &str,
    rows: &[EditRow],
    client_id: Option<&str>,
    now: i64,
) -> rusqlite::Result<String> {
    let id = new_id("e");
    tx.execute(
        "INSERT INTO collections_edits (id, collection, note, count, created_at, client_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![id, collection, note, rows.len() as i64, now, client_id],
    )?;
    for r in rows {
        tx.execute(
            "INSERT OR REPLACE INTO collections_edit_rows (edit_id, row_id, before_json, after_json,
             collection) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                id,
                r.id,
                r.before.as_ref().map(Value::to_string),
                r.after.to_string(),
                (r.collection != collection).then_some(r.collection.as_str())
            ],
        )?;
    }
    Ok(id)
}

/// The edit an action call with client id `client_id` made.
pub fn edit_by_client(conn: &Connection, client_id: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT id FROM collections_edits WHERE client_id = ?1",
        [client_id],
        |r| r.get(0),
    )
    .optional()
}

/// An edit's `(collection, undone_at, rows)`.
#[allow(clippy::type_complexity)]
pub fn edit(
    conn: &Connection,
    id: &str,
) -> rusqlite::Result<Option<(String, Option<i64>, Vec<EditRow>)>> {
    let head: Option<(String, Option<i64>)> = conn
        .query_row(
            "SELECT collection, undone_at FROM collections_edits WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((collection, undone)) = head else {
        return Ok(None);
    };
    let mut stmt = conn.prepare_cached(
        "SELECT row_id, before_json, after_json, collection FROM collections_edit_rows
         WHERE edit_id = ?1 ORDER BY rowid",
    )?;
    let rows = stmt
        .query_map([id], |r| {
            let before: Option<String> = r.get(1)?;
            let after: String = r.get(2)?;
            let own: Option<String> = r.get(3)?;
            Ok(EditRow {
                collection: own.unwrap_or_else(|| collection.clone()),
                id: r.get::<_, String>(0)?,
                before: before.and_then(|b| serde_json::from_str(&b).ok()),
                after: serde_json::from_str(&after).unwrap_or(Value::Null),
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some((collection, undone, rows)))
}

/// `{id, note, count, created_at, undone}` of `collection`'s recent edits.
pub fn recent_edits(conn: &Connection, collection: &str) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, note, count, created_at, undone_at FROM collections_edits WHERE collection = ?1
         ORDER BY created_at DESC, rowid DESC LIMIT 10",
    )?;
    stmt.query_map([collection], |r| {
        Ok(json!({
            "id": r.get::<_, String>(0)?, "note": r.get::<_, String>(1)?,
            "count": r.get::<_, i64>(2)?,
            "created_at": pod_core::layouts::rfc3339(r.get(3)?),
            "undone": r.get::<_, Option<i64>>(4)?.is_some(),
        }))
    })?
    .collect()
}

// ---------- purge ----------

/// What a purge removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Purged {
    pub rows: usize,
    pub fields: usize,
    pub aside: usize,
    pub edits: usize,
    pub collections: usize,
}

/// Bytes counted for each kept item on top of its values (its keys and
/// timestamps), so many empty items add up too.
const ITEM_OVERHEAD: i64 = 64;

/// What deleted collections, deleted rows, values kept aside and the undo
/// records of edits take: `(kind, key, at, bytes)` per item, oldest first
/// (by time, then by when it was written).
/// `kind` is `c` (a deleted collection, `key` its name, with all its data),
/// `r` (a deleted row's rowid), `a` (an aside value's rowid) or `e` (an
/// edit's id).
fn retained(conn: &Connection) -> rusqlite::Result<Vec<(String, String, i64, i64)>> {
    let o = ITEM_OVERHEAD;
    let sql = format!(
        "SELECT kind, key, at, bytes FROM (
           SELECT 'c' AS kind, d.name AS key, d.deleted_at AS at, d.rowid AS seq, {o}
             + (SELECT COALESCE(SUM(LENGTH(values_json) + {o}), 0) FROM collections_rows
                WHERE collection = d.name)
             + (SELECT COALESCE(SUM(LENGTH(value_json) + {o}), 0) FROM collections_aside
                WHERE collection = d.name)
             + (SELECT COALESCE(SUM(COALESCE(LENGTH(er.before_json), 0) + LENGTH(er.after_json) + {o}), 0)
                FROM collections_edit_rows er JOIN collections_edits e ON e.id = er.edit_id
                WHERE e.collection = d.name) AS bytes
           FROM collections_deleted d
           UNION ALL
           SELECT 'r', CAST(rowid AS TEXT), deleted_at, rowid, LENGTH(values_json) + {o}
           FROM collections_rows WHERE deleted_at IS NOT NULL AND collection {LIVE}
           UNION ALL
           SELECT 'a', CAST(rowid AS TEXT), created_at, rowid, LENGTH(value_json) + {o}
           FROM collections_aside WHERE collection {LIVE}
           UNION ALL
           SELECT 'e', e.id, e.created_at, e.rowid, {o}
             + (SELECT COALESCE(SUM(COALESCE(LENGTH(before_json), 0) + LENGTH(after_json) + {o}), 0)
                FROM collections_edit_rows WHERE edit_id = e.id)
           FROM collections_edits e WHERE e.collection {LIVE}
         ) ORDER BY at, seq"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Keep what [`retained`] lists under `max_bytes`, removing the oldest
/// first, ahead of [`purge`]'s window: deleted collections and rows, values
/// kept aside and undo records are for undoing, and must not grow a pod's
/// storage past its caps (a pod that deletes and re-adds rows or
/// collections, or edits them over and over). Returns how many items went.
/// Blocking.
pub fn trim_retained(conn: &Connection, max_bytes: i64) -> rusqlite::Result<usize> {
    let items = retained(conn)?;
    let mut total: i64 = items.iter().map(|i| i.3).sum();
    let mut removed = 0;
    for (kind, key, _, bytes) in items {
        if total <= max_bytes {
            break;
        }
        match kind.as_str() {
            "c" => drop_collection(conn, &key)?,
            "r" => {
                conn.execute("DELETE FROM collections_rows WHERE rowid = ?1", [&key])?;
            }
            "a" => {
                conn.execute("DELETE FROM collections_aside WHERE rowid = ?1", [&key])?;
            }
            _ => {
                conn.execute(
                    "DELETE FROM collections_edit_rows WHERE edit_id = ?1",
                    [&key],
                )?;
                conn.execute("DELETE FROM collections_edits WHERE id = ?1", [&key])?;
            }
        }
        total -= bytes;
        removed += 1;
    }
    if removed > 0 {
        tracing::info!(removed, "kept collection data trimmed to the pod's cap");
    }
    Ok(removed)
}

/// Remove what has been gone longer than `window` seconds before `now`:
/// deleted rows, the data of removed fields (which then can't come back),
/// values kept aside, the undo records of edits and deleted collections.
/// Blocking.
pub fn purge(tx: &Transaction<'_>, now: i64, window: i64) -> rusqlite::Result<Purged> {
    let cutoff = now - window;
    let expired: Vec<String> = tx
        .prepare_cached("SELECT name FROM collections_deleted WHERE deleted_at <= ?1")?
        .query_map([cutoff], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for name in &expired {
        drop_collection(tx, name)?;
    }
    let mut out = Purged {
        collections: expired.len(),
        rows: tx.execute(
            "DELETE FROM collections_rows WHERE deleted_at IS NOT NULL AND deleted_at <= ?1",
            [cutoff],
        )?,
        aside: tx.execute(
            "DELETE FROM collections_aside WHERE created_at <= ?1",
            [cutoff],
        )?,
        ..Purged::default()
    };
    out.edits = tx.execute(
        "DELETE FROM collections_edit_rows WHERE edit_id IN
         (SELECT id FROM collections_edits WHERE created_at <= ?1)",
        [cutoff],
    )?;
    tx.execute(
        "DELETE FROM collections_edits WHERE created_at <= ?1",
        [cutoff],
    )?;
    // Alerts sent about rows that are gone.
    tx.execute(
        "DELETE FROM collections_alerts_sent WHERE NOT EXISTS (SELECT 1 FROM collections_rows r
         WHERE r.collection = collections_alerts_sent.collection
           AND r.id = collections_alerts_sent.row_id)",
        [],
    )?;
    // Older than any reminder still fires (`remind::LATE_SECS`).
    tx.execute(
        "DELETE FROM collections_reminders_sent WHERE sent_at <= ?1",
        [cutoff],
    )?;
    for (version, mut def) in all_defs(tx)? {
        let expired: Vec<String> = def
            .fields
            .iter()
            .filter(|f| !f.purged && f.removed_at.is_some_and(|t| t <= cutoff))
            .map(|f| f.id.clone())
            .collect();
        if expired.is_empty() {
            continue;
        }
        for mut r in all_rows(tx, &def.name, true)? {
            if expired.iter().any(|id| r.values.remove(id).is_some()) {
                save_row_values(tx, &def.name, &r)?;
            }
        }
        for f in def.fields.iter_mut().filter(|f| expired.contains(&f.id)) {
            f.purged = true;
        }
        // Rewrite the live version in place: purging isn't a change anyone
        // made, and older versions still restore without the data.
        tx.execute(
            "UPDATE collections_defs SET def_json = ?1 WHERE name = ?2 AND version = ?3",
            params![
                serde_json::to_string(&def).expect("serializes"),
                def.name,
                version
            ],
        )?;
        out.fields += expired.len();
    }
    Ok(out)
}

// ---------- staged edits ----------

/// How long a preview's edits are kept for its confirm token.
pub const STAGED_SECS: i64 = 3600;
/// Most previews a pod keeps at once (the oldest go first).
pub const MAX_STAGED: i64 = 5;

/// Keep a preview's `edits` (`[[at, edit], ...]`) under `token`, forgetting
/// expired previews and all but the newest [`MAX_STAGED`].
pub fn stage(
    conn: &Connection,
    token: &str,
    collection: &str,
    edits: &Value,
    note: &str,
    now: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM collections_staged WHERE created_at < ?1",
        params![now - STAGED_SECS],
    )?;
    conn.execute(
        "INSERT OR REPLACE INTO collections_staged (token, collection, edits_json, note, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![token, collection, edits.to_string(), note, now],
    )?;
    conn.execute(
        "DELETE FROM collections_staged WHERE token NOT IN
           (SELECT token FROM collections_staged ORDER BY created_at DESC, token LIMIT ?1)",
        params![MAX_STAGED],
    )?;
    Ok(())
}

/// The edits and note a live preview of `collection` kept under `token`.
pub fn staged(
    conn: &Connection,
    token: &str,
    collection: &str,
    now: i64,
) -> rusqlite::Result<Option<(Value, String)>> {
    let found = conn
        .query_row(
            "SELECT edits_json, note FROM collections_staged
             WHERE token = ?1 AND collection = ?2 AND created_at >= ?3",
            params![token, collection, now - STAGED_SECS],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;
    Ok(found.map(|(e, n)| (serde_json::from_str(&e).unwrap_or(Value::Null), n)))
}

/// Forget a preview once applied.
pub fn unstage(conn: &Connection, token: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM collections_staged WHERE token = ?1",
        params![token],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_answers_back_off_and_run_out() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(COMPUTE_FAILURES).unwrap();
        let rows = |ids: &[&str]| ids.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        record_compute_failure(&conn, "g", "f1", "gnocchi", &rows(&["r1"]), 0).unwrap();
        // Due after the first wait, not before.
        assert!(
            due_compute_failures(&conn, COMPUTE_RETRY_SECS - 1)
                .unwrap()
                .is_empty()
        );
        let due = due_compute_failures(&conn, COMPUTE_RETRY_SECS).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].row_ids, rows(&["r1"]));
        // Another failure adds its rows and doubles the wait.
        record_compute_failure(&conn, "g", "f1", "gnocchi", &rows(&["r1", "r2"]), 0).unwrap();
        assert!(
            due_compute_failures(&conn, 2 * COMPUTE_RETRY_SECS - 1)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            due_compute_failures(&conn, 2 * COMPUTE_RETRY_SECS).unwrap()[0].row_ids,
            rows(&["r1", "r2"])
        );
        assert_eq!(
            failure_counts(&conn, "g").unwrap(),
            vec![("f1".into(), 2, 0)]
        );
        // Out of attempts: never due, counted as given up.
        for _ in 2..MAX_COMPUTE_ATTEMPTS {
            record_compute_failure(&conn, "g", "f1", "gnocchi", &[], 0).unwrap();
        }
        assert!(due_compute_failures(&conn, i64::MAX).unwrap().is_empty());
        assert_eq!(
            failure_counts(&conn, "g").unwrap(),
            vec![("f1".into(), 0, 2)]
        );
        clear_field_failures(&conn, "g", "f1").unwrap();
        assert!(failure_counts(&conn, "g").unwrap().is_empty());
    }
}
