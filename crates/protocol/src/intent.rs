//! Unified intent model (docs/layouts.md "Intents").
//!
//! Actions are decoupled semantic intents; the `"intent"` field selects the
//! variant on the wire.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "intent")]
pub enum ActionIntent {
    #[serde(rename = "action.navigation.open")]
    /// Opens the screen whose route matches `target_uri`, or (feature
    /// `navigate_layout`, decision `layouts-not-apps`) presents `layout`
    /// on the back stack with `params` as its `$route.<name>` values, then
    /// opens its screen matching `target_uri`, if any.
    Navigate {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        target_uri: String,
        presentation: PresentationMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        layout: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        params: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        animation: Option<Animation>,
        /// With presentation `Overlay` (feature `overlay_edge`): the edge it
        /// slides in from (bottom when unset).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        edge: Option<Edge>,
        /// With presentation `Overlay`: its height (top, bottom) or width
        /// (start, end); the platform's default when unset.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size_dp: Option<u16>,
    },
    #[serde(rename = "action.navigation.back")]
    NavigateBack,
    /// Back to the nearest entry of the back stack with this edge key
    /// (feature `navigate_pop_to`, decision `content-addressed-construct`):
    /// every entry above it closes, each with its own transition. Nothing
    /// when no entry has that key.
    #[serde(rename = "action.navigation.pop_to")]
    NavigatePopTo { edge: String },
    /// Back to the root (home), every presented entry closing (feature
    /// `navigate_pop_to`).
    #[serde(rename = "action.navigation.pop_to_root")]
    NavigatePopToRoot,

    #[serde(rename = "action.mutation.optimistic")]
    OptimisticMutate {
        entity_uri: String,
        field: String,
        /// CEL expression, e.g. `"!entity.is_liked"`.
        value_expr: String,
        /// What a refusal restores `field` to when the entity had no value
        /// for it before the change (otherwise the value before is
        /// restored). Optional (decision `optional-rollback-value`): left
        /// out, it is `null`. Always written, so builds that require it
        /// read layouts that leave it out.
        #[serde(default)]
        rollback_value: Value,
        endpoint: String,
        payload: Value,
        /// Extra fields of the same entity updated together with `field`.
        /// Every `value_expr` here (and the primary one) is evaluated against
        /// the PRE-mutation entity; all are applied and rolled back together.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        also: Vec<FieldUpdate>,
    },

    /// Start a sign-in. `app_path` and `token_path` are the pod's endpoints
    /// for registering the client and exchanging the code (docs/DECISIONS.md
    /// D36), e.g. `/v1/auth/pixelfed/app` and `/v1/auth/pixelfed/token`.
    #[serde(rename = "action.auth.login")]
    AuthLogin {
        instance_url: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        app_path: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        token_path: String,
    },

    /// Open a session (schema 7, D46): POST `payload` (form values bound) to
    /// the server path `path`; a 2xx answer's `session_token` becomes the
    /// client's session (like a finished sign-in) and the workspace is
    /// fetched again. How a device enters a pod code
    /// (`/v1/pods/open {token}`) or asks for a temporary pod.
    #[serde(rename = "action.auth.session")]
    OpenSession {
        path: String,
        #[serde(default)]
        payload: Value,
    },

    /// Load a pod path (a screen's `data`) whose answer is a
    /// [`crate::DataBundle`]: its entities are merged and its queries
    /// replace the same keys. The engine caches the result (shown offline)
    /// and reports progress in the snapshot's `loads_json`.
    #[serde(rename = "action.data.load")]
    LoadData { path: String },

    /// Optimistically add a new entity to a list and send it through the
    /// outbox: `entity` is stored at `entity_uri` (a temporary URI, e.g. with
    /// a `$nonce`) and appended to `queries[query_key]` until the pod answers;
    /// then every loaded path that produced `query_key` is reloaded (and the
    /// workspace too with `refresh_workspace`). A 4xx removes it again.
    ///
    /// Schema 9 (D49, D51): `attachments` maps a name to a form-bound list of
    /// staged attachment ids (`{"photos": "$form.photos"}`). The engine
    /// uploads them before the POST; `"$attachments.<name>"` is then the
    /// local attachment entity URIs inside `entity` and the upload ids inside
    /// `payload`. `position` puts the new entity at the start or end of its
    /// list.
    ///
    /// `dismiss` (feature `create_dismiss`) is removed
    /// (docs/decisions/named-vocabulary.md): layouts write `action.sequence
    /// [this create, action.navigation.back]`. The field stays only so the pod
    /// reads the old versions that use it and retires them.
    #[serde(rename = "action.mutation.create")]
    Create {
        query_key: String,
        entity_uri: String,
        entity: Value,
        endpoint: String,
        payload: Value,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        refresh_workspace: bool,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        attachments: BTreeMap<String, Value>,
        #[serde(default, skip_serializing_if = "Position::is_end")]
        position: Position,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        dismiss: bool,
    },

    /// Feature `action_sequence`: run `steps` in order, as one tap. Each
    /// step is any intent (another sequence too); one `$nonce` is bound for
    /// the whole sequence, so steps can refer to the same new entity.
    /// Navigation steps are resolved by the client, the rest by the engine.
    #[serde(rename = "action.sequence")]
    Sequence { steps: Vec<ActionIntent> },

    /// Feature `local_set`: set `field` (and any `also` fields) of
    /// `entity_uri` on this device only, from expressions evaluated against
    /// the entity as it is. Nothing is sent; the next load of the entity
    /// from the pod replaces it. For view state such as "added" or
    /// "expanded", usually as a step of an `action.sequence`.
    #[serde(rename = "action.local.set")]
    LocalSet {
        entity_uri: String,
        field: String,
        value_expr: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        also: Vec<FieldUpdate>,
        /// Feature `local_keep`: on a `local://` entity, the device keeps
        /// the fields across starts of the app.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        keep: bool,
    },

    /// Feature `open_link`: open `url` (an `http(s)://` address, usually a
    /// binding such as `$item.tickets_url`) in the device's browser.
    /// Nothing is sent to the pod. A URL of any other scheme does nothing.
    #[serde(rename = "action.link.open")]
    OpenLink { url: String },

    /// Feature `construct_swap`: show edit group `group`'s screens as they
    /// were (`to: "before"`) or as the group made them (`"after"`) at once,
    /// from elements the device already holds (the manifest's `swaps`).
    /// Nothing is sent: the Undo or Redo that tells the pod goes beside it.
    #[serde(rename = "action.construct.swap")]
    ConstructSwap { group: String, to: String },

    /// Feature `form_clear`: empty the form values `$form.<field>` of
    /// `fields` on this device (a field that was never set stays unset),
    /// and with `focus` put the cursor in that field so typing goes on
    /// there (the keyboard stays up). After an Add in an
    /// `action.sequence`: the boxes empty, ready for the next one.
    /// Nothing is sent to the pod.
    #[serde(rename = "action.form.clear")]
    FormClear {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        fields: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focus: Option<String>,
    },

    /// Feature `device_action`: something the device does itself, named by
    /// `command` ([`DEVICE_COMMANDS`]): `refresh`, `leave_pod`
    /// (forget the pod on this device), `open_notification` (`id`),
    /// `mark_all_read`, `toggle_channel` (`layout`, `id`: a notification
    /// channel), `sign_in` (`id`: a sign-in provider; `value`: another
    /// server), `sign_out`, `set_server` (`id`: a server option) (the
    /// commands of layout versions went with the old layout system, issue
    /// #300: a device always draws the construct's current hash);
    /// feature `device_inbox_paging`: `load_older_notifications` (the next
    /// page into `local:notifications`), `mark_read` (`id`: a notification);
    /// feature `device_layout_controls` (removed): `hide_layout`,
    /// `unhide_layout` and `delete_layout` (`layout`);
    /// feature `device_notification_permission`:
    /// `request_notification_permission` (the OS prompt for notifications,
    /// or the app's notification settings once the prompt can't show; does
    /// nothing where there is no such permission).
    /// Nothing is sent to the pod unless the command itself talks to
    /// it. Any layout may use any command (decision `blueprints-and-home`).
    #[serde(rename = "action.device")]
    Device {
        command: String,
        /// The layout a command names (`toggle_channel`'s); the old name
        /// `app` is read too.
        #[serde(default, alias = "app", skip_serializing_if = "Option::is_none")]
        layout: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        /// A command's free value: for `sign_in`, the server to sign in to
        /// (usually `$form?.server`; blank: the provider's default).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
    },

    /// Feature `action_confirm`: ask before a step that can't be undone.
    /// The app shows its own dialog (`title`, `message`, a `confirm_label`
    /// button and Cancel) and runs `then` only on confirm. Inside an
    /// `action.sequence`, the steps after it run only on confirm too.
    #[serde(rename = "action.confirm")]
    Confirm {
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        confirm_label: String,
        then: Box<ActionIntent>,
    },

    /// Any intent tag this build does not know, e.g. the removed
    /// `action.agent.prompt` (D32), which AI edits could put into layouts
    /// that legacy app versions still hold. Deserializing one drops its
    /// fields instead of failing the whole layout (so such a version still
    /// serves and renders; the action does nothing). Serializes as
    /// `{"intent": "action.unknown"}`. Never author it.
    #[serde(rename = "action.unknown", other)]
    Unknown,
}

impl ActionIntent {
    /// `action.navigation.open` of the screen matching `target_uri`.
    pub fn open(target_uri: impl Into<String>, presentation: PresentationMode) -> Self {
        ActionIntent::Navigate {
            target_uri: target_uri.into(),
            presentation,
            layout: None,
            params: BTreeMap::new(),
            animation: None,
            edge: None,
            size_dp: None,
        }
    }

    /// This intent and every intent inside it (a sequence's steps, a
    /// confirm's `then`), depth first.
    pub fn flatten(&self) -> Vec<&ActionIntent> {
        let mut out = vec![self];
        match self {
            ActionIntent::Sequence { steps } => {
                out.extend(steps.iter().flat_map(ActionIntent::flatten));
            }
            ActionIntent::Confirm { then, .. } => out.extend(then.flatten()),
            _ => {}
        }
        out
    }
}

/// The `action.device` commands this build knows.
pub const DEVICE_COMMANDS: [&str; 14] = [
    "refresh",
    "leave_pod",
    "open_notification",
    "mark_all_read",
    "toggle_channel",
    "sign_in",
    "sign_out",
    "set_server",
    "load_older_notifications",
    "mark_read",
    "hide_layout",
    "unhide_layout",
    "delete_layout",
    "request_notification_permission",
];

/// The `action.device` commands that need a `layout`, and those that need
/// an `id`.
pub const DEVICE_COMMANDS_WITH_APP: [&str; 4] = [
    "toggle_channel",
    "hide_layout",
    "unhide_layout",
    "delete_layout",
];
pub const DEVICE_COMMANDS_WITH_ID: [&str; 5] = [
    "open_notification",
    "toggle_channel",
    "sign_in",
    "set_server",
    "mark_read",
];

/// The commands of feature `device_inbox_paging`, of feature
/// `device_layout_controls` and of feature `device_notification_permission`:
/// a client without the feature would ignore them.
pub const INBOX_PAGING_COMMANDS: [&str; 2] = ["load_older_notifications", "mark_read"];
pub const LAYOUT_CONTROL_COMMANDS: [&str; 3] = ["hide_layout", "unhide_layout", "delete_layout"];
/// The command of feature `device_notification_permission`.
pub const NOTIFICATION_PERMISSION_COMMAND: &str = "request_notification_permission";

/// Commands retired by decision `layouts-not-apps` (feature
/// `device_open_app`, removed): old layouts still parse, they do nothing.
pub const RETIRED_DEVICE_COMMANDS: [&str; 2] = ["open_app", "show"];

/// Commands that only opened a layout: `open_settings` presented `settings`
/// as a panel and `open_inbox` presented `inbox` as a sheet, which
/// `action.navigation.open` `layout` says for any layout. A new write is
/// refused; versions that hold them still parse and clients still run them.
pub const RETIRED_SHELL_COMMANDS: [&str; 2] = ["open_settings", "open_inbox"];

/// The `local://` entities the device itself owns (decision
/// `device-owned-local-state`): layouts read them but never write them
/// (`action.local.set` is refused on them, by the pod's validator and by
/// the clients), so a layout can't pick the server the app opens, fake a
/// sign-in or rewrite the inbox. Named by the first segment after
/// `local://` (`local://servers/x`, `local://theme`); every other
/// `local://` entity (`local://shell`, `local://collapsible/...`) is the
/// layouts' own view state.
pub const DEVICE_OWNED_LOCAL: [&str; 12] = [
    "servers",
    "session",
    "device",
    "providers",
    "sign_ins",
    "connection",
    "notifications",
    "inbox",
    "channels",
    "theme",
    "nav",
    "screen",
];

/// Whether `uri` is one of [`DEVICE_OWNED_LOCAL`] (`local://servers/x`,
/// `local://session`, `local://theme#accent`). A binding in the first
/// segment (`local://$arg.key`) is not known until the client binds it.
pub fn is_device_owned(uri: &str) -> bool {
    let Some(rest) = uri.trim().strip_prefix("local://") else {
        return false;
    };
    let name = rest.split(['/', '#', '?']).next().unwrap_or("");
    DEVICE_OWNED_LOCAL.contains(&name)
}

/// Whether a bound endpoint (a mutation's or create's, `$` bindings filled
/// at the tap) reaches the very path it names once a URL parser reads it: no
/// `.` or `..` segment (`%2e` in any case counts as `.`), no `#` and no
/// control character. A parser resolves `/v1/collections/../agents/runs` to
/// `/v1/agents/runs`, drops `#…` and strips tabs and newlines, so an endpoint
/// whose later segment is bound to a value (`/v1/collections/$item.c/create`
/// with `c` = `../pixelfed/posts/comment#`) would otherwise call an action
/// the pod's access checks never saw (decision `mcp-access-levels`). A
/// parser also reads `\` in an http(s) path as `/` (so `..\` is a dot
/// segment) and strips leading and trailing spaces, so a backslash anywhere
/// and a space at either end count too. Clients refuse such a write unsent.
pub fn endpoint_names_its_path(endpoint: &str) -> bool {
    if endpoint.contains(['#', '\\'])
        || endpoint.chars().any(char::is_control)
        || endpoint.trim_matches(' ') != endpoint
    {
        return false;
    }
    let path = endpoint.split('?').next().unwrap_or("");
    !path.split('/').any(|s| {
        let s = s.to_ascii_lowercase().replace("%2e", ".");
        s == "." || s == ".."
    })
}

/// One extra field update carried by `ActionIntent::OptimisticMutate.also`
/// (and `ActionIntent::LocalSet.also`).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct FieldUpdate {
    pub field: String,
    /// Same expression subset as the primary `value_expr`.
    pub value_expr: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentationMode {
    Push,
    Modal,
    Replace,
    /// A layout as a bottom sheet (feature `navigate_layout`).
    Sheet,
    /// A layout as a side panel from the start edge (feature `navigate_layout`).
    Panel,
    /// A layout over the screen from an `edge` (feature `overlay_edge`):
    /// `Sheet` is an overlay from the bottom, `Panel` one from the start.
    Overlay,
}

/// The edge an overlay comes in from (feature `overlay_edge`, decision
/// `edge-overlays-and-gestures`). Dragging it back toward that edge
/// dismisses it.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Edge {
    Top,
    #[default]
    Bottom,
    Start,
    End,
}

/// How a presented layout comes in and goes out (decision
/// `layouts-not-apps`): named only; the platform picks durations.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Animation {
    None,
    Fade,
    Slide,
    SheetUp,
}

/// Where `action.mutation.create` puts its new entity in the list (schema 9).
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Position {
    Start,
    #[default]
    End,
}

impl Position {
    fn is_end(&self) -> bool {
        *self == Position::End
    }
}

#[cfg(test)]
mod endpoint_tests {
    use super::endpoint_names_its_path;

    #[test]
    fn an_endpoint_must_name_the_path_it_reaches() {
        for ok in [
            "/v1/collections/chores/create",
            "/v1/pixelfed/posts/like?id=1",
            "/v1/collections/c/row?id=a..b",
            "/v1/x/...",
            "/v1/x?next=../y",
        ] {
            assert!(endpoint_names_its_path(ok), "{ok}");
        }
        for bad in [
            "/v1/collections/../pixelfed/posts/comment",
            "/v1/collections/../pixelfed/posts/comment#/create",
            "/v1/collections/%2e%2E/agents/runs/create",
            "/v1/collections/.%2e/jacks/plug",
            "/v1/collections/./create",
            "/v1/collections/c/create#x",
            "/v1/collections/.\t./agents/runs",
            "/v1/collections/c\n/create",
            "/v1/collections/..",
            "/v1/collections/..\\pixelfed\\posts\\comment?/create",
            "/v1/collections/.%2e\\agents/runs",
            "/v1/collections/c\\create",
            "/v1/agents/runs/x/.. ",
            " /v1/collections/c/create",
        ] {
            assert!(!endpoint_names_its_path(bad), "{bad:?}");
        }
    }
}
