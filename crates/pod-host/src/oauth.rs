//! The host's OAuth 2.1 authorization server for Claude (decision
//! `mcp-connector`): how a user connects Claude to their pod.
//!
//! - `GET /.well-known/oauth-protected-resource[/v1/mcp]` (RFC 9728): the
//!   MCP resource and this server as its authorization server.
//! - `GET /.well-known/oauth-authorization-server` (RFC 8414).
//! - `POST /oauth/register` (RFC 7591): a public client (no secret) with its
//!   exact redirect URIs (`https://…`, or `http://localhost|127.0.0.1…`).
//! - `GET /oauth/authorize`: a page where the user types their pod code;
//!   `POST /oauth/authorize`: checks it (rate-limited like the code screen)
//!   and redirects back with a single-use code (PKCE S256 required, 5 min).
//! - `POST /oauth/token`: the code (with its verifier) for an access token:
//!   a new `mcp` credential of that pod (`cmcp_…`) with the access the user
//!   chose on the page (decision `mcp-access-levels`), good only for the pod's
//!   `/v1/mcp` until revoked (Settings' Connected apps, `server pods
//!   revoke-mcp`) or unused for 90 days (decision `connected-apps`).
//!
//! - A pre-registered client (`CONSTRUCT_OAUTH_CLIENT_ID`, `_SECRET`,
//!   `_REDIRECT_URIS`; decision `oauth-preregistered-client`) for MCP apps
//!   that ask for a client ID and secret instead of registering: it proves
//!   itself at the token endpoint with its secret (`client_secret_post` or
//!   `client_secret_basic`). The user still types the pod code.
//!
//! No refresh token is issued (MCP clients must not assume one): the
//! credential is revocable, reaches nothing but the MCP endpoint, and ends
//! once unused for [`crate::db::MCP_IDLE_SECS`].
//!
//! Anyone can register a client with any name, so the consent page shows
//! where the code goes, warns when that isn't a known MCP client host, and
//! request errors of other clients are a page here, not a redirect
//! (decision `connected-apps`).

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    Form, Json,
    extract::{Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use pod_core::json_error;
use pod_core::mcp::Access;
use pod_core::metrics;
use pod_core::session::session_hash;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::db::{OAuthClient, OAuthCode};
use crate::{Host, TOKEN_PREFIX, client_keys, peer, rate_limited};

/// The prefix of every MCP credential.
pub const MCP_TOKEN_PREFIX: &str = "cmcp_";
/// The path of the MCP endpoint (on every pod).
pub const MCP_PATH: &str = "/v1/mcp";
/// The one scope.
pub const SCOPE: &str = "mcp";
/// How long an authorization code lives.
pub const CODE_TTL_SECS: i64 = 300;
const MAX_REDIRECT_URIS: usize = 5;
const MAX_URI_LEN: usize = 2048;

/// The pre-registered client: set by the operator, never stored.
#[derive(Clone, PartialEq, Eq)]
pub struct StaticClient {
    pub client_id: String,
    pub secret: String,
    pub redirect_uris: Vec<String>,
}

impl std::fmt::Debug for StaticClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticClient")
            .field("client_id", &self.client_id)
            .field("secret", &"<redacted>")
            .field("redirect_uris", &self.redirect_uris)
            .finish()
    }
}

impl StaticClient {
    /// `CONSTRUCT_OAUTH_CLIENT_ID` and `CONSTRUCT_OAUTH_CLIENT_SECRET` (both,
    /// or no client) and `CONSTRUCT_OAUTH_CLIENT_REDIRECT_URIS`
    /// (comma-separated; may start empty: an unknown one is shown on the
    /// connect page so the operator can add it).
    pub fn from_env() -> Option<Self> {
        let var = |k: &str| {
            std::env::var(k)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let (client_id, secret) = match (
            var("CONSTRUCT_OAUTH_CLIENT_ID"),
            var("CONSTRUCT_OAUTH_CLIENT_SECRET"),
        ) {
            (Some(id), Some(secret)) => (id, secret),
            (None, None) => return None,
            _ => {
                tracing::warn!(
                    "set both CONSTRUCT_OAUTH_CLIENT_ID and CONSTRUCT_OAUTH_CLIENT_SECRET; \
                     the pre-registered OAuth client is off"
                );
                return None;
            }
        };
        let redirect_uris = var("CONSTRUCT_OAUTH_CLIENT_REDIRECT_URIS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(str::to_owned)
            .collect();
        Some(Self {
            client_id,
            secret,
            redirect_uris,
        })
    }

    fn as_client(&self) -> OAuthClient {
        OAuthClient {
            client_id: self.client_id.clone(),
            name: self.client_id.clone(),
            redirect_uris: self.redirect_uris.clone(),
        }
    }

    /// Compares hashes so the time taken doesn't reveal how much matched.
    fn secret_matches(&self, given: &str) -> bool {
        Sha256::digest(given.as_bytes()) == Sha256::digest(self.secret.as_bytes())
    }
}

/// A client by id: the pre-registered one, else a registered one.
/// `Err(())`: a store error.
async fn find_client(host: &Arc<Host>, client_id: &str) -> Result<Option<OAuthClient>, ()> {
    if let Some(sc) = &host.config.oauth_client
        && sc.client_id == client_id
    {
        return Ok(Some(sc.as_client()));
    }
    let lookup = client_id.to_owned();
    match host.blocking(move |h| h.store.client(&lookup)).await {
        Ok(Ok(c)) => Ok(c),
        _ => Err(()),
    }
}

/// `client_id` and `client_secret` from HTTP Basic (RFC 6749 §2.3.1).
fn basic_credentials(headers: &HeaderMap) -> Option<(String, String)> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let encoded = value
        .strip_prefix("Basic ")
        .or_else(|| value.strip_prefix("basic "))?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?;
    let decoded = String::from_utf8(decoded).ok()?;
    let (id, secret) = decoded.split_once(':')?;
    Some((form_decode(id), form_decode(secret)))
}

/// Basic credentials are form-encoded before base64 (RFC 6749 §2.3.1).
fn form_decode(s: &str) -> String {
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' => {
                match (
                    bytes.get(i + 1).and_then(|&b| hex(b)),
                    bytes.get(i + 2).and_then(|&b| hex(b)),
                ) {
                    (Some(hi), Some(lo)) => {
                        out.push(hi << 4 | lo);
                        i += 2;
                    }
                    _ => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The host's public base URL: `CONSTRUCT_PUBLIC_URL`, else from the
/// request (`https` behind Fly or with `X-Forwarded-Proto: https`).
pub fn base_url(host: &Host, headers: &HeaderMap) -> String {
    if let Some(u) = &host.config.public_url {
        return u.trim_end_matches('/').to_owned();
    }
    let name = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");
    let https = host.config.trust_fly_client_ip
        || headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|p| p.eq_ignore_ascii_case("https"));
    format!("{}://{name}", if https { "https" } else { "http" })
}

/// The 401 for `/v1/mcp` without a usable credential: where to find how to
/// get one (RFC 9728 §5.1).
pub fn mcp_unauthorized(host: &Host, headers: &HeaderMap) -> Response {
    let meta = format!(
        "{}/.well-known/oauth-protected-resource",
        base_url(host, headers)
    );
    let mut r = json_error(
        StatusCode::UNAUTHORIZED,
        json!({ "error": "unauthorized", "detail": "connect Claude to your pod first" }),
    );
    if let Ok(v) = HeaderValue::from_str(&format!(
        "Bearer resource_metadata=\"{meta}\", scope=\"{SCOPE}\""
    )) {
        r.headers_mut().insert(header::WWW_AUTHENTICATE, v);
    }
    r
}

pub(crate) async fn protected_resource(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
) -> Response {
    let base = base_url(&host, &headers);
    Json(json!({
        "resource": format!("{base}{MCP_PATH}"),
        "authorization_servers": [base],
        "scopes_supported": [SCOPE],
        "bearer_methods_supported": ["header"],
        "resource_name": "The Construct pod",
    }))
    .into_response()
}

pub(crate) async fn authorization_server(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
) -> Response {
    let base = base_url(&host, &headers);
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/oauth/authorize"),
        "token_endpoint": format!("{base}/oauth/token"),
        "registration_endpoint": format!("{base}/oauth/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": if host.config.oauth_client.is_some() {
            json!(["none", "client_secret_post", "client_secret_basic"])
        } else {
            json!(["none"])
        },
        "scopes_supported": [SCOPE],
        "authorization_response_iss_parameter_supported": true,
    }))
    .into_response()
}

/// The scheme and host (with any port, lowercased) of a redirect URI a
/// client may register: `https://…`, or plain HTTP to the local machine
/// (Claude Code's loopback); no fragment, no userinfo (`https://claude.ai@
/// evil.example/` would read as Claude's), no backslash (browsers read it as
/// `/`), no whitespace. `None`: not allowed.
fn redirect_host(u: &str) -> Option<(&'static str, String)> {
    if u.len() > MAX_URI_LEN
        || u.contains(['#', '\\'])
        || u.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let (scheme, rest) = if let Some(rest) = u.strip_prefix("https://") {
        ("https", rest)
    } else {
        ("http", u.strip_prefix("http://")?)
    };
    let authority = rest.split(['/', '?']).next().unwrap_or("");
    if authority.is_empty() || authority.contains(['@', '%']) {
        return None;
    }
    let name = match authority.rsplit_once(':') {
        Some((n, p)) if !n.ends_with(':') && p.bytes().all(|b| b.is_ascii_digit()) => {
            if p.is_empty() {
                return None;
            }
            n
        }
        _ => authority,
    };
    let host_ok = name == "[::1]"
        || (!name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.')));
    if !host_ok || (scheme == "http" && !is_loopback(name)) {
        return None;
    }
    Some((scheme, authority.to_ascii_lowercase()))
}

fn valid_redirect(u: &str) -> bool {
    redirect_host(u).is_some()
}

fn is_loopback(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "[::1]"
    )
}

/// Hosts known to run MCP clients: Claude on the web and its apps, and the
/// local machine (Claude Code and other local clients).
const KNOWN_CLIENT_DOMAINS: &[&str] = &["claude.ai", "claude.com"];

/// Whether a redirect host (as [`redirect_host`] gives it) belongs to a
/// known MCP client: [`KNOWN_CLIENT_DOMAINS`] or a subdomain, or loopback.
fn known_client_host(host: &str) -> bool {
    let name = match host.rsplit_once(':') {
        Some((n, p)) if !n.ends_with(':') && p.bytes().all(|b| b.is_ascii_digit()) => n,
        _ => host,
    };
    is_loopback(name)
        || KNOWN_CLIENT_DOMAINS
            .iter()
            .any(|d| name == *d || name.strip_suffix(d).is_some_and(|s| s.ends_with('.')))
}

/// Whether the authorization server may answer `client`'s request errors by
/// redirecting to `redirect_uri`: only for the operator's pre-registered
/// client or a known client host. Anyone can register a client, so for the
/// rest an error is a page here, and this server is no open redirect.
fn may_redirect_errors(host: &Host, client: &OAuthClient, redirect_uri: &str) -> bool {
    let preregistered = host
        .config
        .oauth_client
        .as_ref()
        .is_some_and(|sc| sc.client_id == client.client_id);
    preregistered || redirect_host(redirect_uri).is_some_and(|(_, h)| known_client_host(&h))
}

fn random_token(prefix: &str) -> String {
    let mut buf = [0u8; 32];
    getrandom::fill(&mut buf).expect("OS random number generator");
    format!("{prefix}{}", URL_SAFE_NO_PAD.encode(buf))
}

fn oauth_error(status: StatusCode, error: &str, description: &str) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "error": error, "error_description": description })),
    )
        .into_response()
}

/// `POST /oauth/register` (RFC 7591).
pub(crate) async fn register(State(host): State<Arc<Host>>, req: Request) -> Response {
    let keys = client_keys(req.headers(), peer(&req), host.config.trust_fly_client_ip);
    if !host.registrations.allow(&keys) {
        tracing::warn!("OAuth client registration rate-limited");
        metrics::inc(metrics::RATE_LIMITED, &[("limit", "oauth_register")]);
        return rate_limited();
    }
    // Clients are kept (a connector reuses its client id), so registrations
    // stop before they fill the volume every pod's data is on.
    if host.low_on_disk() {
        tracing::warn!("OAuth client registration refused: low disk space");
        return oauth_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "low disk space",
        );
    }
    let headers = req.headers().clone();
    let body = match axum::body::to_bytes(req.into_body(), 16 * 1024).await {
        Ok(b) => b,
        Err(_) => {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_client_metadata",
                "body too large",
            );
        }
    };
    let meta = match pod_core::parse_json_body(&headers, &body) {
        Ok(v) => v,
        Err(_) => {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_client_metadata",
                "expected JSON",
            );
        }
    };
    let uris: Vec<String> = meta["redirect_uris"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if uris.is_empty() || uris.len() > MAX_REDIRECT_URIS || !uris.iter().all(|u| valid_redirect(u))
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "1-5 redirect URIs, each https:// or http://localhost / 127.0.0.1, no fragment",
        );
    }
    let name: String = meta["client_name"]
        .as_str()
        .unwrap_or("An MCP client")
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(100)
        .collect();
    let client = OAuthClient {
        client_id: random_token("cc_"),
        name: if name.is_empty() {
            "An MCP client".into()
        } else {
            name
        },
        redirect_uris: uris,
    };
    let stored = client.clone();
    match host.blocking(move |h| h.store.insert_client(&stored)).await {
        Ok(Ok(())) => {}
        _ => {
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "store error",
            );
        }
    }
    tracing::info!(client = %client.name, "OAuth client registered");
    metrics::inc(metrics::CREDENTIALS_ISSUED, &[("kind", "oauth_client")]);
    (
        StatusCode::CREATED,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "client_id": client.client_id,
            "client_id_issued_at": pod_core::util::now_secs(),
            "client_name": client.name,
            "redirect_uris": client.redirect_uris,
            "grant_types": ["authorization_code"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
            "scope": SCOPE,
        })),
    )
        .into_response()
}

/// The checked parameters of an authorization request.
struct AuthRequest {
    client: OAuthClient,
    /// The pre-registered client or a known client host
    /// ([`may_redirect_errors`]): no warning on the page.
    trusted: bool,
    redirect_uri: String,
    challenge: String,
    state: Option<String>,
}

/// Check an authorization request. `Err(r)`: answer with `r` (an error page
/// when the redirect URI can't be trusted, else a redirect error).
async fn check_request(
    host: &Arc<Host>,
    headers: &HeaderMap,
    p: &HashMap<String, String>,
) -> Result<AuthRequest, Box<Response>> {
    let page_error = |msg: &str| {
        Box::new(page(
            None,
            &format!("This link can't connect to your pod: {msg}."),
            None,
        ))
    };
    let Some(client_id) = p.get("client_id").cloned() else {
        return Err(page_error("no client_id"));
    };
    let client = match find_client(host, &client_id).await {
        Ok(Some(c)) => c,
        Ok(None) => return Err(page_error("unknown client")),
        Err(()) => return Err(page_error("a server error")),
    };
    let redirect_uri = match p.get("redirect_uri") {
        Some(u) if client.redirect_uris.contains(u) => u.clone(),
        None if client.redirect_uris.len() == 1 => client.redirect_uris[0].clone(),
        Some(u)
            if host
                .config
                .oauth_client
                .as_ref()
                .is_some_and(|sc| sc.client_id == client_id) =>
        {
            tracing::warn!(redirect_uri = %u, "pre-registered OAuth client: redirect URI not allowed");
            return Err(page_error(&format!(
                "the redirect URI isn't registered. To allow it, add {u} to \
                 CONSTRUCT_OAUTH_CLIENT_REDIRECT_URIS"
            )));
        }
        _ => return Err(page_error("the redirect URI isn't registered")),
    };
    let state = p.get("state").cloned();
    let redirect_errors = may_redirect_errors(host, &client, &redirect_uri);
    let back = |error: &str| {
        if !redirect_errors {
            return page_error(&format!("the request is not valid ({error})"));
        }
        Box::new(redirect_with(
            &redirect_uri,
            &[("error", error)],
            state.as_deref(),
            &base_url(host, headers),
        ))
    };
    if p.get("response_type").map(String::as_str) != Some("code") {
        return Err(back("unsupported_response_type"));
    }
    let challenge = match (
        p.get("code_challenge"),
        p.get("code_challenge_method").map(String::as_str),
    ) {
        (Some(c), Some("S256")) if (43..=128).contains(&c.len()) => c.clone(),
        _ => return Err(back("invalid_request")),
    };
    if let Some(resource) = p.get("resource")
        && !resource_ok(host, headers, resource)
    {
        return Err(back("invalid_target"));
    }
    Ok(AuthRequest {
        client,
        trusted: redirect_errors,
        redirect_uri,
        challenge,
        state,
    })
}

/// RFC 8707: a `resource` must be this host's MCP endpoint (or the host).
fn resource_ok(host: &Host, headers: &HeaderMap, resource: &str) -> bool {
    let base = base_url(host, headers);
    let r = resource.trim_end_matches('/');
    r == base || r == format!("{base}{MCP_PATH}")
}

fn percent(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn redirect_with(
    uri: &str,
    params: &[(&str, &str)],
    state: Option<&str>,
    issuer: &str,
) -> Response {
    let mut q: Vec<String> = params
        .iter()
        .map(|(k, v)| format!("{k}={}", percent(v)))
        .collect();
    if let Some(s) = state {
        q.push(format!("state={}", percent(s)));
    }
    q.push(format!("iss={}", percent(issuer)));
    let sep = if uri.contains('?') { '&' } else { '?' };
    let location = format!("{uri}{sep}{}", q.join("&"));
    match HeaderValue::from_str(&location) {
        Ok(v) => (StatusCode::FOUND, [(header::LOCATION, v)]).into_response(),
        Err(_) => page(None, "This link can't connect to your pod.", None),
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// The authorize page: `form` = `(client name, hidden params, redirect
/// origin, whether that is a known client)` to show the code form;
/// `message` above it.
fn page(
    form: Option<(&str, &HashMap<String, String>, &str, bool)>,
    message: &str,
    error: Option<&str>,
) -> Response {
    let mut body = String::new();
    let mut form_action = "'self'".to_owned();
    if let Some((client, params, origin, trusted)) = form {
        form_action = format!("'self' {origin}");
        let hidden: String = [
            "client_id",
            "redirect_uri",
            "response_type",
            "code_challenge",
            "code_challenge_method",
            "state",
            "scope",
            "resource",
        ]
        .iter()
        .filter_map(|k| params.get(*k).map(|v| (k, v)))
        .map(|(k, v)| format!("<input type=\"hidden\" name=\"{k}\" value=\"{}\">", esc(v)))
        .collect();
        let host = destination(origin);
        let picked = chosen_access(params);
        let choices: String = Access::ALL
            .iter()
            .map(|a| {
                format!(
                    "<label class=\"choice\"><input type=\"radio\" name=\"access\" value=\"{}\"{}> \
                     <b>{}</b>: {}</label>",
                    a.id(),
                    if *a == picked { " checked" } else { "" },
                    access_title(*a),
                    esc(access_summary(*a))
                )
            })
            .collect();
        let warning = if trusted {
            String::new()
        } else {
            format!(
                "<p class=\"warn\"><b>{} is not a site Claude uses.</b> Anyone can make a page like \
                 this one and give their app any name. Only connect if you set up this app yourself \
                 and know {}.</p>",
                esc(host),
                esc(host)
            )
        };
        body = format!(
            "<p>Your pod code is about to go to</p><p class=\"dest\">{}</p>{warning}\
             <p><b>{}</b> (the name the app gave itself) wants to connect to your pod. It can't use \
             your apps' accounts or change built-in layouts. Choose what it may do:</p>\
             {}\
             <form method=\"post\" action=\"/oauth/authorize\">{hidden}\
             <fieldset><legend>Access</legend>{choices}</fieldset>\
             <label>Your pod code<br><input name=\"pod_code\" type=\"password\" autocomplete=\"off\" \
             placeholder=\"cpod_…\" required></label>\
             <div class=\"row\"><button name=\"decision\" value=\"allow\">Connect</button>\
             <button name=\"decision\" value=\"deny\" formnovalidate class=\"secondary\">Cancel</button></div></form>\
             <p class=\"small\">You can disconnect it later in the app: Settings, Connected apps. A \
             connection unused for 90 days ends by itself.</p>",
            esc(host),
            esc(client),
            error
                .map(|e| format!("<p class=\"error\">{}</p>", esc(e)))
                .unwrap_or_default(),
        );
    }
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>Connect to your pod</title><style>\
         body{{font:16px/1.5 system-ui,sans-serif;max-width:28rem;margin:3rem auto;padding:0 1rem;color:#1b1b1f}}\
         input{{width:100%;padding:.6rem;font:inherit;border:1px solid #79747e;border-radius:8px;box-sizing:border-box}}\
         button{{padding:.6rem 1.2rem;font:inherit;border-radius:20px;border:0;background:#6750a4;color:#fff;margin-right:.5rem}}\
         .secondary{{background:#e8def8;color:#1d192b}}.row{{margin-top:1rem}}\
         fieldset{{border:1px solid #cac4d0;border-radius:8px;margin:0 0 1rem;padding:.5rem .8rem}}\
         .choice{{display:block;margin:.4rem 0}}.choice input{{width:auto;margin-right:.3rem}}\
         .dest{{font-size:1.4rem;font-weight:700;word-break:break-all;margin:.25rem 0 1rem}}\
         .warn{{background:#fce8e6;color:#8c1d18;padding:.6rem .8rem;border-radius:8px}}.error{{color:#b3261e}}.small{{font-size:.85rem;color:#49454f}}\
         </style></head><body><h1>The Construct</h1><p>{}</p>{body}</body></html>",
        esc(message)
    );
    let csp = format!(
        "default-src 'none'; style-src 'unsafe-inline'; form-action {form_action}; frame-ancestors 'none'"
    );
    let mut r = Html(html).into_response();
    if let Ok(v) = HeaderValue::from_str(&csp) {
        r.headers_mut().insert(header::CONTENT_SECURITY_POLICY, v);
    }
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// The access the consent form chose (decision `mcp-access-levels`):
/// [`Access::Edit`] when it says none or one this build doesn't know.
fn chosen_access(p: &HashMap<String, String>) -> Access {
    p.get("access")
        .and_then(|a| Access::from_id(a))
        .unwrap_or(Access::Edit)
}

/// An access level's name on the consent page and in Settings.
pub(crate) fn access_title(a: Access) -> &'static str {
    match a {
        Access::Read => "Read only",
        Access::Edit => "Edit",
        Access::Outward => "Edit and act outward",
    }
}

/// What a level allows, in a few words (the consent page, Settings).
pub(crate) fn access_summary(a: Access) -> &'static str {
    match a {
        Access::Read => "Look only: read your layouts and data.",
        Access::Edit => "Change your layouts, components, collections and rows.",
        Access::Outward => {
            "Also share or publish publicly, schedule or queue agent runs, add fillers and fetch \
             from new sites, call other MCP servers, plug jacks, set secrets, watch devices, delete."
        }
    }
}

/// Who gets the code, for the consent page: the redirect's host (the
/// client's name is whatever it registered, so it can't be trusted alone).
fn destination(origin: &str) -> &str {
    origin.split_once("://").map_or(origin, |(_, host)| host)
}

/// `scheme://host[:port]` of a redirect URI (registered ones always parse:
/// [`redirect_host`]); empty if it doesn't.
fn origin_of(uri: &str) -> String {
    redirect_host(uri).map_or_else(String::new, |(scheme, host)| format!("{scheme}://{host}"))
}

/// `GET /oauth/authorize`.
pub(crate) async fn authorize_page(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    Query(p): Query<HashMap<String, String>>,
) -> Response {
    match check_request(&host, &headers, &p).await {
        Ok(r) => page(
            Some((&r.client.name, &p, &origin_of(&r.redirect_uri), r.trusted)),
            "Connect Claude to your pod",
            None,
        ),
        Err(r) => *r,
    }
}

/// `POST /oauth/authorize` (the form).
pub(crate) async fn authorize_submit(State(host): State<Arc<Host>>, req: Request) -> Response {
    let key = client_keys(req.headers(), peer(&req), host.config.trust_fly_client_ip);
    let headers = req.headers().clone();
    let Form(p): Form<HashMap<String, String>> = match Form::from_request_parts_and_body(req).await
    {
        Ok(f) => f,
        Err(r) => return r,
    };
    let r = match check_request(&host, &headers, &p).await {
        Ok(r) => r,
        Err(resp) => return *resp,
    };
    let issuer = base_url(&host, &headers);
    if p.get("decision").map(String::as_str) == Some("deny") {
        return redirect_with(
            &r.redirect_uri,
            &[("error", "access_denied")],
            r.state.as_deref(),
            &issuer,
        );
    }
    if !host.code_tries.allow(&key) {
        tracing::warn!("OAuth: pod code tries rate-limited");
        metrics::inc(metrics::RATE_LIMITED, &[("limit", "oauth_pod_code")]);
        return page(
            Some((&r.client.name, &p, &origin_of(&r.redirect_uri), r.trusted)),
            "Connect Claude to your pod",
            Some("Too many tries. Wait a minute and try again."),
        );
    }
    let code_typed = p
        .get("pod_code")
        .map(|c| c.trim().to_owned())
        .unwrap_or_default();
    let pod = if code_typed.starts_with(TOKEN_PREFIX) && code_typed.len() <= 128 {
        host.pod_for_token(&code_typed).await.unwrap_or(None)
    } else {
        None
    };
    let Some(pod_id) = pod else {
        tracing::info!("OAuth: pod code rejected");
        metrics::inc(metrics::AUTH_FAILURES, &[("kind", "oauth_pod_code")]);
        return page(
            Some((&r.client.name, &p, &origin_of(&r.redirect_uri), r.trusted)),
            "Connect Claude to your pod",
            Some("That pod code didn't work. Check it and try again."),
        );
    };
    let code = random_token("");
    let row = OAuthCode {
        client_id: r.client.client_id.clone(),
        pod_id,
        redirect_uri: r.redirect_uri.clone(),
        challenge: r.challenge.clone(),
        access: chosen_access(&p),
    };
    let hash = session_hash(&code);
    match host
        .blocking(move |h| h.store.insert_code(&hash, &row, CODE_TTL_SECS))
        .await
    {
        Ok(Ok(())) => {}
        _ => {
            return page(
                None,
                "Something went wrong on the server. Please try again.",
                None,
            );
        }
    }
    tracing::info!(client = %r.client.name, "OAuth: pod connected; code issued");
    metrics::inc(metrics::CREDENTIALS_ISSUED, &[("kind", "oauth_connect")]);
    redirect_with(
        &r.redirect_uri,
        &[("code", &code)],
        r.state.as_deref(),
        &issuer,
    )
}

/// `POST /oauth/token` (form-encoded, RFC 6749 §4.1.3 with PKCE).
pub(crate) async fn token(State(host): State<Arc<Host>>, req: Request) -> Response {
    let headers = req.headers().clone();
    let Form(p): Form<HashMap<String, String>> = match Form::from_request_parts_and_body(req).await
    {
        Ok(f) => f,
        Err(_) => {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "expected a form body",
            );
        }
    };
    if p.get("grant_type").map(String::as_str) != Some("authorization_code") {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "only authorization_code",
        );
    }
    let basic = basic_credentials(&headers);
    let client_id = p
        .get("client_id")
        .cloned()
        .or_else(|| basic.as_ref().map(|(id, _)| id.clone()));
    let (Some(code), Some(verifier), Some(client_id)) =
        (p.get("code"), p.get("code_verifier"), client_id.as_ref())
    else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "code, code_verifier and client_id are required",
        );
    };
    // A site's sign-in code (decision `site-origins`) shares the codes'
    // table: it opens a browser session at its own endpoint, never an MCP
    // credential here.
    if client_id.starts_with(crate::site::CLIENT_PREFIX) {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "the code is unknown, used, expired or not yours",
        );
    }
    if let Some(sc) = &host.config.oauth_client
        && sc.client_id == *client_id
    {
        let given = p.get("client_secret").cloned().or_else(|| {
            basic
                .as_ref()
                .filter(|(id, _)| id == client_id)
                .map(|(_, secret)| secret.clone())
        });
        if !given.is_some_and(|g| sc.secret_matches(&g)) {
            tracing::warn!("pre-registered OAuth client: wrong or missing secret");
            return oauth_error(
                StatusCode::UNAUTHORIZED,
                "invalid_client",
                "client authentication failed",
            );
        }
    }
    if let Some(resource) = p.get("resource")
        && !resource_ok(&host, &headers, resource)
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            "not this server's MCP endpoint",
        );
    }
    let hash = session_hash(code);
    let found = match host.blocking(move |h| h.store.take_code(&hash)).await {
        Ok(Ok(f)) => f,
        _ => {
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "store error",
            );
        }
    };
    let bad = || {
        oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "the code is unknown, used, expired or not yours",
        )
    };
    let Some(c) = found else { return bad() };
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let redirect_ok = p.get("redirect_uri").is_none_or(|u| *u == c.redirect_uri);
    if c.client_id != *client_id || challenge != c.challenge || !redirect_ok {
        return bad();
    }
    let label = match find_client(&host, &c.client_id).await {
        Ok(Some(client)) => client.name,
        _ => "An MCP client".into(),
    };
    let access = random_token(MCP_TOKEN_PREFIX);
    let access_hash = session_hash(&access);
    let pod_id = c.pod_id.clone();
    let via = redirect_host(&c.redirect_uri).map(|(_, h)| h);
    let level = c.access;
    let label = match host
        .blocking(move |h| {
            h.store
                .insert_mcp_credential(&pod_id, &access_hash, &label, via.as_deref(), level)
        })
        .await
    {
        // The name it is known by: the client's own, made unique in the pod.
        Ok(Ok(stored)) => stored,
        _ => {
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "store error",
            );
        }
    };
    tracing::info!(client = %label, access = level.id(), "OAuth: MCP credential issued");
    metrics::inc(metrics::CREDENTIALS_ISSUED, &[("kind", "mcp")]);
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "access_token": access, "token_type": "Bearer", "scope": SCOPE })),
    )
        .into_response()
}

/// `Form` from a whole request (the handlers also need its headers).
pub(crate) trait FormFromRequest: Sized {
    async fn from_request_parts_and_body(req: Request) -> Result<Self, Response>;
}

impl FormFromRequest for Form<HashMap<String, String>> {
    async fn from_request_parts_and_body(req: Request) -> Result<Self, Response> {
        use axum::extract::FromRequest;
        Form::<HashMap<String, String>>::from_request(req, &())
            .await
            .map_err(IntoResponse::into_response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_credentials_are_decoded() {
        let mut h = HeaderMap::new();
        let enc = base64::engine::general_purpose::STANDARD.encode("my+app:p%40ss%3Aword");
        h.insert(
            header::AUTHORIZATION,
            format!("Basic {enc}").parse().unwrap(),
        );
        assert_eq!(
            basic_credentials(&h),
            Some(("my app".into(), "p@ss:word".into()))
        );
        h.insert(header::AUTHORIZATION, "Bearer x".parse().unwrap());
        assert_eq!(basic_credentials(&h), None);
        assert_eq!(form_decode("100%"), "100%");
        assert_eq!(form_decode("%zz"), "%zz");
    }

    #[test]
    fn static_client_debug_hides_the_secret() {
        let sc = StaticClient {
            client_id: "gemini".into(),
            secret: "s3cret".into(),
            redirect_uris: vec![],
        };
        assert!(!format!("{sc:?}").contains("s3cret"));
        assert!(sc.secret_matches("s3cret") && !sc.secret_matches("s3cre"));
    }

    #[test]
    fn redirect_uris() {
        for ok in [
            "https://claude.ai/api/mcp/auth_callback",
            "http://localhost:33418/callback",
            "http://127.0.0.1/cb",
        ] {
            assert!(valid_redirect(ok), "{ok}");
        }
        for bad in [
            "http://evil.example/cb",
            "https://x/cb#frag",
            "javascript:alert(1)",
            "https:///nohost",
            "http://localhost.evil.example/cb",
            "ftp://x",
            // Userinfo would show as Claude's host on the consent page.
            "https://claude.ai@evil.example/cb",
            "https://claude.ai:x@evil.example/cb",
            "https://claude.ai\\@evil.example/cb",
            "https://evil.example%2fclaude.ai/cb",
            "https://claude.ai:/cb",
            "http://localhost@evil.example/cb",
        ] {
            assert!(!valid_redirect(bad), "{bad}");
        }
        assert_eq!(
            redirect_host("https://Claude.AI:443/api/cb?x=1"),
            Some(("https", "claude.ai:443".to_owned()))
        );
        assert_eq!(origin_of("http://[::1]:8080/cb"), "http://[::1]:8080");
    }

    #[test]
    fn known_client_hosts() {
        for known in [
            "claude.ai",
            "claude.com",
            "www.claude.ai",
            "claude.ai:443",
            "localhost:33418",
            "127.0.0.1",
            "[::1]:9",
        ] {
            assert!(known_client_host(known), "{known}");
        }
        for unknown in ["evil.example", "notclaude.ai", "claude.ai.evil.example"] {
            assert!(!known_client_host(unknown), "{unknown}");
        }
    }

    #[test]
    fn redirects_carry_state_and_issuer() {
        let r = redirect_with(
            "https://c.example/cb?x=1",
            &[("code", "a b")],
            Some("s&t"),
            "https://pod.example",
        );
        assert_eq!(
            r.headers()[header::LOCATION],
            "https://c.example/cb?x=1&code=a%20b&state=s%26t&iss=https%3A%2F%2Fpod.example"
        );
    }
}
