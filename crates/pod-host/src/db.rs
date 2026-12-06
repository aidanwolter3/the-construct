//! `host.db`: the pods this server hosts and the tokens that open them (D46).

use std::path::Path;
use std::sync::Mutex;

use pod_core::mcp::Access;
use pod_core::migrations::{self, Counter, Step};
use pod_core::util::now_secs;
use rusqlite::{Connection, OptionalExtension, params};

/// `host.db`'s steps, by name (decision `named-migrations`), recorded in
/// `schema_migrations` under the scope `host`. Add steps at the end; never
/// rename, edit or remove one: staging has run them.
const MIGRATIONS: &[Step] = &[
    // 1 (D46): pods and their credentials. `kind` leaves room for
    // self-service pods; a credential `kind` other than `pod_token` (a
    // passkey, an OAuth login) can come later.
    Step::sql(
        "pods_and_credentials",
        "CREATE TABLE pods (
         id         TEXT PRIMARY KEY NOT NULL,
         name       TEXT NOT NULL UNIQUE,
         kind       TEXT NOT NULL CHECK (kind IN ('admin', 'temporary')),
         created_at INTEGER NOT NULL,
         expires_at INTEGER
     );
     CREATE TABLE credentials (
         token_hash TEXT PRIMARY KEY NOT NULL,
         pod_id     TEXT NOT NULL REFERENCES pods(id),
         kind       TEXT NOT NULL CHECK (kind IN ('pod_token')),
         created_at INTEGER NOT NULL
     );
     CREATE INDEX credentials_pod ON credentials(pod_id);",
    ),
    // 2 (D52): when each pod next wants its notification polls run (NULL:
    // nothing to poll), so the scheduler opens only pods that need it; and
    // server-wide secrets (the Web Push VAPID key when none is configured).
    Step::sql(
        "wake_times_and_host_secrets",
        "ALTER TABLE pods ADD COLUMN next_wake_at INTEGER;
     CREATE TABLE host_secrets (
         key   TEXT PRIMARY KEY NOT NULL,
         value TEXT NOT NULL
     );",
    ),
    // 3 (decision `mcp-connector`): a second credential kind, `mcp`: what
    // Claude holds after the OAuth flow (or `server pods mcp`), good only for
    // its pod's `/v1/mcp`; `label` says whose it is. SQLite can't change a
    // CHECK, so the table is rebuilt. `oauth_clients` are the dynamically
    // registered OAuth clients (RFC 7591) and `oauth_codes` the pending
    // authorization codes (hashed, single use, minutes long).
    Step::sql(
        "mcp_credentials_and_oauth",
        "CREATE TABLE credentials_v3 (
         token_hash TEXT PRIMARY KEY NOT NULL,
         pod_id     TEXT NOT NULL REFERENCES pods(id),
         kind       TEXT NOT NULL CHECK (kind IN ('pod_token', 'mcp')),
         created_at INTEGER NOT NULL,
         label      TEXT
     );
     INSERT INTO credentials_v3 (token_hash, pod_id, kind, created_at)
         SELECT token_hash, pod_id, kind, created_at FROM credentials;
     DROP TABLE credentials;
     ALTER TABLE credentials_v3 RENAME TO credentials;
     CREATE INDEX credentials_pod ON credentials(pod_id);
     CREATE TABLE oauth_clients (
         client_id     TEXT PRIMARY KEY NOT NULL,
         name          TEXT NOT NULL,
         redirect_uris TEXT NOT NULL,
         created_at    INTEGER NOT NULL
     );
     CREATE TABLE oauth_codes (
         code_hash    TEXT PRIMARY KEY NOT NULL,
         client_id    TEXT NOT NULL,
         pod_id       TEXT NOT NULL,
         redirect_uri TEXT NOT NULL,
         challenge    TEXT NOT NULL,
         expires_at   INTEGER NOT NULL
     );",
    ),
    // 4 (decision `sharing`): the shelf. Owner handles (unique on the
    // server), publications (`link` is the share link; one live
    // publication per name) and the objects of their current versions,
    // the only objects other pods can read.
    Step::sql(
        "sharing",
        "CREATE TABLE handles (
         pod_id     TEXT PRIMARY KEY NOT NULL REFERENCES pods(id),
         handle     TEXT NOT NULL UNIQUE,
         created_at INTEGER NOT NULL
     );
     CREATE TABLE publications (
         link        TEXT PRIMARY KEY NOT NULL,
         name        TEXT NOT NULL,
         owner_pod   TEXT NOT NULL REFERENCES pods(id),
         source      TEXT NOT NULL,
         visibility  TEXT NOT NULL CHECK (visibility IN ('link', 'public')),
         version     INTEGER NOT NULL,
         root        TEXT NOT NULL,
         interface   TEXT NOT NULL,
         approved    TEXT NOT NULL,
         keep_shared INTEGER NOT NULL DEFAULT 0,
         pending     TEXT,
         created_at  INTEGER NOT NULL,
         updated_at  INTEGER NOT NULL,
         revoked_at  INTEGER
     );
     CREATE UNIQUE INDEX publications_live_name ON publications(name) WHERE revoked_at IS NULL;
     CREATE INDEX publications_owner ON publications(owner_pod);
     CREATE TABLE shelf_objects (
         hash     TEXT PRIMARY KEY NOT NULL,
         bytes    BLOB NOT NULL,
         features TEXT NOT NULL DEFAULT '',
         size     INTEGER NOT NULL
     );
     CREATE TABLE publication_objects (
         link TEXT NOT NULL REFERENCES publications(link),
         hash TEXT NOT NULL,
         PRIMARY KEY (link, hash)
     );",
    ),
    // 5: who asked for a temporary pod (client address, the caller's own
    // `X-Construct-Client` label, its User-Agent), so an operator can tell
    // their own sessions and CI from someone else's.
    Step::sql(
        "pod_creators",
        "ALTER TABLE pods ADD COLUMN created_by TEXT;",
    ),
    // 6 (decision `web-client`): a third credential kind, `web`: a browser's
    // cookie, made when the pod code was typed on the web page, standing for
    // an ordinary (expiring) session of its pod. The CHECK changes, so the
    // table is rebuilt with every row kept, as in step 3.
    Step::sql(
        "web_credentials",
        "CREATE TABLE credentials_v6 (
         token_hash TEXT PRIMARY KEY NOT NULL,
         pod_id     TEXT NOT NULL REFERENCES pods(id),
         kind       TEXT NOT NULL CHECK (kind IN ('pod_token', 'mcp', 'web')),
         created_at INTEGER NOT NULL,
         label      TEXT
     );
     INSERT INTO credentials_v6 (token_hash, pod_id, kind, created_at, label)
         SELECT token_hash, pod_id, kind, created_at, label FROM credentials;
     DROP TABLE credentials;
     ALTER TABLE credentials_v6 RENAME TO credentials;
     CREATE INDEX credentials_pod ON credentials(pod_id);",
    ),
    // 7 (decision `public-web-links`): public copies, a layout and the
    // Collections rows it shows, for anyone with the link (`/s/<link>`).
    // A revoked copy keeps its row (the owner's list says so) without its
    // copy.
    Step::sql(
        "public_copies",
        "CREATE TABLE public_copies (
         link       TEXT PRIMARY KEY NOT NULL,
         owner_pod  TEXT NOT NULL REFERENCES pods(id),
         layout     TEXT NOT NULL,
         rows       TEXT NOT NULL,
         title      TEXT NOT NULL,
         copy       TEXT NOT NULL,
         created_at INTEGER NOT NULL,
         updated_at INTEGER NOT NULL,
         revoked_at INTEGER
     );
     CREATE INDEX public_copies_owner ON public_copies(owner_pod);",
    ),
    // 8 (decision `public-links-share-the-closure`): a public copy's
    // chosen short path, `/<handle>/<slug>`, one live per pod and slug.
    Step::sql(
        "public_copies_slug",
        "ALTER TABLE public_copies ADD COLUMN slug TEXT;
     CREATE UNIQUE INDEX public_copies_live_slug ON public_copies(owner_pod, slug)
         WHERE slug IS NOT NULL AND revoked_at IS NULL;",
    ),
    // 9 (decision `ical-feeds`): calendar feeds' text, rendered by their pod
    // and answered at `/ical/<token>.ics`. A revoked feed keeps its row
    // without its text, so its token never answers again.
    Step::sql(
        "calendar_feeds",
        "CREATE TABLE calendar_feeds (
         token      TEXT PRIMARY KEY NOT NULL,
         owner_pod  TEXT NOT NULL REFERENCES pods(id),
         name       TEXT NOT NULL,
         ics        TEXT NOT NULL,
         created_at INTEGER NOT NULL,
         updated_at INTEGER NOT NULL,
         revoked_at INTEGER
     );
     CREATE INDEX calendar_feeds_owner ON calendar_feeds(owner_pod);",
    ),
    // 10 (issue #446): a revoked public copy keeps neither its title nor
    // the rows it asked for, only that it was revoked.
    Step::sql(
        "public_copies_revoked_forget",
        "UPDATE public_copies SET title = '', rows = '[]' WHERE revoked_at IS NOT NULL;",
    ),
    // 11 (decision `connected-apps`): when each MCP credential was last
    // used (one unused for `MCP_IDLE_SECS` stops working and is swept) and
    // the host its OAuth redirect went to, for Settings' Connected apps.
    // Existing credentials count as used now, so none expires at once.
    Step::sql(
        "mcp_credential_use",
        "ALTER TABLE credentials ADD COLUMN last_used_at INTEGER;
     ALTER TABLE credentials ADD COLUMN redirect_host TEXT;
     UPDATE credentials SET last_used_at = CAST(strftime('%s', 'now') AS INTEGER)
         WHERE kind = 'mcp';",
    ),
    // 12: a browser's (`web`) credential expires with its session; rows
    // from before get the default lifetime from their creation.
    Step::sql(
        "web_credential_expiry",
        "ALTER TABLE credentials ADD COLUMN expires_at INTEGER;
     UPDATE credentials SET expires_at = created_at + 30 * 24 * 3600
         WHERE kind = 'web';",
    ),
    // 13 (decision `link-tokens-hashed`): share, public and calendar tokens
    // are kept as their SHA-256, so a backup holds no working link. The
    // links already given out keep working: lookups hash what they are
    // given.
    Step::rust("hash_link_tokens", hash_link_tokens),
    // 14 (decision `mcp-access-levels`, issue #438): each MCP credential's
    // access, read, edit or outward, chosen when it connects (carried on its
    // authorization code) and changed in Connected apps. Existing ones get
    // edit: the owner raises one to outward deliberately.
    Step::sql(
        "mcp_access",
        "ALTER TABLE credentials ADD COLUMN access TEXT;
     UPDATE credentials SET access = 'edit' WHERE kind = 'mcp';
     ALTER TABLE oauth_codes ADD COLUMN access TEXT;",
    ),
    // 15 (decision `mcp-grants`): an MCP credential's grant, a narrower
    // scope on top of its access (the tools, rows and names an unattended
    // job may touch), as JSON; none: no grant. Set with `server pods mcp
    // --grant`, kept when Connected apps changes the access.
    Step::sql(
        "mcp_grants",
        "ALTER TABLE credentials ADD COLUMN grant_json TEXT;",
    ),
    // 16 (decision `monthly-paid-use`): the model calls every pod made on
    // the server's key, by UTC month ([`pod_core::paid_use`]).
    Step::sql(
        "paid_use",
        "CREATE TABLE paid_use (
         month    TEXT NOT NULL,
         kind     TEXT NOT NULL,
         n        INTEGER NOT NULL,
         first_at INTEGER NOT NULL,
         PRIMARY KEY (month, kind)
     ) WITHOUT ROWID;",
    ),
    // 17 (decision `mcp-call-log`): no two of a pod's MCP credentials share
    // a label, since the pod's call log and `undo_background` tell them apart
    // by it and a client picks its own name when it registers. The oldest
    // keeps its name; later ones become "Claude (2)", "Claude (3)".
    Step::rust("mcp_labels_unique", unique_mcp_labels),
    // 18 (decision `public-link-embeds`): the sites whose pages may frame a
    // public link's page (`?embed=1`), as a JSON list of origins; none: any
    // site's.
    Step::sql(
        "public_copies_embed_origins",
        "ALTER TABLE public_copies ADD COLUMN embed_origins TEXT;",
    ),
];

/// The longest label part kept before a " (n)" suffix, so that a label stays
/// within what the pod's call log keeps of it (80 characters).
const MCP_LABEL_BASE_CHARS: usize = 72;

/// `wanted` as a label none of `taken` has (compared without case): itself,
/// cleaned and shortened, else with the first free " (n)" from 2.
fn unique_label(wanted: &str, taken: &[String]) -> String {
    let clean: String = wanted
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let base: String = clean.trim().chars().take(MCP_LABEL_BASE_CHARS).collect();
    let base = match base.trim() {
        "" => "An MCP client".to_owned(),
        b => b.to_owned(),
    };
    let free = |l: &str| {
        let l = l.to_lowercase();
        !taken.iter().any(|t| t.trim().to_lowercase() == l)
    };
    if free(&base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base} ({n})"))
        .find(|l| free(l))
        .unwrap_or(base)
}

/// The labels of pod `pod_id`'s MCP credentials.
fn mcp_labels(conn: &Connection, pod_id: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT COALESCE(label, '') FROM credentials WHERE pod_id = ?1 AND kind = 'mcp'",
    )?;
    stmt.query_map([pod_id], |r| r.get(0))?.collect()
}

pub(crate) fn unique_mcp_labels(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    let rows: Vec<(String, String, String)> = {
        let mut stmt = tx.prepare(
            "SELECT token_hash, pod_id, COALESCE(label, '') FROM credentials
             WHERE kind = 'mcp' ORDER BY pod_id, created_at, token_hash",
        )?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut pod = String::new();
    let mut taken: Vec<String> = Vec::new();
    for (hash, pod_id, label) in rows {
        if pod_id != pod {
            pod.clone_from(&pod_id);
            taken.clear();
        }
        let unique = unique_label(&label, &taken);
        if unique != label {
            tx.execute(
                "UPDATE credentials SET label = ?2 WHERE token_hash = ?1",
                params![hash, unique],
            )?;
        }
        taken.push(unique);
    }
    Ok(())
}

pub(crate) fn hash_link_tokens(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    use pod_core::construct::share::{is_token_id, token_id};
    // `publication_objects` points at `publications(link)`: both change in
    // this transaction.
    tx.pragma_update(None, "defer_foreign_keys", true)?;
    for (table, column) in [
        ("publications", "link"),
        ("publication_objects", "link"),
        ("public_copies", "link"),
        ("calendar_feeds", "token"),
    ] {
        let mut ids = std::collections::BTreeSet::new();
        {
            let mut stmt = tx.prepare(&format!("SELECT DISTINCT {column} FROM {table}"))?;
            for r in stmt.query_map([], |r| r.get::<_, String>(0))? {
                ids.insert(r?);
            }
        }
        for old in ids.into_iter().filter(|t| !is_token_id(t)) {
            tx.execute(
                &format!("UPDATE {table} SET {column} = ?2 WHERE {column} = ?1"),
                params![old, token_id(&old)],
            )?;
        }
    }
    Ok(())
}

/// An MCP credential unused this long stops working (decision
/// `connected-apps`): 90 days.
pub const MCP_IDLE_SECS: i64 = 90 * 24 * 3600;
/// How stale `last_used_at` may get before a use records it again, so a
/// busy connection doesn't write on every request.
const LAST_USED_EVERY_SECS: i64 = 3600;
/// How many characters of a credential's hash name it in Connected apps.
pub const CONNECTED_APP_ID_LEN: usize = 16;

/// One MCP credential as Settings' Connected apps shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectedApp {
    /// The first [`CONNECTED_APP_ID_LEN`] characters of its hash.
    pub id: String,
    /// The name its client gave itself (or the CLI's label).
    pub label: String,
    /// Where the OAuth flow sent its code; `None` for a credential made with
    /// `server pods mcp`.
    pub redirect_host: Option<String>,
    pub created_at: i64,
    pub last_used_at: i64,
    /// What it may do (decision `mcp-access-levels`).
    pub access: Access,
    /// Its narrower scope, if it has one (decision `mcp-grants`).
    pub grant: Option<pod_core::grant::Grant>,
}

/// What a credential is for (`credentials.kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialKind {
    /// The pod's own token (D46): every route of the pod.
    PodToken,
    /// Claude's (decision `mcp-connector`): only the pod's `/v1/mcp`.
    Mcp,
    /// A browser's (decision `web-client`): its session cookie, which the
    /// host turns into the pod session it stands for; never `/v1/mcp`.
    Web,
}

impl CredentialKind {
    /// `None` for a kind this build doesn't know: it is no credential, never
    /// the most privileged one.
    fn parse(s: &str) -> Option<Self> {
        match s {
            "pod_token" => Some(CredentialKind::PodToken),
            "mcp" => Some(CredentialKind::Mcp),
            "web" => Some(CredentialKind::Web),
            _ => None,
        }
    }
}

/// A registered OAuth client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthClient {
    pub client_id: String,
    pub name: String,
    pub redirect_uris: Vec<String>,
}

/// A pending authorization code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthCode {
    pub client_id: String,
    pub pod_id: String,
    pub redirect_uri: String,
    pub challenge: String,
    /// The access the owner chose for the MCP credential it becomes
    /// (decision `mcp-access-levels`).
    pub access: Access,
}

/// Who a pod is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PodKind {
    /// Made by an admin (CLI); lives until deleted.
    Admin,
    /// Made by anyone on a server that allows it; deleted when it expires.
    Temporary,
}

impl PodKind {
    fn as_str(self) -> &'static str {
        match self {
            PodKind::Admin => "admin",
            PodKind::Temporary => "temporary",
        }
    }

    fn parse(s: &str) -> PodKind {
        if s == "temporary" {
            PodKind::Temporary
        } else {
            PodKind::Admin
        }
    }
}

/// A row of `pods`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodRow {
    pub id: String,
    pub name: String,
    pub kind: PodKind,
    pub created_at: i64,
    pub expires_at: Option<i64>,
}

/// The host's own database (one connection; every call is short).
/// The server's ledger of paid use: every pod's model calls (decision
/// `monthly-paid-use`).
impl pod_core::paid_use::ServerLedger for HostStore {
    fn add(&self, month: &str, kind: &str, n: u64, now: i64) {
        if let Err(e) = self.add_paid_use(month, kind, n, now) {
            tracing::warn!(error = %e, kind, "paid use: the server's count failed");
        }
    }

    fn month(&self, month: &str) -> Option<pod_core::paid_use::Month> {
        self.paid_use_month(month)
            .inspect_err(|e| tracing::warn!(error = %e, "paid use: the server's month failed"))
            .ok()
    }
}

pub struct HostStore {
    conn: Mutex<Connection>,
}

impl HostStore {
    /// Open (creating if needed, mode 0600) `host.db`.
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        pod_core::util::private_db_file(path).map_err(|e| {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(1),
                Some(format!(
                    "making {} private (mode 0600): {e}",
                    path.display()
                )),
            )
        })?;
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> rusqlite::Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> rusqlite::Result<Self> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        migrations::run(
            &mut conn,
            "host",
            MIGRATIONS,
            Counter::UserVersion,
            MIGRATIONS.len(),
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub(crate) fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record a pod and its token in one transaction.
    pub fn insert_pod(&self, pod: &PodRow, token_hash: &str) -> rusqlite::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO pods (id, name, kind, created_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                pod.id,
                pod.name,
                pod.kind.as_str(),
                pod.created_at,
                pod.expires_at
            ],
        )?;
        tx.execute(
            "INSERT INTO credentials (token_hash, pod_id, kind, created_at)
             VALUES (?1, ?2, 'pod_token', ?3)",
            params![token_hash, pod.id, now_secs()],
        )?;
        tx.commit()
    }

    /// The live pod a pod token's hash opens (not expired). An MCP
    /// credential opens nothing here: see [`Self::credential`].
    pub fn pod_for_token(&self, token_hash: &str) -> rusqlite::Result<Option<String>> {
        Ok(self
            .credential(token_hash)?
            .filter(|(_, k)| *k == CredentialKind::PodToken)
            .map(|(id, _)| id))
    }

    /// The live pod a credential's hash belongs to, and its kind. An MCP
    /// credential unused for [`MCP_IDLE_SECS`] is no credential; a use of
    /// one records when (at most every [`LAST_USED_EVERY_SECS`]).
    pub fn credential(
        &self,
        token_hash: &str,
    ) -> rusqlite::Result<Option<(String, CredentialKind)>> {
        let now = now_secs();
        let conn = self.conn();
        let found = conn
            .query_row(
                "SELECT p.id, c.kind, COALESCE(c.last_used_at, c.created_at), c.expires_at
                 FROM credentials c JOIN pods p ON p.id = c.pod_id
                 WHERE c.token_hash = ?1 AND (p.expires_at IS NULL OR p.expires_at > ?2)",
                params![token_hash, now],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        CredentialKind::parse(&r.get::<_, String>(1)?),
                        r.get::<_, i64>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                    ))
                },
            )
            .optional()?;
        let Some((pod, Some(kind), used, expires)) = found else {
            return Ok(None);
        };
        // A browser's credential lives as long as its session; one with no
        // expiry recorded is not trusted.
        if kind == CredentialKind::Web && expires.is_none_or(|e| e <= now) {
            return Ok(None);
        }
        if kind == CredentialKind::Mcp {
            if used <= now - MCP_IDLE_SECS {
                return Ok(None);
            }
            if used <= now - LAST_USED_EVERY_SECS {
                conn.execute(
                    "UPDATE credentials SET last_used_at = ?2 WHERE token_hash = ?1",
                    params![token_hash, now],
                )?;
            }
        }
        Ok(Some((pod, kind)))
    }

    /// The access of the MCP credential with hash `token_hash` (decision
    /// `mcp-access-levels`); [`Access::Read`] when it has none recorded or
    /// one this build doesn't know, never more.
    pub fn mcp_access(&self, token_hash: &str) -> rusqlite::Result<Access> {
        let found: Option<Option<String>> = self
            .conn()
            .query_row(
                "SELECT access FROM credentials WHERE token_hash = ?1 AND kind = 'mcp'",
                [token_hash],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.flatten().map_or(Access::Read, |a| Access::parse(&a)))
    }

    /// The label of the MCP credential with hash `token_hash` (what Settings,
    /// Connected apps calls it): the name the pod's call log records it by
    /// (decision `mcp-call-log`). Empty when it has none.
    pub fn mcp_label(&self, token_hash: &str) -> rusqlite::Result<String> {
        let found: Option<Option<String>> = self
            .conn()
            .query_row(
                "SELECT label FROM credentials WHERE token_hash = ?1 AND kind = 'mcp'",
                [token_hash],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.flatten().unwrap_or_default())
    }

    /// The grant of the MCP credential with hash `token_hash` (decision
    /// `mcp-grants`); `None`: it has none. One that no longer parses allows
    /// nothing ([`pod_core::grant::Grant::nothing`]), never more.
    pub fn mcp_grant(&self, token_hash: &str) -> rusqlite::Result<Option<pod_core::grant::Grant>> {
        let found: Option<Option<String>> = self
            .conn()
            .query_row(
                "SELECT grant_json FROM credentials WHERE token_hash = ?1 AND kind = 'mcp'",
                [token_hash],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.flatten().map(|j| {
            serde_json::from_str(&j)
                .ok()
                .and_then(|v| pod_core::grant::Grant::from_json(&v).ok())
                .unwrap_or_else(pod_core::grant::Grant::nothing)
        }))
    }

    /// Set (or clear) the grant of the MCP credential with hash
    /// `token_hash`.
    pub fn set_mcp_grant(
        &self,
        token_hash: &str,
        grant: Option<&pod_core::grant::Grant>,
    ) -> rusqlite::Result<usize> {
        self.conn().execute(
            "UPDATE credentials SET grant_json = ?2 WHERE token_hash = ?1 AND kind = 'mcp'",
            params![token_hash, grant.map(|g| g.to_json().to_string())],
        )
    }

    /// Add an MCP credential to a pod.
    /// [`Self::insert_mcp_credential`], doing nothing when that credential
    /// already exists.
    pub fn insert_mcp_credential_if_missing(
        &self,
        pod_id: &str,
        token_hash: &str,
        label: &str,
        access: Access,
    ) -> rusqlite::Result<()> {
        let conn = self.conn();
        let label = unique_label(label, &mcp_labels(&conn, pod_id)?);
        // A local key that sat unused past the idle limit works again.
        conn.execute(
            "INSERT INTO credentials (token_hash, pod_id, kind, created_at, label, last_used_at, access)
             VALUES (?1, ?2, 'mcp', ?3, ?4, ?3, ?5)
             ON CONFLICT (token_hash) DO UPDATE SET last_used_at = excluded.last_used_at
             WHERE credentials.kind = 'mcp' AND credentials.pod_id = excluded.pod_id",
            params![token_hash, pod_id, now_secs(), label, access.id()],
        )?;
        Ok(())
    }

    /// Adds a browser's credential (decision `web-client`).
    /// It stops working `ttl_secs` from now and the sweeper then deletes it.
    pub fn insert_web_credential(
        &self,
        pod_id: &str,
        token_hash: &str,
        ttl_secs: i64,
    ) -> rusqlite::Result<()> {
        let now = now_secs();
        self.conn().execute(
            "INSERT INTO credentials (token_hash, pod_id, kind, created_at, expires_at)
             VALUES (?1, ?2, 'web', ?3, ?4)",
            params![token_hash, pod_id, now, now.saturating_add(ttl_secs)],
        )?;
        Ok(())
    }

    /// Delete browser credentials past their expiry; how many went.
    pub fn delete_expired_web(&self) -> rusqlite::Result<usize> {
        self.conn().execute(
            "DELETE FROM credentials WHERE kind = 'web'
             AND (expires_at IS NULL OR expires_at <= ?1)",
            [now_secs()],
        )
    }

    /// The hash of a pod's code (its `pod_token` credential, which is also
    /// the hash of the code's pinned session), if it has one.
    pub fn pod_token_hash(&self, pod_id: &str) -> rusqlite::Result<Option<String>> {
        use rusqlite::OptionalExtension;
        self.conn()
            .query_row(
                "SELECT token_hash FROM credentials WHERE pod_id = ?1 AND kind = 'pod_token'
                 ORDER BY created_at DESC LIMIT 1",
                [pod_id],
                |r| r.get(0),
            )
            .optional()
    }

    /// Forgets a browser's credential (it logged out); true if there was one.
    pub fn delete_web_credential(&self, token_hash: &str) -> rusqlite::Result<bool> {
        Ok(self.conn().execute(
            "DELETE FROM credentials WHERE token_hash = ?1 AND kind = 'web'",
            [token_hash],
        )? > 0)
    }

    /// Add an MCP credential to a pod: `label` says whose it is and
    /// `redirect_host` where its OAuth flow sent the code (none from the
    /// CLI). The label is made unique among the pod's MCP credentials
    /// ("Claude (2)"), since the pod's call log and `undo_background` tell
    /// credentials apart by it and an OAuth client names itself (decision
    /// `mcp-call-log`). The label it got.
    pub fn insert_mcp_credential(
        &self,
        pod_id: &str,
        token_hash: &str,
        label: &str,
        redirect_host: Option<&str>,
        access: Access,
    ) -> rusqlite::Result<String> {
        let conn = self.conn();
        let label = unique_label(label, &mcp_labels(&conn, pod_id)?);
        conn.execute(
            "INSERT INTO credentials
                 (token_hash, pod_id, kind, created_at, label, last_used_at, redirect_host, access)
             VALUES (?1, ?2, 'mcp', ?3, ?4, ?3, ?5, ?6)",
            params![
                token_hash,
                pod_id,
                now_secs(),
                label,
                redirect_host,
                access.id()
            ],
        )?;
        Ok(label)
    }

    /// A pod's working MCP credentials (not idle past [`MCP_IDLE_SECS`]),
    /// most recently used first, for Settings' Connected apps.
    pub fn connected_apps(&self, pod_id: &str) -> rusqlite::Result<Vec<ConnectedApp>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT substr(token_hash, 1, ?3), COALESCE(label, ''), redirect_host, created_at,
                    COALESCE(last_used_at, created_at) AS used, COALESCE(access, ''), grant_json
             FROM credentials WHERE pod_id = ?1 AND kind = 'mcp' AND used > ?2
             ORDER BY used DESC, created_at DESC",
        )?;
        stmt.query_map(
            params![
                pod_id,
                now_secs() - MCP_IDLE_SECS,
                CONNECTED_APP_ID_LEN as i64
            ],
            |r| {
                Ok(ConnectedApp {
                    id: r.get(0)?,
                    label: r.get(1)?,
                    redirect_host: r.get(2)?,
                    created_at: r.get(3)?,
                    last_used_at: r.get(4)?,
                    access: Access::parse(&r.get::<_, String>(5)?),
                    grant: r.get::<_, Option<String>>(6)?.map(|j| {
                        serde_json::from_str(&j)
                            .ok()
                            .and_then(|v| pod_core::grant::Grant::from_json(&v).ok())
                            .unwrap_or_else(pod_core::grant::Grant::nothing)
                    }),
                })
            },
        )?
        .collect()
    }

    /// Revoke one of a pod's MCP credentials by its Connected apps id; how
    /// many went (an id shorter than [`CONNECTED_APP_ID_LEN`] matches
    /// none).
    pub fn revoke_connected_app(&self, pod_id: &str, id: &str) -> rusqlite::Result<usize> {
        if id.len() != CONNECTED_APP_ID_LEN || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(0);
        }
        self.conn().execute(
            "DELETE FROM credentials WHERE pod_id = ?1 AND kind = 'mcp'
             AND substr(token_hash, 1, ?3) = ?2",
            params![pod_id, id, CONNECTED_APP_ID_LEN as i64],
        )
    }

    /// Set the access of one of a pod's MCP credentials by its Connected
    /// apps id; how many changed (0: no such credential).
    pub fn set_connected_app_access(
        &self,
        pod_id: &str,
        id: &str,
        access: Access,
    ) -> rusqlite::Result<usize> {
        if id.len() != CONNECTED_APP_ID_LEN || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(0);
        }
        self.conn().execute(
            "UPDATE credentials SET access = ?4 WHERE pod_id = ?1 AND kind = 'mcp'
             AND substr(token_hash, 1, ?3) = ?2",
            params![pod_id, id, CONNECTED_APP_ID_LEN as i64, access.id()],
        )
    }

    /// Delete MCP credentials unused for [`MCP_IDLE_SECS`]; how many went.
    pub fn delete_idle_mcp(&self) -> rusqlite::Result<usize> {
        self.conn().execute(
            "DELETE FROM credentials WHERE kind = 'mcp'
             AND COALESCE(last_used_at, created_at) <= ?1",
            [now_secs() - MCP_IDLE_SECS],
        )
    }

    /// Revoke every MCP credential of a pod; how many went. Its pending
    /// authorization codes go too, so none mints a credential afterwards.
    pub fn revoke_mcp(&self, pod_id: &str) -> rusqlite::Result<usize> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let n = tx.execute(
            "DELETE FROM credentials WHERE pod_id = ?1 AND kind = 'mcp'",
            [pod_id],
        )?;
        tx.execute("DELETE FROM oauth_codes WHERE pod_id = ?1", [pod_id])?;
        tx.commit()?;
        Ok(n)
    }

    /// `(label, created_at)` of a pod's MCP credentials (idle ones too,
    /// until the sweeper deletes them).
    pub fn mcp_credentials(&self, pod_id: &str) -> rusqlite::Result<Vec<(String, i64)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT COALESCE(label, ''), created_at FROM credentials
             WHERE pod_id = ?1 AND kind = 'mcp' ORDER BY created_at",
        )?;
        stmt.query_map([pod_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }

    /// Register an OAuth client.
    pub fn insert_client(&self, c: &OAuthClient) -> rusqlite::Result<()> {
        self.conn().execute(
            "INSERT INTO oauth_clients (client_id, name, redirect_uris, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                c.client_id,
                c.name,
                serde_json::to_string(&c.redirect_uris).unwrap_or_default(),
                now_secs()
            ],
        )?;
        Ok(())
    }

    pub fn client(&self, client_id: &str) -> rusqlite::Result<Option<OAuthClient>> {
        self.conn()
            .query_row(
                "SELECT client_id, name, redirect_uris FROM oauth_clients WHERE client_id = ?1",
                [client_id],
                |r| {
                    let uris: String = r.get(2)?;
                    Ok(OAuthClient {
                        client_id: r.get(0)?,
                        name: r.get(1)?,
                        redirect_uris: serde_json::from_str(&uris).unwrap_or_default(),
                    })
                },
            )
            .optional()
    }

    /// Store an authorization code (by hash) valid for `ttl_secs`.
    pub fn insert_code(
        &self,
        code_hash: &str,
        c: &OAuthCode,
        ttl_secs: i64,
    ) -> rusqlite::Result<()> {
        let now = now_secs();
        let conn = self.conn();
        conn.execute("DELETE FROM oauth_codes WHERE expires_at <= ?1", [now])?;
        conn.execute(
            "INSERT INTO oauth_codes
                 (code_hash, client_id, pod_id, redirect_uri, challenge, expires_at, access)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                code_hash,
                c.client_id,
                c.pod_id,
                c.redirect_uri,
                c.challenge,
                now + ttl_secs,
                c.access.id()
            ],
        )?;
        Ok(())
    }

    /// Take (and delete) a live authorization code: single use.
    pub fn take_code(&self, code_hash: &str) -> rusqlite::Result<Option<OAuthCode>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let found = tx
            .query_row(
                "SELECT client_id, pod_id, redirect_uri, challenge, COALESCE(access, '')
                 FROM oauth_codes WHERE code_hash = ?1 AND expires_at > ?2",
                params![code_hash, now_secs()],
                |r| {
                    Ok(OAuthCode {
                        client_id: r.get(0)?,
                        pod_id: r.get(1)?,
                        redirect_uri: r.get(2)?,
                        challenge: r.get(3)?,
                        access: Access::parse(&r.get::<_, String>(4)?),
                    })
                },
            )
            .optional()?;
        tx.execute("DELETE FROM oauth_codes WHERE code_hash = ?1", [code_hash])?;
        tx.commit()?;
        Ok(found)
    }

    fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PodRow> {
        Ok(PodRow {
            id: r.get(0)?,
            name: r.get(1)?,
            kind: PodKind::parse(&r.get::<_, String>(2)?),
            created_at: r.get(3)?,
            expires_at: r.get(4)?,
        })
    }

    /// A live pod by id.
    pub fn live_pod(&self, id: &str) -> rusqlite::Result<Option<PodRow>> {
        self.conn()
            .query_row(
                "SELECT id, name, kind, created_at, expires_at FROM pods
                 WHERE id = ?1 AND (expires_at IS NULL OR expires_at > ?2)",
                params![id, now_secs()],
                Self::row,
            )
            .optional()
    }

    pub fn pod_by_name(&self, name: &str) -> rusqlite::Result<Option<PodRow>> {
        self.conn()
            .query_row(
                "SELECT id, name, kind, created_at, expires_at FROM pods WHERE name = ?1",
                [name],
                Self::row,
            )
            .optional()
    }

    pub fn pods(&self) -> rusqlite::Result<Vec<PodRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, kind, created_at, expires_at FROM pods ORDER BY created_at, name",
        )?;
        stmt.query_map([], Self::row)?.collect()
    }

    /// Live temporary pods.
    pub fn live_temporary_count(&self) -> rusqlite::Result<i64> {
        self.conn().query_row(
            "SELECT COUNT(*) FROM pods WHERE kind = 'temporary'
             AND (expires_at IS NULL OR expires_at > ?1)",
            [now_secs()],
            |r| r.get(0),
        )
    }

    /// Add to the server's paid use (decision `monthly-paid-use`).
    pub fn add_paid_use(&self, month: &str, kind: &str, n: u64, now: i64) -> rusqlite::Result<()> {
        pod_core::paid_use::add_on(&self.conn(), month, kind, n, now)
    }

    /// The server's paid use in `month`.
    pub fn paid_use_month(&self, month: &str) -> rusqlite::Result<pod_core::paid_use::Month> {
        pod_core::paid_use::month_on(&self.conn(), month)
    }

    /// For monitoring (decision `server-monitoring`): live admin pods, live temporary
    /// pods, and the MCP credentials of live pods.
    pub fn monitoring_counts(&self) -> rusqlite::Result<(i64, i64, i64)> {
        let conn = self.conn();
        let live = "expires_at IS NULL OR expires_at > ?1";
        let (admin, temporary) = conn.query_row(
            &format!(
                "SELECT COALESCE(SUM(kind = 'admin'), 0), COALESCE(SUM(kind = 'temporary'), 0)
                 FROM pods WHERE {live}"
            ),
            [now_secs()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mcp = conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM credentials WHERE kind = 'mcp'
                 AND pod_id IN (SELECT id FROM pods WHERE {live})"
            ),
            [now_secs()],
            |r| r.get(0),
        )?;
        Ok((admin, temporary, mcp))
    }

    /// Replace a pod's token (rotation).
    pub fn replace_token(&self, pod_id: &str, token_hash: &str) -> rusqlite::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        // The pod token and the browsers it opened (decision `web-client`):
        // Claude's MCP credentials stay (revoke them in Settings, with
        // `server pods revoke-mcp`, or `server pods rotate --revoke-mcp`).
        tx.execute(
            "DELETE FROM credentials WHERE pod_id = ?1 AND kind IN ('pod_token', 'web')",
            [pod_id],
        )?;
        // And the authorization codes the old token approved (Claude's and
        // sites'), still to be redeemed: each would mint a new credential.
        tx.execute("DELETE FROM oauth_codes WHERE pod_id = ?1", [pod_id])?;
        tx.execute(
            "INSERT INTO credentials (token_hash, pod_id, kind, created_at)
             VALUES (?1, ?2, 'pod_token', ?3)",
            params![token_hash, pod_id, now_secs()],
        )?;
        tx.commit()
    }

    /// Record who asked for a pod (temporary pods: see `pod_host::PodCreator`).
    pub fn set_created_by(&self, pod_id: &str, created_by: &str) -> rusqlite::Result<()> {
        self.conn().execute(
            "UPDATE pods SET created_by = ?2 WHERE id = ?1",
            params![pod_id, created_by],
        )?;
        Ok(())
    }

    /// Who asked for a pod, when that was recorded.
    pub fn created_by(&self, pod_id: &str) -> rusqlite::Result<Option<String>> {
        Ok(self
            .conn()
            .query_row("SELECT created_by FROM pods WHERE id = ?1", [pod_id], |r| {
                r.get::<_, Option<String>>(0)
            })
            .optional()?
            .flatten())
    }

    /// Stop a pod now: its tokens go, and the sweeper removes it.
    pub fn expire_pod(&self, pod_id: &str) -> rusqlite::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM credentials WHERE pod_id = ?1", [pod_id])?;
        tx.execute("DELETE FROM oauth_codes WHERE pod_id = ?1", [pod_id])?;
        tx.execute(
            "UPDATE pods SET expires_at = ?2 WHERE id = ?1",
            params![pod_id, now_secs()],
        )?;
        tx.commit()
    }

    /// Pods past their expiry.
    pub fn expired_pods(&self) -> rusqlite::Result<Vec<PodRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, kind, created_at, expires_at FROM pods
             WHERE expires_at IS NOT NULL AND expires_at <= ?1",
        )?;
        stmt.query_map([now_secs()], Self::row)?.collect()
    }

    /// Record when pod `pod_id` next wants its polls run (`None`: never).
    pub fn set_next_wake(&self, pod_id: &str, at: Option<i64>) -> rusqlite::Result<()> {
        self.conn().execute(
            "UPDATE pods SET next_wake_at = ?2 WHERE id = ?1",
            params![pod_id, at],
        )?;
        Ok(())
    }

    /// Live pods whose polls are due at `now`.
    pub fn due_pods(&self, now: i64) -> rusqlite::Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id FROM pods WHERE next_wake_at IS NOT NULL AND next_wake_at <= ?1
             AND (expires_at IS NULL OR expires_at > ?1) ORDER BY next_wake_at",
        )?;
        stmt.query_map([now], |r| r.get(0))?.collect()
    }

    /// The server-wide secret `key`, made with `make` (and kept) on first use.
    pub fn secret_or(&self, key: &str, make: impl FnOnce() -> String) -> rusqlite::Result<String> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let found: Option<String> = tx
            .query_row(
                "SELECT value FROM host_secrets WHERE key = ?1",
                [key],
                |r| r.get(0),
            )
            .optional()?;
        let value = match found {
            Some(v) => v,
            None => {
                let v = make();
                tx.execute(
                    "INSERT INTO host_secrets (key, value) VALUES (?1, ?2)",
                    params![key, v],
                )?;
                v
            }
        };
        tx.commit()?;
        Ok(value)
    }

    /// Forget a pod (after its files are gone).
    pub fn delete_pod(&self, pod_id: &str) -> rusqlite::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM credentials WHERE pod_id = ?1", [pod_id])?;
        tx.execute("DELETE FROM oauth_codes WHERE pod_id = ?1", [pod_id])?;
        crate::shelf::forget_pod(&tx, pod_id)?;
        tx.execute("DELETE FROM pods WHERE id = ?1", [pod_id])?;
        tx.commit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pod(id: &str, kind: PodKind, expires_at: Option<i64>) -> PodRow {
        PodRow {
            id: id.into(),
            name: format!("n-{id}"),
            kind,
            created_at: now_secs(),
            expires_at,
        }
    }

    #[test]
    fn tokens_open_live_pods_only() {
        let s = HostStore::open_in_memory().unwrap();
        s.insert_pod(&pod("a", PodKind::Admin, None), "ha").unwrap();
        s.insert_pod(&pod("t", PodKind::Temporary, Some(now_secs() + 60)), "ht")
            .unwrap();
        s.insert_pod(&pod("old", PodKind::Temporary, Some(now_secs() - 1)), "ho")
            .unwrap();
        assert_eq!(s.pod_for_token("ha").unwrap().as_deref(), Some("a"));
        assert_eq!(s.pod_for_token("ht").unwrap().as_deref(), Some("t"));
        assert_eq!(s.pod_for_token("ho").unwrap(), None);
        assert_eq!(s.pod_for_token("nope").unwrap(), None);
        assert_eq!(s.live_temporary_count().unwrap(), 1);
        assert_eq!(
            s.expired_pods()
                .unwrap()
                .into_iter()
                .map(|p| p.id)
                .collect::<Vec<_>>(),
            ["old"]
        );
        s.replace_token("a", "ha2").unwrap();
        assert_eq!(s.pod_for_token("ha").unwrap(), None);
        assert_eq!(s.pod_for_token("ha2").unwrap().as_deref(), Some("a"));
        s.expire_pod("a").unwrap();
        assert_eq!(s.pod_for_token("ha2").unwrap(), None);
        assert!(s.live_pod("a").unwrap().is_none());
        s.delete_pod("a").unwrap();
        assert!(s.pod_by_name("n-a").unwrap().is_none());
    }

    #[test]
    fn mcp_labels_are_unique_in_a_pod() {
        let store = HostStore::open_in_memory().unwrap();
        for id in ["p1", "p2"] {
            let pod = PodRow {
                id: id.into(),
                name: id.into(),
                kind: PodKind::Admin,
                created_at: 1,
                expires_at: None,
            };
            store.insert_pod(&pod, &format!("tok-{id}")).unwrap();
        }
        let add = |pod: &str, hash: &str, label: &str| {
            store
                .insert_mcp_credential(pod, hash, label, None, Access::Edit)
                .unwrap()
        };
        assert_eq!(add("p1", "h1", "Claude"), "Claude");
        assert_eq!(add("p1", "h2", "Claude"), "Claude (2)");
        assert_eq!(add("p1", "h3", " claude "), "claude (3)");
        // Another pod's names don't count.
        assert_eq!(add("p2", "h4", "Claude"), "Claude");
        // A long name keeps its suffix within what the call log keeps.
        let long = "x".repeat(100);
        add("p1", "h5", &long);
        let again = add("p1", "h6", &long);
        assert!(
            again.ends_with(" (2)") && again.chars().count() <= 80,
            "{again}"
        );
        assert_eq!(add("p1", "h7", "\n"), "An MCP client");

        // Credentials from before keep the oldest's name and number the rest.
        let conn = store.conn();
        conn.execute(
            "UPDATE credentials SET label = 'Claude' WHERE kind = 'mcp'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE credentials SET created_at = 5 WHERE token_hash = 'h1'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE credentials SET created_at = 1 WHERE token_hash = 'h2'",
            [],
        )
        .unwrap();
        let tx =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Deferred)
                .unwrap();
        unique_mcp_labels(&tx).unwrap();
        tx.commit().unwrap();
        let label_of = |h: &str| -> String {
            conn.query_row(
                "SELECT label FROM credentials WHERE token_hash = ?1",
                [h],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(label_of("h2"), "Claude");
        assert_eq!(label_of("h4"), "Claude");
        let mut p1: Vec<String> = ["h1", "h3", "h5", "h6", "h7"].map(label_of).into();
        p1.sort();
        assert_eq!(
            p1,
            [
                "Claude (2)",
                "Claude (3)",
                "Claude (4)",
                "Claude (5)",
                "Claude (6)"
            ]
        );
    }

    #[test]
    fn mcp_credentials_end_when_idle_and_revoke_one_by_one() {
        let store = HostStore::open_in_memory().unwrap();
        let pod = PodRow {
            id: "p1".into(),
            name: "mine".into(),
            kind: PodKind::Admin,
            created_at: 1,
            expires_at: None,
        };
        store.insert_pod(&pod, "tok").unwrap();
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        store
            .insert_mcp_credential("p1", &a, "Claude", Some("claude.ai"), Access::Edit)
            .unwrap();
        store
            .insert_mcp_credential("p1", &b, "Other", None, Access::Edit)
            .unwrap();
        let apps = store.connected_apps("p1").unwrap();
        assert_eq!(apps.len(), 2);
        let first = apps.iter().find(|x| x.label == "Claude").unwrap();
        assert_eq!(first.id, "a".repeat(CONNECTED_APP_ID_LEN));
        assert_eq!(first.redirect_host.as_deref(), Some("claude.ai"));

        // Unused for the idle limit: no credential, not listed, swept.
        let old = now_secs() - MCP_IDLE_SECS - 1;
        store
            .conn()
            .execute(
                "UPDATE credentials SET last_used_at = ?2 WHERE token_hash = ?1",
                params![b, old],
            )
            .unwrap();
        assert_eq!(store.credential(&b).unwrap(), None);
        assert_eq!(store.connected_apps("p1").unwrap().len(), 1);
        assert_eq!(store.delete_idle_mcp().unwrap(), 1);

        // A use more than an hour after the last one records it.
        let stale = now_secs() - 2 * LAST_USED_EVERY_SECS;
        store
            .conn()
            .execute(
                "UPDATE credentials SET last_used_at = ?2 WHERE token_hash = ?1",
                params![a, stale],
            )
            .unwrap();
        assert!(store.credential(&a).unwrap().is_some());
        assert!(store.connected_apps("p1").unwrap()[0].last_used_at > stale);

        // Revoking needs the whole id, and only reaches its own pod's.
        assert_eq!(store.revoke_connected_app("p1", "a").unwrap(), 0);
        let id = "a".repeat(CONNECTED_APP_ID_LEN);
        assert_eq!(store.revoke_connected_app("p2", &id).unwrap(), 0);
        assert_eq!(store.revoke_connected_app("p1", &id).unwrap(), 1);
        assert_eq!(store.credential(&a).unwrap(), None);
        assert_eq!(store.pod_for_token("tok").unwrap().as_deref(), Some("p1"));
    }

    #[test]
    fn mcp_access_is_kept_changed_and_old_credentials_get_edit() {
        // A host.db from before access levels, with one MCP credential.
        let mut conn = Connection::open_in_memory().unwrap();
        let before = migrations::position(MIGRATIONS, "mcp_access").unwrap() - 1;
        migrations::run(&mut conn, "host", MIGRATIONS, Counter::UserVersion, before).unwrap();
        conn.execute(
            "INSERT INTO pods (id, name, kind, created_at) VALUES ('p1', 'mine', 'admin', 1)",
            [],
        )
        .unwrap();
        let old = "c".repeat(64);
        conn.execute(
            "INSERT INTO credentials (token_hash, pod_id, kind, created_at, last_used_at)
             VALUES (?1, 'p1', 'mcp', 1, ?2)",
            params![old, now_secs()],
        )
        .unwrap();
        let store = HostStore::init(conn).unwrap();
        assert_eq!(store.mcp_access(&old).unwrap(), Access::Edit);

        let new = "d".repeat(64);
        store
            .insert_mcp_credential("p1", &new, "Claude", None, Access::Read)
            .unwrap();
        assert_eq!(store.mcp_access(&new).unwrap(), Access::Read);
        let id = "d".repeat(CONNECTED_APP_ID_LEN);
        let listed = |s: &HostStore| {
            s.connected_apps("p1")
                .unwrap()
                .into_iter()
                .find(|a| a.id == id)
                .unwrap()
                .access
        };
        assert_eq!(listed(&store), Access::Read);
        // Raised from Connected apps; another pod's id changes nothing.
        assert_eq!(
            store
                .set_connected_app_access("p2", &id, Access::Outward)
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .set_connected_app_access("p1", &id, Access::Outward)
                .unwrap(),
            1
        );
        assert_eq!(store.mcp_access(&new).unwrap(), Access::Outward);
        assert_eq!(listed(&store), Access::Outward);
        // A value this build doesn't know is the narrowest, never more.
        store
            .conn()
            .execute(
                "UPDATE credentials SET access = 'admin' WHERE token_hash = ?1",
                [&new],
            )
            .unwrap();
        assert_eq!(store.mcp_access(&new).unwrap(), Access::Read);
        // A pod token has no MCP access at all.
        assert_eq!(store.mcp_access("nope").unwrap(), Access::Read);

        // The authorization code carries the owner's choice.
        let code = OAuthCode {
            client_id: "c".into(),
            pod_id: "p1".into(),
            redirect_uri: "https://claude.ai/cb".into(),
            challenge: "x".into(),
            access: Access::Outward,
        };
        store.insert_code("k1", &code, 300).unwrap();
        assert_eq!(store.take_code("k1").unwrap(), Some(code));
    }

    #[test]
    fn migration_3_keeps_pod_tokens_and_adds_mcp_credentials() {
        // A host.db as staging has it: migrations 1 and 2, one pod token.
        let conn = Connection::open_in_memory().unwrap();
        for step in &MIGRATIONS[..2] {
            let pod_core::migrations::Migration::Sql(sql) = step.run else {
                unreachable!()
            };
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", 2).unwrap();
        conn.execute(
            "INSERT INTO pods (id, name, kind, created_at) VALUES ('p1', 'mine', 'admin', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO credentials (token_hash, pod_id, kind, created_at) VALUES ('h1', 'p1', 'pod_token', 1)",
            [],
        )
        .unwrap();
        let store = HostStore::init(conn).unwrap();
        assert_eq!(store.pod_for_token("h1").unwrap().as_deref(), Some("p1"));
        store
            .insert_mcp_credential("p1", "m1", "Claude", None, Access::Edit)
            .unwrap();
        assert_eq!(
            store.credential("m1").unwrap(),
            Some(("p1".to_owned(), CredentialKind::Mcp))
        );
        assert_eq!(
            store.pod_for_token("m1").unwrap(),
            None,
            "an MCP credential is no pod token"
        );
        // Rotation replaces only the pod token.
        store.replace_token("p1", "h2").unwrap();
        assert_eq!(store.pod_for_token("h1").unwrap(), None);
        assert!(store.credential("m1").unwrap().is_some());
        assert_eq!(store.revoke_mcp("p1").unwrap(), 1);
        assert!(store.credential("m1").unwrap().is_none());
    }

    #[test]
    fn rotating_or_revoking_drops_the_pods_pending_codes() {
        let store = HostStore::open_in_memory().unwrap();
        store
            .insert_pod(&pod("p1", PodKind::Admin, None), "h1")
            .unwrap();
        let code = |pod: &str| OAuthCode {
            client_id: "c".into(),
            pod_id: pod.into(),
            redirect_uri: "https://claude.ai/cb".into(),
            challenge: "x".into(),
            access: Access::Edit,
        };
        for (hash, pod) in [("k1", "p1"), ("k2", "p1"), ("k3", "p2")] {
            store.insert_code(hash, &code(pod), 300).unwrap();
        }
        // Approved with the old token, redeemed after the rotation: refused.
        store.replace_token("p1", "h2").unwrap();
        assert!(store.take_code("k1").unwrap().is_none());
        // Another pod's code is untouched.
        assert!(store.take_code("k3").unwrap().is_some());
        store.insert_code("k4", &code("p1"), 300).unwrap();
        store.revoke_mcp("p1").unwrap();
        assert!(store.take_code("k4").unwrap().is_none());
        assert!(store.take_code("k2").unwrap().is_none());
    }

    #[test]
    fn an_unknown_credential_kind_is_no_kind() {
        assert_eq!(
            CredentialKind::parse("pod_token"),
            Some(CredentialKind::PodToken)
        );
        assert_eq!(CredentialKind::parse("mcp"), Some(CredentialKind::Mcp));
        assert_eq!(CredentialKind::parse("web"), Some(CredentialKind::Web));
        assert_eq!(CredentialKind::parse("superuser"), None);
        assert_eq!(CredentialKind::parse(""), None);
    }

    #[test]
    fn web_credentials_expire_and_are_swept() {
        let store = HostStore::init(Connection::open_in_memory().unwrap()).unwrap();
        store
            .insert_pod(
                &PodRow {
                    id: "p1".into(),
                    name: "mine".into(),
                    kind: PodKind::Admin,
                    created_at: 1,
                    expires_at: None,
                },
                "tok",
            )
            .unwrap();
        store.insert_web_credential("p1", "live", 3600).unwrap();
        store.insert_web_credential("p1", "old", -1).unwrap();
        assert_eq!(
            store.credential("live").unwrap(),
            Some(("p1".to_owned(), CredentialKind::Web))
        );
        assert_eq!(store.credential("old").unwrap(), None);
        assert_eq!(store.delete_expired_web().unwrap(), 1);
        assert!(store.credential("live").unwrap().is_some());
        assert_eq!(store.delete_expired_web().unwrap(), 0);
    }
}
