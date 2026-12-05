//! Settings → Provider connections, Models, and Embeddings & decisions (ROUTE-09, ROUTE-10,
//! ROUTE-18, SEC-01; DW-18): the native controls for Codex subscriptions, Anthropic/OpenRouter/OpenAI API keys, OpenAI-
//! compatible endpoints (Ollama, LM Studio), embedding and SystemOne endpoints, plus the
//! conversational catalog's context windows and connection bindings.
//!
//! Router records come from `router.connections` and `router.catalog`, and changes go through
//! `router.configure`. Hosted CLI account status comes from the native host. Secrets never sit in
//! this state longer than one submission. An API key is handed to the host intake by the request
//! that publishes its handle, and the field is cleared at once. Retired Claude subscription
//! connections remain visible as history.
use crate::backend::{HostedProvider, HostedProviderAccount, SecretStoreStatus};
use crate::edit::{self, Fields, pick};
use crate::frame;
use crate::paged::Paged;
use crate::widgets::{self, Tone, chip};
use devworks_core::ports::secrets::Secret;
#[cfg(test)]
use devworks_core::protocol::helpers::profiles::risk_notice_sha256;
use devworks_core::protocol::helpers::profiles::{Auth, PROFILES, Profile, profile};
use devworks_core::protocol::provider::Digest;
use devworks_core::protocol::records::{
    AccountAction, ConnectionLifecycle, ConnectionRecord, DecisionCatalogModel, DecisionModel,
    DecisionPolicy, DecisionQuestionType, OpenRouterConstraints, OpenRouterProviderRouting,
    RouteCatalogModel, RouteModel, RouterConfigAction,
};
use devworks_core::protocol::support::BoundedList;
use devworks_core::protocol::wire_name;
use devworks_core::protocol::{Id, Revision};
use devworks_core::services::router::{
    CLAUDE_SUBSCRIPTION_RETIRED, is_retired_claude_subscription,
};
use eframe::egui::{self, RichText, Ui};
use std::collections::BTreeMap;

/// The accessible label of the panel's add-connection button.
pub const ADD_LABEL: &str = "Add connection";
/// Efforts a catalog model may declare (never `Default`, which is the provider's own).
pub const EFFORTS: [&str; 6] = ["Minimal", "Low", "Medium", "High", "XHigh", "Max"];
/// The OpenRouter auto-router cost tiers (`""` is OpenRouter's default).
pub const COST_TIERS: [&str; 6] = ["", "low", "medium", "high", "xhigh", "max"];
/// The accessible label of the session-only fallback button.
pub const SESSION_ONLY_LABEL: &str = "Keep credentials for this session only";

/// The part of the panel a Settings page shows. All parts share one set of records and drafts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConnectionsView {
    /// The connections, and adding one.
    Connections,
    /// The conversational catalog, and adding a model by hand.
    Models,
    /// Embedding spaces and SystemOne decision models.
    Embeddings,
}

/// What the panel asks the shell to do.
#[derive(Clone, Debug)]
pub enum ConnectionAction {
    /// Show the Models page.
    ShowModels,
    /// Reload connections and the catalog.
    Reload,
    CheckHostedAccount(HostedProvider),
    /// Reads one bounded embedding-space status page.
    EmbeddingSpaces {
        cursor: Option<String>,
    },
    EmbeddingPrice(String),
    Decide(Box<devworks_core::operations::router::DecideInput>),
    DecisionCompletion(devworks_core::protocol::OperationId),
    /// A `router.configure` action; `key` (an API key the user typed) is staged in the OS secret
    /// store first and its handle set as the action's `credentialRef`.
    Configure {
        label: String,
        action: RouterConfigAction,
        key: Option<Secret>,
    },
    /// A save from the open editor. Its captured draft is settled only by this command.
    ConfigureEdit {
        label: String,
        action: RouterConfigAction,
        key: Option<Secret>,
    },
    /// The user's explicit choice to keep credentials for this session only.
    UseSessionOnly,
}

/// Per-connection editing state.
#[derive(Default, Clone, PartialEq)]
struct Edit {
    revision: String,
    name: String,
    endpoint: String,
    /// A replacement key being typed (cleared when submitted).
    key: String,
    local_free: bool,
    local_free_changed: bool,
    open: bool,
    /// OpenRouter constraints: comma-separated model patterns, the cost tier index into
    /// [`COST_TIERS`] and the provider-routing object as JSON.
    allowed: String,
    excluded: String,
    cost_tier: usize,
    provider: String,
    constraints_error: Option<String>,
}

#[derive(Clone)]
struct PendingEdit {
    id: String,
    draft: Edit,
    request_key: Option<String>,
    frame: Option<Vec<u8>>,
}

/// What is unusual about an edited part, on its row.
pub fn edit_chip<T: Fields>(ui: &mut Ui, edit: &edit::Edit<T>) {
    if edit.is_pending() && edit.problem().is_some() {
        chip(ui, "Not confirmed", Tone::Attention);
    } else if edit.is_pending() {
        chip(ui, "Saving", Tone::Accent);
    } else if edit.problem().is_some() {
        chip(ui, "Not saved", Tone::Bad);
    } else if edit.is_dirty() {
        chip(ui, "Unsaved", Tone::Accent);
    }
}

/// Why a model's change was held back; the catalog can settle it.
const NOT_READ: &str = "The models are still being read. Save again in a moment.";
const NOT_LISTED: &str = "This model is no longer in the catalog.";
/// Whether the store refused the revision a save named.
pub fn is_conflict(e: &crate::ops::Failure) -> bool {
    matches!(e, crate::ops::Failure::Refused(f)
        if f.code == devworks_core::protocol::DomainErrorCode::RevisionConflict)
}

/// One catalog row's editable fields.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ModelEdit {
    pub(crate) context: String,
    pub(crate) connection: String,
    pub(crate) enabled: bool,
}
impl ModelEdit {
    fn stored(m: &RouteCatalogModel) -> Self {
        Self {
            context: m
                .context_tokens
                .as_ref()
                .map(|c| c.0.clone())
                .unwrap_or_default(),
            connection: m
                .connection_id
                .as_ref()
                .map(|c| c.as_str().to_owned())
                .unwrap_or_default(),
            enabled: m.enabled,
        }
    }
}
impl Fields for ModelEdit {
    fn rebased(&self, base: &Self, stored: &Self) -> Self {
        Self {
            context: pick(&self.context, &base.context, &stored.context),
            connection: pick(&self.connection, &base.connection, &stored.connection),
            enabled: pick(&self.enabled, &base.enabled, &stored.enabled),
        }
    }
}

const DECISION_KINDS: [DecisionQuestionType; 4] = [
    DecisionQuestionType::Choice,
    DecisionQuestionType::Noul,
    DecisionQuestionType::Score,
    DecisionQuestionType::Box,
];

struct DecisionDraft {
    id: String,
    name: String,
    upstream: String,
    connection: Id,
    revision: Option<Revision>,
    kinds: [bool; 4],
    images: bool,
    videos: bool,
    enabled: bool,
    pooled: bool,
    input_limit: String,
    question_limit: String,
    batch_limit: String,
    extensions: Vec<devworks_core::protocol::provider::SchemaRef>,
    result: devworks_core::protocol::provider::SchemaRef,
}

impl DecisionDraft {
    /// Whether the form would show the same for `other`.
    fn shows(&self, other: &Self) -> bool {
        let text = |d: &Self| {
            [
                &d.id,
                &d.name,
                &d.upstream,
                &d.input_limit,
                &d.question_limit,
                &d.batch_limit,
            ]
            .map(String::clone)
        };
        let choices = |d: &Self| (d.kinds, d.images, d.videos, d.enabled, d.pooled);
        text(self) == text(other)
            && choices(self) == choices(other)
            && self.connection == other.connection
    }
    fn new(connection: Id) -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            upstream: String::new(),
            connection,
            revision: None,
            kinds: [false; 4],
            images: false,
            videos: false,
            enabled: true,
            pooled: false,
            input_limit: String::new(),
            question_limit: String::new(),
            batch_limit: String::new(),
            extensions: Vec::new(),
            result: devworks_core::providers::systemone::result_reference(),
        }
    }

    fn from_model(model: &DecisionCatalogModel) -> Self {
        let mut draft = Self::new(model.connection_id.clone());
        draft.id = model.id.as_str().to_owned();
        draft.name.clone_from(&model.display_name.0);
        draft.upstream.clone_from(&model.upstream_model_id.0);
        draft.revision = Some(model.revision.clone());
        for (index, kind) in DECISION_KINDS.iter().enumerate() {
            draft.kinds[index] = model
                .question_types
                .0
                .iter()
                .any(|other| wire_name(other) == wire_name(kind));
        }
        draft.images = model.accepts_images;
        draft.videos = model.accepts_videos;
        draft.enabled = model.enabled;
        draft
            .extensions
            .clone_from(&model.extension_question_schemas.0);
        draft.result = model.result_schema.clone();
        if let Some(policy) = &model.decision_policy {
            draft.pooled = policy.pool_member;
            draft.input_limit.clone_from(&policy.max_input_bytes.0);
            draft
                .question_limit
                .clone_from(&policy.max_question_count.0);
            draft.batch_limit.clone_from(&policy.max_batch_bytes.0);
        }
        draft
    }

    fn action(&self) -> Option<RouterConfigAction> {
        use devworks_core::protocol::support::{BoundedText, Check};
        let limit = |value: &str| {
            if value
                .parse::<u64>()
                .is_ok_and(|n| n > 0 && n <= i64::MAX as u64)
            {
                serde_json::from_value(serde_json::json!(value)).ok()
            } else {
                None
            }
        };
        let policy = if self.pooled
            || !self.input_limit.is_empty()
            || !self.question_limit.is_empty()
            || !self.batch_limit.is_empty()
        {
            Some(DecisionPolicy {
                pool_member: self.pooled,
                max_input_bytes: limit(&self.input_limit)?,
                max_question_count: limit(&self.question_limit)?,
                max_batch_bytes: limit(&self.batch_limit)?,
            })
        } else {
            None
        };
        let kinds: Vec<_> = DECISION_KINDS
            .iter()
            .zip(self.kinds)
            .filter(|(_, enabled)| *enabled)
            .map(|(kind, _)| kind.clone())
            .collect();
        let name = self.name.trim();
        let upstream = self.upstream.trim();
        if name.is_empty()
            || name.chars().count() > 256
            || upstream.is_empty()
            || upstream.chars().count() > 4096
            || kinds.is_empty()
        {
            return None;
        }
        let model = DecisionModel {
            id: Id::new(self.id.trim()).ok()?,
            revision: self
                .revision
                .clone()
                .unwrap_or_else(|| Revision::new(1).expect("first revision")),
            display_name: BoundedText(name.to_owned()),
            connection_id: self.connection.clone(),
            upstream_model_id: BoundedText(upstream.to_owned()),
            question_types: BoundedList(kinds),
            accepts_images: self.images,
            accepts_videos: self.videos,
            enabled: self.enabled,
            extension_question_schemas: BoundedList(self.extensions.clone()),
            result_schema: self.result.clone(),
            decision_policy: policy,
        };
        model.check().ok()?;
        Some(RouterConfigAction::DecisionModel {
            model,
            expected_revision: self.revision.clone(),
        })
    }
}

fn decision_field(ui: &mut Ui, label: &str, value: &mut String) {
    ui.label(label);
    let field = egui::TextEdit::singleline(value).desired_width(320.0);
    widgets::named(ui.add(field), egui::Role::TextInput, label);
}

#[derive(Default)]
pub struct ConnectionsPanel {
    pub hosted_accounts: BTreeMap<HostedProvider, HostedProviderAccount>,
    pub(crate) checking_hosted_accounts: std::collections::BTreeSet<HostedProvider>,
    hosted_sign_in: Option<HostedProvider>,
    pub embedding_spaces: crate::embedding_spaces_screen::EmbeddingSpacesPanel,
    /// The provider connections and the model catalog: each load gathers every page before it
    /// replaces what is shown.
    pub connections: Paged<ConnectionRecord>,
    pub catalog: Paged<RouteCatalogModel>,
    pub decision_models: Paged<DecisionCatalogModel>,
    decision_draft: Option<DecisionDraft>,
    decision_request: Option<String>,
    /// The request form is shown.
    decision_request_open: bool,
    pub(crate) decision_operation: Option<devworks_core::protocol::OperationId>,
    pub(crate) decision_output: Option<String>,
    pub message: Option<(Tone, String)>,
    /// Commands submitted and not answered yet (their labels).
    pub busy: Vec<(u64, String)>,
    /// When the latest load started, and the next configure sequence number (owned by the
    /// shell).
    pub last_load: Option<std::time::Instant>,
    pub sequence: u64,
    /// The secret facility, whether it is session-only and whether it is refusing requests
    /// (from the host).
    pub secret_store: Option<SecretStoreStatus>,
    pending_removal: Option<ConnectionRemoval>,
    edits: BTreeMap<String, Edit>,
    pending_edits: BTreeMap<u64, PendingEdit>,
    refused_edits: BTreeMap<String, PendingEdit>,
    /// The editable fields of every model, by ID.
    models: BTreeMap<String, edit::Edit<ModelEdit>>,
    /// A model to show although its group is folded.
    shown_model: Option<String>,
    /// The model each running save is for, by its sequence number.
    model_saves: BTreeMap<u64, String>,
    /// The same for saves whose outcome is still to be confirmed.
    open_saves: BTreeMap<u64, String>,
    /// Connections and models whose details the user showed or hid, and whether the row needed
    /// the user then: a need that appears later opens it again.
    rows: BTreeMap<String, (bool, bool)>,
    /// The kind whose form is open, as an index into [`PROFILES`], and the kind the form's text
    /// was typed for.
    adding: Option<usize>,
    add_profile: usize,
    add_name: String,
    add_endpoint: String,
    add_key: String,
    add_local_free: bool,
    new_model: NewModel,
}

struct ConnectionRemoval {
    connection: Id,
    revision: Revision,
    binding_digest: Digest,
    discovered_models: i64,
}

#[derive(Default)]
pub(crate) struct NewModel {
    pub(crate) id: String,
    pub(crate) name: String,
    profile: usize,
    pub(crate) upstream: String,
    pub(crate) context: String,
    connection: String,
    pub(crate) efforts: [bool; 6],
    pub(crate) vision: bool,
    pub(crate) tools: bool,
}

pub(crate) fn profile_label(wire: &str) -> &'static str {
    profile(wire).map_or("Unknown profile", |p| p.label)
}
fn lifecycle_tone(l: &str) -> Tone {
    match l {
        "Connected" => Tone::Good,
        "Authorizing" | "Refreshing" => Tone::Accent,
        "Disabled" | "Disconnected" => Tone::Neutral,
        "Unavailable" => Tone::Attention,
        _ => Tone::Bad,
    }
}
fn lifecycle_text(l: &str) -> &'static str {
    match l {
        "Connected" => "Connected",
        "Authorizing" => "Signing in",
        "Refreshing" => "Refreshing credentials",
        "ReauthenticationRequired" => "Sign in again",
        "Unavailable" => "Unavailable",
        "Disabled" => "Disabled",
        _ => "Not connected",
    }
}
/// A connection that may serve catalog models.
struct Server {
    id: String,
    name: String,
    profile: String,
    usable: bool,
}

/// A catalog model as the Models page lists it.
struct ModelRow<'a> {
    model: &'a RouteCatalogModel,
    /// The wire name of its endpoint profile.
    profile: String,
    /// A "latest" alias, which has nothing to edit.
    alias: bool,
    /// What it lacks or waits for.
    reason: Option<String>,
}

/// Where a catalog model (of `profile`) can be used now: under the connection it is bound to, else
/// any usable connection of its kind. `Err` says what it lacks.
fn serving(servers: &[Server], m: &RouteCatalogModel, profile: &str) -> Result<String, String> {
    let bound = m.connection_id.as_ref().map(|id| id.as_str());
    let of_kind = || {
        servers
            .iter()
            .filter(|s| bound.map_or(s.profile == profile, |id| s.id == id))
    };
    let mut usable = of_kind().filter(|s| s.usable);
    match (usable.next(), usable.next()) {
        (Some(one), None) => Ok(one.name.clone()),
        (Some(_), Some(_)) => Ok(format!("any {} connection", profile_label(profile))),
        (None, _) if of_kind().next().is_some() => {
            Err("its connection is turned off or signed out".into())
        }
        (None, _) => Err(format!("needs a connection: {}", profile_label(profile))),
    }
}

/// The one state a connection's row shows, the most pressing first.
fn connection_status(r: &ConnectionRecord) -> (&'static str, Tone) {
    if is_retired_claude_subscription(&wire_name(&r.profile)) {
        return ("Retired", Tone::Neutral);
    }
    let lifecycle = r.lifecycle.as_ref().map(wire_name).unwrap_or_default();
    if r.enabled == Some(false) {
        ("Turned off", Tone::Neutral)
    } else if lifecycle == "Connected" && r.healthy == Some(false) {
        ("Test failed", Tone::Bad)
    } else {
        (lifecycle_text(&lifecycle), lifecycle_tone(&lifecycle))
    }
}
/// Roughly how long `ms` is, in the largest unit that keeps it above one.
fn about(ms: i64) -> String {
    let minutes = (ms + 59_999) / 60_000;
    let (n, unit) = match minutes {
        ..120 => (minutes, "minute"),
        120..2880 => ((minutes + 30) / 60, "hour"),
        _ => ((minutes + 720) / 1440, "day"),
    };
    format!("about {n} {unit}{}", if n == 1 { "" } else { "s" })
}
/// The kinds of connection, in the order and groups they are offered.
const KINDS: [(&str, &[&str]); 3] = [
    ("Add a subscription", &["CodexSubscriptionResponses"]),
    (
        "Add an API key",
        &["AnthropicMessages", "OpenAiResponses", "OpenRouterChat"],
    ),
    (
        "Add your own endpoint",
        &["CompatibleChat", "Embedding", "SystemOne"],
    ),
];
fn kind_caption(profile: &str) -> &'static str {
    match profile {
        "CodexSubscriptionResponses" => "Your ChatGPT plan. You sign in with a device code.",
        "AnthropicMessages" => "Billed separately from a Claude plan.",
        "OpenAiResponses" => "Billed separately from a ChatGPT plan.",
        "OpenRouterChat" => "Many providers through one key.",
        "CompatibleChat" => "Ollama, LM Studio or another compatible server.",
        "Embedding" => "For search indexes.",
        "SystemOne" => "For decision models.",
        _ => "",
    }
}

fn ago(now_ms: i64, at: i64) -> String {
    let s = ((now_ms - at) / 1000).max(0);
    match s {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", s / 60),
        3600..86400 => format!("{} h ago", s / 3600),
        _ => format!("{} d ago", s / 86400),
    }
}

impl ConnectionsPanel {
    /// Replaces the listed connections (a complete load).
    pub fn loaded(&mut self, records: Vec<ConnectionRecord>) {
        self.connections.replace(records);
        self.adopt_connections();
    }
    /// Takes the connections now shown into the drafts: an untouched draft follows its record.
    pub fn adopt_connections(&mut self) {
        let records = &self.connections.items;
        for r in records {
            let e = self.edits.entry(r.id.as_str().to_owned()).or_default();
            if e.open && !e.local_free_changed {
                e.local_free = r.local_free.unwrap_or(false);
            }
            if !e.open {
                e.revision = r.revision.as_str().into();
                e.name = r.name.0.clone();
                e.local_free = r.local_free.unwrap_or(false);
                e.local_free_changed = false;
                e.endpoint = r.endpoint.as_ref().map(|u| u.0.clone()).unwrap_or_default();
                let o = r.open_router.as_ref();
                e.allowed = o.map(|o| joined(&o.allowed_models.0)).unwrap_or_default();
                e.excluded = o.map(|o| joined(&o.excluded_models.0)).unwrap_or_default();
                e.cost_tier = o
                    .and_then(|o| o.cost_tier.as_ref())
                    .and_then(|t| COST_TIERS.iter().position(|c| *c == wire_name(t)))
                    .unwrap_or(0);
                e.provider = o
                    .and_then(|o| o.provider.as_ref())
                    .and_then(|p| serde_json::to_string(p).ok())
                    .unwrap_or_default();
                e.constraints_error = None;
            }
        }
        self.edits
            .retain(|k, e| e.open || records.iter().any(|r| r.id.as_str() == k));
    }
    pub fn preparing_edit(&mut self, sequence: u64, action: &RouterConfigAction) {
        let RouterConfigAction::Connection {
            connection_id: Some(id),
            ..
        } = action
        else {
            return;
        };
        let id = id.as_str();
        if let Some(edit) = self.edits.get(id).filter(|edit| edit.open) {
            self.pending_edits.insert(
                sequence,
                PendingEdit {
                    id: id.into(),
                    draft: edit.clone(),
                    request_key: None,
                    frame: None,
                },
            );
        }
    }
    pub fn prepared_edit(&mut self, sequence: u64, frame: &[u8]) {
        if let Some(pending) = self.pending_edits.get_mut(&sequence) {
            pending.frame = Some(frame.to_vec());
            pending.request_key = sent_configure(frame).map(|(key, _)| key);
        }
    }
    pub fn edit_finished(&mut self, sequence: u64, successful: bool, unknown: bool) {
        if unknown {
            return;
        }
        if let Some(pending) = self.pending_edits.remove(&sequence) {
            if successful {
                self.refused_edits.remove(&pending.id);
                if let Some(edit) = self.edits.get_mut(&pending.id)
                    && *edit == pending.draft
                {
                    edit.open = false;
                }
            } else {
                self.refused_edits.insert(pending.id.clone(), pending);
            }
        }
    }
    /// Reconstruct only the non-secret edit from the client's original unresolved frame.
    /// The client retains and confirms those exact bytes and their original schema revision.
    pub fn restore_edit(&mut self, sequence: u64, frame: &[u8]) {
        let Some((
            request_key,
            RouterConfigAction::Connection {
                connection_id: Some(id),
                expected_revision,
                name,
                endpoint,
                local_free,
                open_router,
                ..
            },
        )) = sent_configure(frame)
        else {
            return;
        };
        let id = id.as_str();
        let mut edit = Edit {
            open: true,
            name: name.0,
            endpoint: endpoint.0,
            revision: expected_revision
                .map(|r| r.as_str().to_owned())
                .unwrap_or_default(),
            local_free: local_free.unwrap_or(false),
            local_free_changed: local_free.is_some(),
            ..Edit::default()
        };
        if let Some(c) = open_router {
            edit.allowed = joined(&c.allowed_models.0);
            edit.excluded = joined(&c.excluded_models.0);
            edit.cost_tier = c
                .cost_tier
                .map(|tier| wire_name(&tier))
                .and_then(|tier| COST_TIERS.iter().position(|t| *t == tier))
                .unwrap_or(0);
            edit.provider = c
                .provider
                .and_then(|p| serde_json::to_value(p).ok())
                .map(|p| p.to_string())
                .unwrap_or_default();
        }
        self.edits.insert(id.into(), edit.clone());
        self.pending_edits.insert(
            sequence,
            PendingEdit {
                id: id.into(),
                draft: edit,
                request_key: Some(request_key),
                frame: Some(frame.to_vec()),
            },
        );
    }
    /// Replaces the catalog (a complete load), keeping unsaved row edits.
    pub fn catalog_loaded(&mut self, models: Vec<RouteCatalogModel>) {
        self.catalog.replace(models);
        self.adopt_catalog();
    }
    /// Takes the catalog now shown into the row drafts, keeping unsaved edits.
    pub fn adopt_catalog(&mut self) {
        let models = &self.catalog.items;
        for m in models {
            let (stored, revision) = (ModelEdit::stored(m), m.revision.as_str().to_owned());
            match self.models.get_mut(m.id.as_str()) {
                Some(edit) => {
                    edit.read(stored, revision);
                    edit.settled(&[NOT_READ, NOT_LISTED]);
                }
                None => {
                    let edit = edit::Edit::new(stored, revision);
                    self.models.insert(m.id.as_str().to_owned(), edit);
                }
            }
        }
        self.models
            .retain(|k, e| e.is_unsaved() || models.iter().any(|m| m.id.as_str() == k));
    }

    /// Opens the row of a model, wherever on the page it is folded away.
    pub fn show_model(&mut self, id: &str) {
        self.rows.insert(id.to_owned(), (true, false));
        self.shown_model = Some(id.to_owned());
    }

    /// The models with an unsaved change, or one whose outcome is open.
    pub fn unsaved_models(&self) -> impl Iterator<Item = (&str, &edit::Edit<ModelEdit>)> {
        let all = self.models.iter().map(|(id, e)| (id.as_str(), e));
        all.filter(|(_, e)| e.is_unsaved())
    }
    /// What a restart must bring back of them.
    pub fn model_memory(&self) -> BTreeMap<String, edit::Edit<ModelEdit>> {
        let unsaved = self.unsaved_models();
        unsaved.map(|(id, e)| (id.to_owned(), e.clone())).collect()
    }
    pub fn restore_models(&mut self, saved: &BTreeMap<String, edit::Edit<ModelEdit>>) {
        let saved = saved.iter();
        self.models = saved
            .map(|(id, e)| (id.clone(), e.clone().restored()))
            .collect();
    }
    pub fn discard_models(&mut self) {
        self.models.values_mut().for_each(edit::Edit::discard);
        self.adopt_catalog();
    }
    /// The changes to send, each with the model it is for. A change that cannot be sent as it is
    /// stays with its reason, and the model's name is among the second list.
    pub fn model_changes(&mut self) -> (Vec<(String, String, RouterConfigAction)>, Vec<String>) {
        let (mut out, mut held) = (Vec::new(), Vec::new());
        for (id, edit) in &mut self.models {
            if !edit.is_dirty() || edit.is_pending() {
                continue;
            }
            let Some(m) = self.catalog.items.iter().find(|m| m.id.as_str() == id) else {
                let why = if self.catalog.loaded {
                    NOT_LISTED
                } else {
                    NOT_READ
                };
                edit.invalid(why.into());
                held.push(id.clone());
                continue;
            };
            let name = m.display_name.0.clone();
            if is_retired_claude_subscription(&wire_name(&m.endpoint_profile)) {
                edit.invalid(crate::routing::reason(CLAUDE_SUBSCRIPTION_RETIRED).into());
                held.push(name);
                continue;
            }
            match model_action(m, &edit.draft) {
                Ok(action) if edit.submit().is_some() => out.push((id.clone(), name, action)),
                Ok(_) => held.push(name),
                Err(why) => {
                    edit.invalid(why);
                    held.push(name);
                }
            }
        }
        (out, held)
    }
    pub fn saving_model(&mut self, sequence: u64, id: String) {
        self.model_saves.insert(sequence, id);
    }
    /// Whether another model's save is still running.
    pub fn saving_models(&self) -> bool {
        !self.model_saves.is_empty()
    }
    /// The outcome of the save `sequence`, when it is a model's: its name and whether it is
    /// saved. `None` for another change.
    pub fn model_saved(
        &mut self,
        sequence: u64,
        outcome: Result<(), &crate::ops::Failure>,
    ) -> Option<String> {
        use crate::ops::Failure;
        let running = self.model_saves.remove(&sequence);
        let id = running.or_else(|| self.open_saves.remove(&sequence))?;
        let edit = self.models.get_mut(&id);
        match outcome {
            Err(Failure::Unknown) => {
                if let Some(edit) = edit {
                    edit.unconfirmed();
                }
                self.open_saves.insert(sequence, id.clone());
            }
            outcome => match (edit, outcome) {
                (Some(edit), Ok(())) => edit.saved(None),
                (Some(edit), Err(e)) => edit.refused(e.describe(), is_conflict(e)),
                (None, _) => {}
            },
        }
        let m = self.catalog.items.iter().find(|m| m.id.as_str() == id);
        Some(m.map_or(id, |m| m.display_name.0.clone()))
    }
    /// A configuration command restored unconfirmed at launch, when it saves a model.
    pub fn restore_model_save(&mut self, sequence: u64, frame: &[u8]) {
        if let Some((_, RouterConfigAction::Model { model, .. })) = sent_configure(frame)
            && let Some(edit) = self.models.get_mut(model.id.as_str())
        {
            edit.in_flight();
            self.open_saves.insert(sequence, model.id.as_str().into());
        }
    }

    /// What concerns every part of the panel: work in progress, the last outcome, the secret store
    /// and Reload. Settings draws it above the scrolled page, so an outcome is never out of view.
    /// Its first row is always there: one that came and went would move the focus of the fields
    /// below it.
    pub fn status_ui(&mut self, ui: &mut Ui, actions: &mut Vec<ConnectionAction>) {
        ui.horizontal_wrapped(|ui| {
            if widgets::secondary_button(ui, "Reload").clicked() {
                actions.push(ConnectionAction::Reload);
            }
            for (_, b) in &self.busy {
                chip(ui, format!("{b}…"), Tone::Accent);
            }
        });
        if let Some((tone, text)) = &self.message {
            chip(ui, text.clone(), *tone);
        }
        // The fallback follows the facility's own state (any path that hit it: staging a key,
        // a sign-in, a refresh), never the wording of a message.
        if let Some(s) = &self.secret_store
            && !s.session_only
            && let Some(why) = &s.unavailable
        {
            chip(
                ui,
                format!("The secret store is unavailable: {why}"),
                Tone::Bad,
            );
            if ui
                .button(SESSION_ONLY_LABEL)
                .on_hover_text("Nothing is written to disk; you sign in again after a restart.")
                .clicked()
            {
                actions.push(ConnectionAction::UseSessionOnly);
            }
        }
        if let Some(e) = &self.connections.error {
            chip(
                ui,
                format!("Connections could not be loaded: {e}"),
                Tone::Bad,
            );
        }
    }

    /// Draws one part of the panel in the caller's scroll area, below [`Self::status_ui`].
    pub fn ui(
        &mut self,
        ui: &mut Ui,
        view: ConnectionsView,
        now_ms: i64,
        actions: &mut Vec<ConnectionAction>,
    ) {
        match view {
            ConnectionsView::Connections => self.connections_ui(ui, now_ms, actions),
            ConnectionsView::Models => self.catalog_ui(ui, actions),
            ConnectionsView::Embeddings => {
                let records = self.connections.items.clone();
                self.embedding_spaces
                    .ui(ui, &records, self.busy.is_empty(), actions);
                ui.add_space(16.0);
                self.decisions_ui(ui, &records, actions);
            }
        }
    }

    fn connections_ui(&mut self, ui: &mut Ui, now_ms: i64, actions: &mut Vec<ConnectionAction>) {
        widgets::section_title(ui, "CLI accounts", "");
        widgets::row_group(ui, |ui| {
            for (i, provider) in HostedProvider::ALL.into_iter().enumerate() {
                ui.push_id(provider, |ui| {
                    self.hosted_account_ui(ui, provider, i > 0, actions)
                });
            }
        });
        ui.add_space(16.0);
        let stored = match &self.secret_store {
            Some(s) if s.session_only => {
                format!("Credentials are kept in {} for this session only.", s.name)
            }
            Some(s) => format!(
                "Credentials are kept in {}, never in the workspace.",
                s.name
            ),
            None => String::new(),
        };
        widgets::section_title(ui, "Your connections", &stored);
        if !self.connections.loaded {
            widgets::caption(ui, "Loading provider connections…");
        } else if self.connections.items.is_empty() {
            widgets::caption(ui, "No API, endpoint, or Codex connection has been added.");
        }
        let records = self.connections.items.clone();
        if !records.is_empty() {
            widgets::row_group(ui, |ui| {
                for (i, r) in records.iter().enumerate() {
                    ui.push_id(r.id.as_str(), |ui| {
                        self.connection_ui(ui, r, i > 0, now_ms, actions);
                    });
                }
            });
        }
        if self.connections.loaded {
            for (id, edit) in &mut self.edits {
                if edit.open && !self.connections.items.iter().any(|r| r.id.as_str() == id) {
                    ui.push_id(("missing-connection-edit", id), |ui| {
                        ui.group(|ui| {
                            ui.strong("Captured edit for a connection no longer listed");
                            ui.label(format!("{} · captured revision {}", id, edit.revision));
                            ui.label(format!("Name: {} · endpoint: {}", edit.name, edit.endpoint));
                            if edit.local_free_changed {
                                ui.label(format!(
                                    "Proposed local/free policy: {}",
                                    if edit.local_free { "On" } else { "Off" }
                                ));
                            }
                            let pending = self.pending_edits.values().find(|p| p.id == *id);
                            if let Some(pending) = pending {
                                ui.label(format!(
                                    "Awaiting the original submitted change {}",
                                    pending.request_key.as_deref().unwrap_or("being prepared")
                                ));
                            }
                            if ui
                                .add_enabled(
                                    pending.is_none(),
                                    egui::Button::new("Close retained connection draft"),
                                )
                                .clicked()
                            {
                                edit.open = false;
                            }
                        });
                    });
                }
            }
        }
        self.add_ui(ui, actions);
        self.removal_ui(ui, actions);
    }

    fn hosted_account_ui(
        &mut self,
        ui: &mut Ui,
        provider: HostedProvider,
        divided: bool,
        actions: &mut Vec<ConnectionAction>,
    ) {
        let checking = self.checking_hosted_accounts.contains(&provider);
        let account = self.hosted_accounts.get(&provider);
        let caption = if checking {
            "Checking account…"
        } else {
            account.map_or("Account status unchecked", |account| account.status)
        };
        let open = self.hosted_sign_in == Some(provider);
        let row = widgets::Row {
            title: provider.name(),
            caption,
            divided,
            pinned: true,
            ..Default::default()
        };
        let mut toggle = false;
        row.show(ui, None, &mut toggle, |ui, toggle| {
            ui.horizontal_wrapped(|ui| {
                if widgets::named(
                    ui.add_enabled(!checking, egui::Button::new("Check account")),
                    egui::Role::Button,
                    &format!("Check {} account", provider.name()),
                ).clicked() {
                    actions.push(ConnectionAction::CheckHostedAccount(provider));
                }
                *toggle = account.is_some_and(|account| account.sign_in_command.is_some())
                    && widgets::named(
                        ui.button("Sign in or repair"),
                        egui::Role::Button,
                        &format!("Sign in or repair {}", provider.name()),
                    ).clicked();
            });
        }, |ui, _| {
            if let Some(account) = account {
                widgets::caption(ui, account.guidance);
            }
            if open
                && let Some(command) = account.and_then(|account| account.sign_in_command.as_ref())
            {
                widgets::caption(ui, "Run this command in Terminal. Complete the provider’s sign-in, then select Check account.");
                ui.label(RichText::new(command).monospace());
                if widgets::named(
                    ui.button("Copy sign-in command"),
                    egui::Role::Button,
                    &format!("Copy {} sign-in command", provider.name()),
                ).clicked() {
                    ui.ctx().copy_text(command.clone());
                }
                match provider {
                    HostedProvider::ClaudeCode => {
                        ui.hyperlink_to("Open Claude usage settings", "https://claude.ai/settings/usage");
                    }
                    HostedProvider::Antigravity => {
                        ui.hyperlink_to("Antigravity account recovery", "https://antigravity.google/docs/cli/install/");
                    }
                }
            }
        });
        if toggle {
            self.hosted_sign_in = (!open).then_some(provider);
        }
    }

    /// Confirms removing a connection together with the models discovered through it.
    fn removal_ui(&mut self, ui: &mut Ui, actions: &mut Vec<ConnectionAction>) {
        if let Some(removal) = self.pending_removal.take() {
            let modal = egui::Modal::new(egui::Id::unique("confirm-provider-connection-removal"))
                .show(ui.ctx(), |ui| {
                    ui.heading("Remove provider connection?");
                    let count = removal.discovered_models;
                    if count == 1 {
                        ui.label("1 discovered model is still bound to this connection. Removing this connection will remove that model. Are you sure?");
                    } else {
                        ui.label(format!("{count} discovered models are still bound to this connection. Removing this connection will remove those models. Are you sure?"));
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            Some(false)
                        } else if ui.button("Remove connection and models").clicked() {
                            Some(true)
                        } else {
                            None
                        }
                    }).inner
                });
            match modal.inner {
                Some(true) => actions.push(ConnectionAction::Configure {
                    label: "Removing the connection and discovered models".into(),
                    action: RouterConfigAction::RemoveConnectionWithDiscoveredModels {
                        connection_id: removal.connection,
                        expected_revision: removal.revision,
                        binding_digest: removal.binding_digest,
                    },
                    key: None,
                }),
                None if !modal.should_close() => self.pending_removal = Some(removal),
                _ => {}
            }
        }
    }

    fn connection_ui(
        &mut self,
        ui: &mut Ui,
        r: &ConnectionRecord,
        divided: bool,
        now_ms: i64,
        actions: &mut Vec<ConnectionAction>,
    ) {
        let id = r.id.as_str().to_owned();
        let wire_profile = wire_name(&r.profile);
        let p = profile(&wire_profile);
        let retired = is_retired_claude_subscription(&wire_profile);
        let sign_in_needed = !retired
            && p.is_some_and(|p| p.oauth())
            && matches!(
                r.lifecycle.as_ref().map(wire_name).as_deref(),
                Some("Disconnected" | "ReauthenticationRequired")
            );
        // What needs the user is shown without asking; an open editor or sign-in stays visible.
        let pinned =
            !retired && (r.sign_in.is_some() || self.edits.get(&id).is_some_and(|e| e.open));
        let needs_user = sign_in_needed || (!retired && r.healthy == Some(false));
        let before = match self.rows.get(&id) {
            Some((open, needed)) if *needed || !needs_user => *open,
            _ => needs_user,
        };
        let mut open = before;
        let mut caption = profile_label(&wire_profile).to_owned();
        if let Some(n) = &r.discovered_model_count {
            let s = if n.get() == 1 { "" } else { "s" };
            caption.push_str(&format!(" · {} model{s}", n.get()));
        }
        // Embedding and decision models are not in the conversational catalog.
        let in_catalog = !matches!(wire_profile.as_str(), "Embedding" | "SystemOne");
        let mut show_models = false;
        widgets::Row {
            id: r.id.as_str(),
            title: &r.name.0,
            caption: &caption,
            divided,
            pinned,
            ..Default::default()
        }
        .show(
            ui,
            Some(&mut open),
            &mut (),
            |ui, _| {
                if in_catalog && r.discovered_model_count.is_some() {
                    let b = widgets::secondary_button(ui, "View models");
                    show_models = b.clicked();
                    named(
                        b,
                        egui::Role::Button,
                        format!("View models of {}", r.name.0),
                    );
                }
                let (text, tone) = connection_status(r);
                chip(ui, text, tone);
            },
            |ui, _| self.connection_details_ui(ui, r, now_ms, actions),
        );
        if open != before {
            self.rows.insert(id, (open, needs_user));
        }
        if show_models {
            actions.push(ConnectionAction::ShowModels);
        }
    }

    fn connection_details_ui(
        &mut self,
        ui: &mut Ui,
        r: &ConnectionRecord,
        now_ms: i64,
        actions: &mut Vec<ConnectionAction>,
    ) {
        let id = r.id.as_str().to_owned();
        let revision = r.revision.get().to_string();
        if is_retired_claude_subscription(&wire_name(&r.profile)) {
            widgets::caption(
                ui,
                "This connection and its model records are kept for history.",
            );
            widgets::caption(
                ui,
                "Use the Claude Code account above for Claude subscription access.",
            );
            return;
        }
        let p = profile(&wire_name(&r.profile));
        let mut facts: Vec<(&str, String)> = Vec::new();
        let mut test = match r.healthy {
            Some(true) => "Test passed".to_owned(),
            Some(false) => "Test failed".to_owned(),
            None => "Not tested yet".to_owned(),
        };
        if let Some(t) = &r.checked_at_ms {
            test.push_str(&format!(" · checked {}", ago(now_ms, t.get())));
        }
        facts.push(("Last test", test));
        let mut credential = if r.credential_ref.is_some() {
            format!(
                "Credential stored (revision {})",
                r.credential_revision.as_ref().map_or(0, |c| c.get())
            )
        } else {
            "No credential stored".into()
        };
        if let Some(t) = &r.access_expires_at_ms {
            credential.push_str(&if t.get() > now_ms {
                format!(" · access token valid for {}", about(t.get() - now_ms))
            } else {
                " · access token expired (refreshed at its next use)".into()
            });
        }
        facts.push(("Credential", credential));
        facts.push((
            "Billing",
            if p.is_some_and(|p| p.subscription) {
                "Subscription billing"
            } else {
                "API billing"
            }
            .into(),
        ));
        if let Some(e) = &r.endpoint {
            facts.push(("Endpoint", e.0.clone()));
        }
        if let Some(n) = &r.discovered_model_count {
            let mut models = format!("{} models discovered", n.get());
            // The other kinds' models are listed on the Models page.
            if matches!(wire_name(&r.profile).as_str(), "Embedding" | "SystemOne")
                && let Some(ids) = &r.discovered_model_ids
            {
                let names: Vec<&str> = ids.0.iter().map(|t| t.0.as_str()).take(12).collect();
                if !names.is_empty() {
                    let more = if ids.0.len() > names.len() {
                        ", …"
                    } else {
                        ""
                    };
                    models.push_str(&format!(": {}{more}", names.join(", ")));
                }
            }
            facts.push(("Models", models));
        }
        widgets::facts(ui, facts);
        if r.enabled == Some(false) {
            widgets::caption(ui, "Turned off: not used for routing.");
        }
        if let Some(reason) = &r.state_reason {
            widgets::caption(ui, reason.0.clone());
        }
        let Some(p) = p else {
            return;
        };
        if let Some(ch) = &r.sign_in {
            Self::challenge_ui(ui, ch);
        }
        ui.horizontal_wrapped(|ui| {
            match p.auth {
                Auth::DeviceCode if r.sign_in.is_none() => {
                    let label = if r.credential_ref.is_some() {
                        "Sign in again"
                    } else {
                        "Sign in"
                    };
                    if ui.button(label).clicked() {
                        actions.push(sign_in(
                            &r.id,
                            AccountAction::BeginSignIn,
                            None,
                            "Starting sign-in",
                        ));
                    }
                }
                _ => {}
            }
            if r.credential_ref.is_some() || !p.needs_credential() {
                if ui.button("Test connection").clicked() {
                    actions.push(sign_in(
                        &r.id,
                        AccountAction::Inspect,
                        None,
                        "Testing the connection",
                    ));
                }
                if ui.button("Refresh models").clicked() {
                    actions.push(sign_in(&r.id, AccountAction::Refresh, None, "Refreshing"));
                }
            }
            if r.credential_ref.is_some() {
                let what = if p.oauth() { "Sign out" } else { "Remove key" };
                if ui.button(what).clicked() {
                    actions.push(sign_in(
                        &r.id,
                        AccountAction::Disconnect,
                        None,
                        "Removing the credential",
                    ));
                }
            }
            let e = self.edits.entry(id.clone()).or_default();
            let awaiting = self.pending_edits.values().any(|pending| pending.id == id);
            if ui
                .add_enabled(
                    !awaiting,
                    egui::Button::new(if e.open { "Close editor" } else { "Edit" }),
                )
                .clicked()
            {
                e.open = !e.open;
                if e.open {
                    e.revision = revision.clone();
                }
            }
            let enabled = r.enabled != Some(false);
            if ui
                .button(if enabled { "Turn off" } else { "Turn on" })
                .clicked()
            {
                let Some(action) = connection_action(
                    Some((&id, &revision)),
                    &r.name.0,
                    p.name,
                    r.endpoint.as_ref().map_or("", |u| u.0.as_str()),
                    Some(!enabled),
                    None,
                    None,
                ) else {
                    self.message = Some((Tone::Bad, INVALID_CHANGE.into()));
                    return;
                };
                actions.push(ConnectionAction::Configure {
                    label: if enabled {
                        "Turning the connection off".into()
                    } else {
                        "Turning the connection on".into()
                    },
                    action,
                    key: None,
                });
            }
            if ui.button("Remove connection").clicked() {
                match &r.removal_preview {
                    Some(preview) if preview.protected_model_count.get() > 0 => {
                        self.message = Some((Tone::Bad,
                            "Configured models still use this connection. Change their connection in Models or Embeddings & decisions settings before removing it.".into()));
                    }
                    Some(preview) if preview.discovered_model_count.get() > 0 => {
                        self.pending_removal = Some(ConnectionRemoval {
                            connection: r.id.clone(),
                            revision: r.revision.clone(),
                            binding_digest: preview.binding_digest.clone(),
                            discovered_models: preview.discovered_model_count.get(),
                        });
                    }
                    _ => actions.push(ConnectionAction::Configure {
                        label: "Removing the connection".into(),
                        action: RouterConfigAction::RemoveConnection {
                            connection_id: r.id.clone(),
                            expected_revision: r.revision.clone(),
                        },
                        key: None,
                    }),
                }
            }
        });
        if self.edits.get(&id).is_some_and(|e| e.open) {
            self.editor_ui(ui, r, p, &id, &revision, actions);
        }
    }

    fn decisions_ui(
        &mut self,
        ui: &mut Ui,
        connections: &[ConnectionRecord],
        actions: &mut Vec<ConnectionAction>,
    ) {
        widgets::section_title(
            ui,
            "SystemOne decisions",
            "Models that answer typed questions, with their question types and limits.",
        );
        if let Some(error) = &self.decision_models.error {
            chip(ui, error.clone(), Tone::Bad);
        }
        ui.add_space(4.0);
        let models = self.decision_models.items.clone();
        let serving: Vec<_> = connections
            .iter()
            .filter(|connection| wire_name(&connection.profile) == "SystemOne")
            .cloned()
            .collect();
        widgets::row_group(ui, |ui| {
            for (i, model) in models.iter().enumerate() {
                ui.push_id(model.id.as_str(), |ui| {
                    self.decision_model_ui(ui, model, i > 0, &serving, actions);
                });
            }
            self.add_decision_model_ui(ui, !models.is_empty(), &serving, actions);
            self.decision_request_ui(ui, actions);
        });
    }

    fn decision_model_ui(
        &mut self,
        ui: &mut Ui,
        model: &DecisionCatalogModel,
        divided: bool,
        serving: &[ConnectionRecord],
        actions: &mut Vec<ConnectionAction>,
    ) {
        let editing = |s: &Self| {
            let draft = s.decision_draft.as_ref();
            draft.is_some_and(|d| d.revision.is_some() && d.id == model.id.as_str())
        };
        let mut open = editing(self);
        let before = open;
        // An edit is never folded away.
        let stored = DecisionDraft::from_model(model);
        let draft = self.decision_draft.as_ref();
        let changed = open && draft.is_some_and(|d| !d.shows(&stored));
        let pooled = model
            .decision_policy
            .as_ref()
            .is_some_and(|p| p.pool_member);
        let mut caption = model.id.as_str().to_owned();
        if pooled {
            caption.push_str(" · in the decision pool");
        }
        if let Some(retry) = &model.retry_at_ms {
            let at = widgets::local_time_seconds(retry.get());
            caption.push_str(&format!(" · retry after {at}"));
        }
        let available = model.available == Some(true);
        let reason = model.availability_reason.as_ref().map(|r| r.0.as_str());
        let row = widgets::Row {
            id: model.id.as_str(),
            title: &model.display_name.0,
            caption: &caption,
            divided,
            pinned: changed,
            ..Default::default()
        };
        row.show(
            ui,
            Some(&mut open),
            &mut (&mut *self, &mut *actions),
            |ui, _| {
                if available {
                    chip(ui, "Available", Tone::Good);
                } else {
                    chip(ui, reason.unwrap_or("Unavailable"), Tone::Neutral);
                }
            },
            |ui, (s, actions)| {
                widgets::facts(ui, [("Revision", model.revision.get().to_string())]);
                s.decision_form_ui(ui, serving, actions);
            },
        );
        // A saved model closes its own editor.
        if open != before {
            self.decision_draft = open.then(|| DecisionDraft::from_model(model));
        }
    }

    fn add_decision_model_ui(
        &mut self,
        ui: &mut Ui,
        divided: bool,
        serving: &[ConnectionRecord],
        actions: &mut Vec<ConnectionAction>,
    ) {
        let adding = self
            .decision_draft
            .as_ref()
            .is_some_and(|d| d.revision.is_none());
        let row = widgets::Row {
            title: "Add a decision model",
            caption: if serving.is_empty() {
                "Add a SystemOne endpoint in Provider connections settings first."
            } else {
                "A model your SystemOne endpoint serves."
            },
            divided,
            pinned: adding,
            ..Default::default()
        };
        row.show(
            ui,
            None,
            &mut (self, actions),
            |ui, (s, _)| {
                if adding {
                    let name = "Close decision model editor";
                    if widgets::named_button(ui, true, "Cancel", name) {
                        s.decision_draft = None;
                    }
                } else if widgets::named_button(
                    ui,
                    !serving.is_empty(),
                    "Add",
                    "Add decision model",
                ) {
                    s.decision_draft = Some(DecisionDraft::new(serving[0].id.clone()));
                }
            },
            |ui, (s, actions)| s.decision_form_ui(ui, serving, actions),
        );
    }

    fn decision_form_ui(
        &mut self,
        ui: &mut Ui,
        serving: &[ConnectionRecord],
        actions: &mut Vec<ConnectionAction>,
    ) {
        let Some(draft) = &mut self.decision_draft else {
            return;
        };
        let mut close = false;
        ui.add_enabled_ui(draft.revision.is_none(), |ui| {
            decision_field(ui, "Model ID", &mut draft.id)
        });
        decision_field(ui, "Display name", &mut draft.name);
        decision_field(ui, "Upstream model ID", &mut draft.upstream);
        egui::ComboBox::from_id_salt("decision-connection")
            .selected_text(draft.connection.as_str())
            .show_ui(ui, |ui| {
                for connection in serving {
                    ui.selectable_value(
                        &mut draft.connection,
                        connection.id.clone(),
                        &connection.name.0,
                    );
                }
            });
        ui.horizontal_wrapped(|ui| {
            for (index, name) in ["Choice", "Noul", "Score", "Box"].into_iter().enumerate() {
                ui.checkbox(&mut draft.kinds[index], name);
            }
            ui.checkbox(&mut draft.images, "Images");
            ui.checkbox(&mut draft.videos, "Videos");
        });
        ui.checkbox(&mut draft.enabled, "Enabled");
        ui.checkbox(&mut draft.pooled, "Include in decision pool");
        decision_field(ui, "Maximum input bytes", &mut draft.input_limit);
        decision_field(ui, "Maximum questions", &mut draft.question_limit);
        decision_field(ui, "Maximum batch bytes", &mut draft.batch_limit);
        let action = draft.action();
        if ui
            .add_enabled(
                action.is_some() && self.busy.is_empty(),
                egui::Button::new("Save decision model"),
            )
            .clicked()
            && let Some(action) = action
        {
            actions.push(ConnectionAction::Configure {
                label: "Saving decision model".into(),
                action,
                key: None,
            });
            close = true;
        }
        // The row of a new model has its own Cancel.
        if draft.revision.is_some() && ui.button("Close decision model editor").clicked() {
            close = true;
        }
        if close {
            self.decision_draft = None;
        }
    }

    fn decision_request_ui(&mut self, ui: &mut Ui, actions: &mut Vec<ConnectionAction>) {
        let mut open = self.decision_request_open;
        let row = widgets::Row {
            title: "Run a decision",
            caption: "Send one request and read its recorded result.",
            divided: true,
            ..Default::default()
        };
        row.show(
            ui,
            Some(&mut open),
            self,
            |ui, s| {
                if s.decision_operation.is_some() {
                    chip(ui, "Waiting for its result", Tone::Accent);
                }
            },
            |ui, s| {
                let raw = s.decision_request.get_or_insert_with(|| {
                    serde_json::to_string_pretty(&serde_json::json!({
                        "usePool": true, "state": "",
                        "questions": [
                            {"name": "answer", "question": {"kind": "Noul", "instructions": ""}}
                        ],
                        "images": [], "videos": [], "timeoutMs": "30000"
                    }))
                    .expect("decision request template")
                });
                let label = ui.label("Decision request JSON");
                let field = egui::TextEdit::multiline(raw)
                    .code_editor()
                    .desired_rows(8)
                    .desired_width(f32::INFINITY);
                ui.add(field).labelled_by(label.id);
                let input =
                    serde_json::from_str::<devworks_core::operations::router::DecideInput>(raw);
                if let Err(error) = &input {
                    ui.label(error.to_string());
                }
                ui.horizontal(|ui| {
                    let can = input.is_ok() && s.decision_operation.is_none();
                    if ui
                        .add_enabled(can, egui::Button::new("Run decision"))
                        .clicked()
                        && let Ok(input) = input
                    {
                        actions.push(ConnectionAction::Decide(Box::new(input)));
                    }
                    if let Some(operation) = &s.decision_operation
                        && ui.button("Check decision result").clicked()
                    {
                        actions.push(ConnectionAction::DecisionCompletion(operation.clone()));
                    }
                });
                if let Some(output) = &s.decision_output {
                    ui.label(output);
                }
            },
        );
        self.decision_request_open = open;
    }

    fn challenge_ui(ui: &mut Ui, ch: &devworks_core::protocol::records::SignInChallenge) {
        if let Some(code) = &ch.user_code {
            let url = ch
                .verification_url
                .as_ref()
                .map(|u| u.0.clone())
                .unwrap_or_default();
            ui.label(format!(
                "Open {url} in your browser, sign in to ChatGPT and enter:"
            ));
            ui.label(RichText::new(&code.0).monospace().size(20.0));
            ui.hyperlink_to("Open the sign-in page", url);
            widgets::caption(
                ui,
                "DevWorks finishes the sign-in as soon as the code is approved.",
            );
        }
    }

    fn editor_ui(
        &mut self,
        ui: &mut Ui,
        r: &ConnectionRecord,
        p: &'static Profile,
        id: &str,
        revision: &str,
        actions: &mut Vec<ConnectionAction>,
    ) {
        if let Some(refused) = self.refused_edits.get(id) {
            ui.collapsing("Last refused connection edit", |ui| {
                ui.label(format!(
                    "Submitted change {} · captured revision {}",
                    refused.request_key.as_deref().unwrap_or("not admitted"),
                    refused.draft.revision
                ));
                ui.label(format!(
                    "Name: {} · endpoint: {}",
                    refused.draft.name, refused.draft.endpoint
                ));
                ui.label(if refused.draft.local_free_changed {
                    if refused.draft.local_free {
                        "Proposed local/free policy: On"
                    } else {
                        "Proposed local/free policy: Off"
                    }
                } else {
                    "Local/free policy: preserved"
                });
                if refused.frame.is_some() {
                    widgets::caption(ui, "The original submitted change is retained.");
                }
            });
        }
        let pending = self.pending_edits.values().find(|pending| pending.id == id);
        let awaiting = pending.is_some();
        if let Some(pending) = pending {
            widgets::caption(
                ui,
                format!(
                    "Awaiting confirmation for connection edit {}. The exact submitted change is retained; a second save is unavailable.",
                    pending.request_key.as_deref().unwrap_or("being prepared")
                ),
            );
        }
        let e = self.edits.entry(id.to_owned()).or_default();
        let stale = e.revision != revision;
        if stale {
            ui.colored_label(
                crate::theme::AMBER,
                "The stored connection changed. Your captured draft is preserved.",
            );
            ui.label(format!(
                "Stored revision {} · name: {} · endpoint: {} · local/free policy: {}",
                revision,
                r.name.0,
                r.endpoint.as_ref().map_or("Not recorded", |u| u.0.as_str()),
                match r.local_free {
                    Some(true) => "On",
                    Some(false) => "Off",
                    None => "Not recorded",
                }
            ));
            if ui
                .add_enabled(
                    !awaiting,
                    egui::Button::new("Review and use current connection revision"),
                )
                .clicked()
            {
                e.revision = revision.into();
                if !e.local_free_changed {
                    e.local_free = r.local_free.unwrap_or(false);
                }
            }
        }
        widgets::caption(
            ui,
            format!("Editing captured connection revision {}", e.revision),
        );
        field(
            ui,
            "Name",
            &format!("{} name", r.name.0),
            &mut e.name,
            false,
        );
        field(
            ui,
            "Endpoint",
            &format!("{} endpoint", r.name.0),
            &mut e.endpoint,
            false,
        );
        if matches!(p.auth, Auth::ApiKey { .. }) {
            let shown = if r.credential_ref.is_some() {
                "Replace key"
            } else {
                "API key"
            };
            field(ui, shown, &format!("{} key", r.name.0), &mut e.key, true);
        }
        let local_free = ui.checkbox(
            &mut e.local_free,
            format!("Local or free endpoint · {}", r.name.0),
        );
        e.local_free_changed |= local_free.changed();
        widgets::caption(
            ui,
            "Explicit cost classification for this connection; requests remain attributed.",
        );
        let open_router = p.name == "OpenRouterChat";
        if open_router {
            ui.label(RichText::new("OpenRouter constraints").strong());
            field(
                ui,
                "Allowed models (patterns, comma separated; empty allows all)",
                &format!("{} allowed models", r.name.0),
                &mut e.allowed,
                false,
            );
            field(
                ui,
                "Excluded models (patterns, comma separated)",
                &format!("{} excluded models", r.name.0),
                &mut e.excluded,
                false,
            );
            let shown = match COST_TIERS[e.cost_tier.min(COST_TIERS.len() - 1)] {
                "" => "OpenRouter default",
                t => t,
            };
            egui::ComboBox::from_label("Auto-router cost tier")
                .selected_text(shown)
                .show_ui(ui, |ui| {
                    for (i, t) in COST_TIERS.iter().enumerate() {
                        let label = if t.is_empty() {
                            "OpenRouter default"
                        } else {
                            t
                        };
                        ui.selectable_value(&mut e.cost_tier, i, label);
                    }
                });
            ui.label("Provider routing (OpenRouter provider object, JSON)");
            let provider = ui.add(
                egui::TextEdit::multiline(&mut e.provider)
                    .desired_rows(3)
                    .hint_text(r#"{"order": ["anthropic"], "allowFallbacks": false}"#),
            );
            named(
                provider,
                egui::Role::MultilineTextInput,
                format!("{} provider routing", r.name.0),
            );
            if let Some(err) = &e.constraints_error {
                chip(ui, err.clone(), Tone::Bad);
            }
        }
        widgets::caption(
            ui,
            "Changing the endpoint's host drops the stored credential: a key is never sent to \
             another origin.",
        );
        if ui
            .add_enabled(
                !awaiting && e.revision == revision,
                egui::Button::new("Save connection"),
            )
            .clicked()
        {
            let open_router = if open_router {
                match constraints_of_edit(e) {
                    Ok(c) => {
                        e.constraints_error = None;
                        Some(c)
                    }
                    Err(err) => {
                        e.constraints_error = Some(err);
                        return;
                    }
                }
            } else {
                None
            };
            let Some(action) = connection_action(
                Some((id, &e.revision)),
                e.name.trim(),
                p.name,
                e.endpoint.trim(),
                None,
                e.local_free_changed.then_some(e.local_free),
                open_router,
            ) else {
                e.constraints_error = Some(INVALID_CHANGE.into());
                return;
            };
            let key = submitted_key(p, &mut e.key);
            actions.push(ConnectionAction::ConfigureEdit {
                label: "Saving the connection".into(),
                action,
                key,
            });
        }
    }

    fn add_ui(&mut self, ui: &mut Ui, actions: &mut Vec<ConnectionAction>) {
        // The name of a connection that is now listed is done with.
        if self.adding.is_none()
            && self
                .connections
                .items
                .iter()
                .any(|c| c.name.0 == self.add_name.trim())
        {
            self.add_name.clear();
        }
        for (title, kinds) in KINDS {
            ui.add_space(16.0);
            widgets::section_title(ui, title, "");
            widgets::row_group(ui, |ui| {
                for (row, name) in kinds.iter().enumerate() {
                    let index = PROFILES.iter().position(|p| p.name == *name);
                    let index = index.expect("every offered kind is a profile");
                    let chosen = self.adding == Some(index);
                    let label = PROFILES[index].label;
                    let mut clicked = false;
                    widgets::Row {
                        title: label,
                        caption: kind_caption(name),
                        divided: row > 0,
                        pinned: chosen,
                        ..Default::default()
                    }
                    .show(
                        ui,
                        None,
                        &mut (),
                        |ui, _| {
                            let (text, what) = if chosen {
                                ("Cancel", format!("Cancel adding {label}"))
                            } else {
                                ("Add", format!("Add {label}"))
                            };
                            let b = ui.button(text);
                            clicked = b.clicked();
                            named(b, egui::Role::Button, what);
                        },
                        |ui, _| self.add_form_ui(ui, actions),
                    );
                    if clicked {
                        self.choose_kind((!chosen).then_some(index));
                    }
                }
            });
        }
    }

    /// Opens the form of a kind, or closes it. A key typed for another kind, or into a form that
    /// was closed, is never kept behind a hidden field.
    fn choose_kind(&mut self, kind: Option<usize>) {
        self.add_key.clear();
        self.adding = kind;
        if let Some(i) = kind
            && i != self.add_profile
        {
            self.add_profile = i;
            self.add_endpoint = PROFILES[i].default_endpoint.to_owned();
        }
    }

    fn add_form_ui(&mut self, ui: &mut Ui, actions: &mut Vec<ConnectionAction>) {
        let p = PROFILES[self.add_profile.min(PROFILES.len() - 1)];
        if is_retired_claude_subscription(p.name) {
            return;
        }
        if self.add_endpoint.is_empty() {
            self.add_endpoint = p.default_endpoint.to_owned();
        }
        field(ui, "Name", NEW_NAME_LABEL, &mut self.add_name, false);
        field(
            ui,
            "Endpoint",
            NEW_ENDPOINT_LABEL,
            &mut self.add_endpoint,
            false,
        );
        match p.auth {
            Auth::ApiKey { required } => {
                let shown = if required {
                    "API key"
                } else {
                    "API key (optional)"
                };
                field(ui, shown, NEW_KEY_LABEL, &mut self.add_key, true);
            }
            Auth::DeviceCode => widgets::caption(
                ui,
                "Sign in with a device code after adding it (your ChatGPT subscription).",
            ),
            Auth::AuthorizationCode => return,
        }
        ui.checkbox(&mut self.add_local_free, "Local or free to use")
            .on_hover_text("Its requests are recorded without a price.");
        let ready = !self.add_name.trim().is_empty() && !self.add_endpoint.trim().is_empty();
        if ui
            .add_enabled(ready, egui::Button::new(ADD_LABEL))
            .clicked()
        {
            // Only a kind that takes a key sends one (and so writes it to the secret store).
            let key = submitted_key(&p, &mut self.add_key);
            match connection_action(
                None,
                self.add_name.trim(),
                p.name,
                self.add_endpoint.trim(),
                None,
                Some(self.add_local_free),
                None,
            ) {
                Some(action) => {
                    actions.push(ConnectionAction::Configure {
                        label: "Adding the connection".into(),
                        action,
                        key,
                    });
                    self.adding = None;
                }
                None => self.message = Some((Tone::Bad, INVALID_CHANGE.into())),
            }
        }
    }

    /// The connections as the model rows need them, read once for all rows.
    fn servers(&self) -> Vec<Server> {
        self.connections
            .items
            .iter()
            .map(|c| Server {
                id: c.id.as_str().to_owned(),
                name: c.name.0.clone(),
                profile: wire_name(&c.profile),
                // The router sends nothing to a connection in one of these states. The others
                // pass by themselves.
                usable: !is_retired_claude_subscription(&wire_name(&c.profile))
                    && c.enabled != Some(false)
                    && !matches!(
                        c.lifecycle,
                        Some(
                            ConnectionLifecycle::Disabled
                                | ConnectionLifecycle::Disconnected
                                | ConnectionLifecycle::ReauthenticationRequired
                        )
                    ),
            })
            .collect()
    }

    fn catalog_ui(&mut self, ui: &mut Ui, actions: &mut Vec<ConnectionAction>) {
        if let Some(e) = &self.catalog.error {
            chip(ui, e.clone(), Tone::Bad);
        }
        if !self.catalog.loaded && self.catalog.items.is_empty() {
            widgets::caption(ui, "Loading models…");
        }
        let catalog = self.catalog.items.clone();
        let current = |m: &RouteCatalogModel| -> Vec<String> {
            let ids = m.resolves_to_model_ids.iter().flat_map(|ids| &ids.0);
            ids.map(|id| {
                catalog
                    .iter()
                    .find(|m| &m.id == id)
                    .map_or_else(|| id.as_str().to_owned(), |m| m.display_name.0.clone())
            })
            .collect()
        };
        // A model its provider does not list, or that no usable connection serves, cannot be used.
        // One whose inventory is not confirmed yet still can.
        let servers = self.servers();
        let mut latest = Vec::new();
        let mut served: Vec<(String, Vec<ModelRow>)> = Vec::new();
        let mut waiting = Vec::new();
        for m in &catalog {
            let alias = crate::routing::is_latest(m);
            let profile = wire_name(&m.endpoint_profile);
            if alias {
                let names = current(m);
                if !names.is_empty() {
                    latest.push((m, names));
                    continue;
                }
            }
            let lacks = match &m.availability_reason {
                Some(why) => crate::routing::reason(&why.0).to_owned(),
                None => "not confirmed by the provider yet".to_owned(),
            };
            let place = if is_retired_claude_subscription(&profile) {
                Err(crate::routing::reason(CLAUDE_SUBSCRIPTION_RETIRED).to_owned())
            } else if alias {
                Err(format!("no current version · {lacks}"))
            } else if !self.connections.loaded {
                // Nothing is known about the connections: their models are not called unavailable.
                Ok("your connections".to_owned())
            } else {
                serving(&servers, m, &profile)
            };
            let (group, reason) = match place {
                Ok(name) if m.available == Some(true) => (Some(name), None),
                Ok(name) if m.available.is_none() => (Some(name), Some(lacks)),
                Ok(_) => (None, Some(lacks)),
                Err(why) => (None, Some(why)),
            };
            let row = ModelRow {
                model: m,
                profile,
                alias,
                reason,
            };
            match group {
                Some(name) => match served.iter_mut().find(|(n, _)| *n == name) {
                    Some((_, rows)) => rows.push(row),
                    None => served.push((name, vec![row])),
                },
                None => waiting.push(row),
            }
        }
        if !latest.is_empty() {
            widgets::section_title(
                ui,
                "Latest versions",
                "Use these in tiers and you never have to update them.",
            );
            widgets::row_group(ui, |ui| {
                for (i, (m, names)) in latest.iter().enumerate() {
                    widgets::Row {
                        id: m.id.as_str(),
                        title: &m.display_name.0,
                        caption: &format!("Current: {}", names.join(", ")),
                        divided: i > 0,
                        ..Default::default()
                    }
                    .show(ui, None, &mut (), |_, _| {}, |_, _| {});
                }
            });
        }
        for (name, models) in &served {
            ui.add_space(16.0);
            widgets::section_title(ui, &format!("From {name}"), "");
            self.model_rows_ui(ui, models, &servers);
        }
        if !waiting.is_empty() {
            ui.add_space(16.0);
            // An edit is never folded away.
            let wanted = self.shown_model.take();
            let edited = waiting.iter().any(|row| {
                let id = row.model.id.as_str();
                self.model_edited(id) || wanted.as_deref() == Some(id)
            });
            egui::CollapsingHeader::new(format!("Not available yet · {}", waiting.len()))
                .id_salt("waiting-models")
                .open(edited.then_some(true))
                .show(ui, |ui| {
                    self.model_rows_ui(ui, &waiting, &servers);
                });
        }
        self.missing_models_ui(ui);
        ui.add_space(16.0);
        let title = "Add a model by hand";
        let wanted = widgets::is_wanted(ui.ctx(), title);
        let custom = egui::CollapsingHeader::new(title)
            .id_salt("custom-model")
            .open(wanted.then_some(true))
            .show(ui, |ui| self.new_model_ui(ui, actions));
        widgets::show_if_wanted(&custom.header_response, title);
    }

    fn model_edited(&self, key: &str) -> bool {
        self.models.get(key).is_some_and(edit::Edit::is_unsaved)
    }

    /// Edits of models the catalog no longer lists: there is nothing to save them to.
    fn missing_models_ui(&mut self, ui: &mut Ui) {
        if !self.catalog.loaded {
            return;
        }
        let listed = |id: &str| self.catalog.items.iter().any(|m| m.id.as_str() == id);
        let missing = self.unsaved_models().filter(|(id, _)| !listed(id));
        let missing: Vec<String> = missing.map(|(id, _)| id.to_owned()).collect();
        if missing.is_empty() {
            return;
        }
        ui.add_space(16.0);
        widgets::section_title(ui, "Changed, but no longer listed", "");
        widgets::row_group(ui, |ui| {
            for (i, id) in missing.iter().enumerate() {
                let row = widgets::Row {
                    title: id,
                    caption: "The catalog has no such model, so the change cannot be saved.",
                    divided: i > 0,
                    ..Default::default()
                };
                let name = format!("Discard changes to {id}");
                let mut discard = false;
                row.show_button(ui, "Discard", &name, || discard = true);
                if discard && let Some(edit) = self.models.get_mut(id) {
                    edit.discard();
                }
            }
        });
    }

    fn model_rows_ui(&mut self, ui: &mut Ui, rows: &[ModelRow], servers: &[Server]) {
        widgets::row_group(ui, |ui| {
            for (i, row) in rows.iter().enumerate() {
                ui.push_id(row.model.id.as_str(), |ui| {
                    self.model_ui(ui, row, servers, i > 0);
                });
            }
        });
    }

    fn model_ui(&mut self, ui: &mut Ui, row: &ModelRow, servers: &[Server], divided: bool) {
        let m = row.model;
        let key = m.id.as_str().to_owned();
        let name = m.display_name.0.clone();
        let mut caption = Vec::new();
        if !row.alias {
            if m.upstream_model_id.0 != name {
                caption.push(m.upstream_model_id.0.clone());
            }
            caption.push(match &m.context_tokens {
                Some(n) => format!("{} tokens of context", widgets::grouped(&n.0)),
                None => "context size unknown".into(),
            });
        }
        caption.extend(row.reason.clone());
        let caption = caption.join(" · ");
        if row.alias || is_retired_claude_subscription(&row.profile) {
            widgets::Row {
                id: &key,
                title: &name,
                caption: &caption,
                divided,
                ..Default::default()
            }
            .show(ui, None, &mut (), |_, _| {}, |_, _| {});
            return;
        }
        let before = self.rows.get(&key).is_some_and(|(open, _)| *open);
        let mut open = before;
        let Some(mut edit) = self.models.get(&key).cloned() else {
            return;
        };
        let problem = edit.problem().map(str::to_owned);
        let mut discard = false;
        widgets::Row {
            id: &key,
            title: &name,
            caption: &caption,
            divided,
            alert: problem.as_deref().map(|p| (p, Tone::Attention)),
            ..Default::default()
        }
        .show(
            ui,
            Some(&mut open),
            &mut edit,
            |ui, edit| {
                let label = format!("{name} enabled");
                widgets::switch(ui, &mut edit.draft.enabled, &label);
                edit_chip(ui, edit);
            },
            |ui, edit| {
                let draft = &mut edit.draft;
                ui.horizontal(|ui| {
                    ui.label("Context tokens");
                    let field = egui::TextEdit::singleline(&mut draft.context)
                        .id(egui::Id::unique(("model-context", &key)));
                    let label = format!("{name} context tokens");
                    named(ui.add(field), egui::Role::TextInput, label);
                });
                ui.horizontal(|ui| {
                    ui.label("Connection");
                    let any = format!("Any {} connection", profile_label(&row.profile));
                    let offered = || servers.iter().filter(|s| s.profile == row.profile);
                    let selected = offered()
                        .find(|s| s.id == draft.connection)
                        .map_or(any.clone(), |s| s.name.clone());
                    let r = egui::ComboBox::from_id_salt(("bind", &key))
                        .selected_text(selected)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut draft.connection, String::new(), any);
                            for s in offered() {
                                ui.selectable_value(&mut draft.connection, s.id.clone(), &s.name);
                            }
                        })
                        .response;
                    named(r, egui::Role::ComboBox, format!("{name} connection"));
                });
                widgets::caption(ui, format!("Upstream model: {}", m.upstream_model_id.0));
                if edit.is_dirty() {
                    let label = format!("Discard changes to {name}");
                    discard =
                        widgets::named_button(ui, !edit.is_pending(), "Discard changes", &label);
                }
            },
        );
        if open != before {
            self.rows.insert(key.clone(), (open, false));
        }
        if discard {
            edit.discard();
        }
        self.models.insert(key, edit);
    }

    fn new_model_ui(&mut self, ui: &mut Ui, actions: &mut Vec<ConnectionAction>) {
        let connections: Vec<(String, String, String)> = self
            .connections
            .items
            .iter()
            .map(|r| {
                (
                    r.id.as_str().to_owned(),
                    r.name.0.clone(),
                    wire_name(&r.profile),
                )
            })
            .collect();
        let n = &mut self.new_model;
        field(ui, "ID", "New model ID", &mut n.id, false);
        field(ui, "Name", "New model name", &mut n.name, false);
        field(
            ui,
            "Upstream model",
            "New model upstream ID",
            &mut n.upstream,
            false,
        );
        let chat: Vec<&Profile> = PROFILES
            .iter()
            .filter(|p| {
                p.name != "SystemOne"
                    && p.name != "Embedding"
                    && !is_retired_claude_subscription(p.name)
            })
            .collect();
        let current = chat[n.profile.min(chat.len() - 1)];
        field(
            ui,
            "Context tokens",
            "New model context tokens",
            &mut n.context,
            false,
        );
        ui.horizontal(|ui| {
            let r = egui::ComboBox::from_id_salt("new-model-profile")
                .selected_text(current.label)
                .show_ui(ui, |ui| {
                    for (i, p) in chat.iter().enumerate() {
                        if ui.selectable_value(&mut n.profile, i, p.label).clicked() {
                            // A binding to another profile's connection is not offered here.
                            n.connection.clear();
                        }
                    }
                })
                .response;
            named(r, egui::Role::ComboBox, "New model profile".into());
            let r = egui::ComboBox::from_id_salt("new-model-connection")
                .selected_text(
                    connections
                        .iter()
                        .find(|(id, _, _)| *id == n.connection)
                        .map_or("Any of its profile".to_owned(), |(_, name, _)| name.clone()),
                )
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut n.connection, String::new(), "Any of its profile");
                    for (id, name, p) in &connections {
                        if *p == current.name {
                            ui.selectable_value(&mut n.connection, id.clone(), name);
                        }
                    }
                })
                .response;
            named(r, egui::Role::ComboBox, "New model connection".into());
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Efforts");
            for (i, e) in EFFORTS.iter().enumerate() {
                ui.checkbox(&mut n.efforts[i], *e);
            }
            ui.checkbox(&mut n.vision, "Images");
            ui.checkbox(&mut n.tools, "Tools");
        });
        if ui.button("Add model").clicked() {
            // Only a binding the form offers for the chosen profile is sent.
            let bound = connections
                .iter()
                .any(|(id, _, p)| *id == n.connection && *p == current.name)
                .then_some(n.connection.as_str());
            match new_model_action(n, current.name, bound) {
                Ok(action) => actions.push(ConnectionAction::Configure {
                    label: "Adding the model".into(),
                    action,
                    key: None,
                }),
                Err(why) => {
                    self.message = Some((Tone::Bad, why));
                    return;
                }
            }
            *n = NewModel::default();
        }
    }
}

/// Accessible labels of the add-connection fields.
pub const NEW_NAME_LABEL: &str = "New connection name";
pub const NEW_ENDPOINT_LABEL: &str = "New connection endpoint";
pub const NEW_KEY_LABEL: &str = "New connection API key";

/// Gives a widget without visible text its accessible name.
fn named(r: egui::Response, role: egui::Role, name: String) {
    r.widget_info(move || egui::WidgetInfo::labeled(role, true, &name));
}

/// A labelled single-line field; a password field never shows its text.
fn field(ui: &mut Ui, shown: &str, accessible: &str, text: &mut String, password: bool) {
    ui.horizontal(|ui| {
        ui.label(shown);
        let r = ui.add(egui::TextEdit::singleline(text).password(password));
        let accessible = accessible.to_owned();
        r.widget_info(move || egui::WidgetInfo::labeled(egui::Role::TextInput, true, &accessible));
    });
}

/// The key a form sends: only for a profile that takes an API key; any other text in the
/// field (typed before the kind changed) is discarded, never staged.
fn submitted_key(p: &Profile, field: &mut String) -> Option<Secret> {
    let typed = std::mem::take(field);
    (matches!(p.auth, Auth::ApiKey { .. }) && !typed.trim().is_empty()).then(|| Secret::new(typed))
}

fn joined(l: &[devworks_core::protocol::support::Text]) -> String {
    l.iter()
        .map(|t| t.0.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The OpenRouter constraints an editor's constraint fields describe (all of them: an empty set
/// clears the stored constraints), validated against the wire types before they are sent.
fn constraints_of_edit(e: &Edit) -> Result<OpenRouterConstraints, String> {
    let list = |s: &str| {
        frame::texts(
            &s.split(',')
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        )
        .ok_or_else(|| {
            "The OpenRouter constraints are not valid: a model pattern is not valid.".to_owned()
        })
    };
    let provider = match e.provider.trim() {
        "" => None,
        text => Some(
            serde_json::from_str::<OpenRouterProviderRouting>(text)
                .map_err(|err| format!("The provider routing is not valid: {err}"))?,
        ),
    };
    Ok(OpenRouterConstraints {
        allowed_models: list(&e.allowed)?,
        excluded_models: list(&e.excluded)?,
        cost_tier: match COST_TIERS.get(e.cost_tier).filter(|t| !t.is_empty()) {
            Some(tier) => Some(frame::text(tier).ok_or_else(|| {
                "The OpenRouter constraints are not valid: the cost tier is not valid.".to_owned()
            })?),
            None => None,
        },
        provider,
    })
}

/// Shown when a change cannot be written as a request.
const INVALID_CHANGE: &str =
    "The change is not valid: check the name, the endpoint and the revision.";

/// The `Connection` action adding a connection (`target` is `None`) or changing the one at
/// `(id, revision)`. `None` when a value is outside the wire types.
pub(crate) fn connection_action(
    target: Option<(&str, &str)>,
    name: &str,
    profile: &str,
    endpoint: &str,
    enabled: Option<bool>,
    local_free: Option<bool>,
    open_router: Option<OpenRouterConstraints>,
) -> Option<RouterConfigAction> {
    let (connection_id, expected_revision) = match target {
        Some((id, revision)) => (Some(frame::id(id)?), Some(frame::text(revision)?)),
        None => (None, None),
    };
    Some(RouterConfigAction::Connection {
        connection_id,
        expected_revision,
        name: frame::text(name)?,
        profile: frame::text(profile)?,
        endpoint: frame::text(endpoint)?,
        credential_ref: None,
        enabled,
        open_router,
        local_free,
    })
}

/// The `SubscriptionRisk` action accepting or withdrawing the risk notice.
#[cfg(test)]
pub(crate) fn risk_action(
    connection_id: &Id,
    expected_revision: &Revision,
    accepted: bool,
) -> RouterConfigAction {
    RouterConfigAction::SubscriptionRisk {
        connection_id: connection_id.clone(),
        expected_revision: expected_revision.clone(),
        notice_sha256: frame::text(&risk_notice_sha256())
            .expect("the notice digest is a SHA-256 digest"),
        accepted,
    }
}

pub(crate) fn sign_in(
    connection_id: &Id,
    action: AccountAction,
    flow: Option<&Id>,
    label: &str,
) -> ConnectionAction {
    ConnectionAction::Configure {
        label: label.into(),
        action: RouterConfigAction::SignIn {
            connection_id: connection_id.clone(),
            action,
            flow_id: flow.cloned(),
        },
        key: None,
    }
}

/// The `Model` action saving a catalog row's edits (its tier memberships unchanged).
pub(crate) fn model_action(
    m: &RouteCatalogModel,
    e: &ModelEdit,
) -> Result<RouterConfigAction, String> {
    // Build the configure DTO explicitly: query facts never become writable input.
    let context_tokens = match e.context.trim() {
        "" => None,
        c => Some(
            c.parse::<u64>()
                .ok()
                .filter(|n| *n > 0)
                .and_then(|n| frame::text(&n.to_string()))
                .ok_or_else(|| format!("{c} is not a positive token count"))?,
        ),
    };
    let connection_id = match e.connection.as_str() {
        "" => None,
        c => Some(frame::id(c).ok_or_else(|| format!("{c} is not a connection ID"))?),
    };
    Ok(RouterConfigAction::Model {
        model: RouteModel {
            id: m.id.clone(),
            display_name: m.display_name.clone(),
            endpoint_profile: m.endpoint_profile.clone(),
            upstream_model_id: m.upstream_model_id.clone(),
            enabled: e.enabled,
            tier_memberships: m.tier_memberships.clone(),
            efforts: m.efforts.clone(),
            image_input: m.image_input,
            tools: m.tools,
            revision: m.revision.clone(),
            context_tokens,
            connection_id,
        },
        expected_revision: Some(m.revision.clone()),
    })
}

/// The `Model` action adding the model the form describes, bound to `connection` when given.
pub(crate) fn new_model_action(
    n: &NewModel,
    profile: &str,
    connection: Option<&str>,
) -> Result<RouterConfigAction, String> {
    let invalid = |what: &str| format!("The model {what} is not valid.");
    let efforts: Vec<String> = EFFORTS
        .iter()
        .zip(n.efforts)
        .filter(|(_, on)| *on)
        .map(|(e, _)| (*e).to_owned())
        .collect();
    let context_tokens = match n.context.trim() {
        "" => None,
        c => Some(frame::text(c).ok_or_else(|| invalid("context tokens"))?),
    };
    let connection_id = match connection {
        Some(c) => Some(frame::id(c).ok_or_else(|| invalid("connection"))?),
        None => None,
    };
    Ok(RouterConfigAction::Model {
        model: RouteModel {
            id: frame::id(n.id.trim()).ok_or_else(|| invalid("ID"))?,
            display_name: frame::text(n.name.trim()).ok_or_else(|| invalid("name"))?,
            endpoint_profile: frame::text(profile).ok_or_else(|| invalid("profile"))?,
            upstream_model_id: frame::text(n.upstream.trim())
                .ok_or_else(|| invalid("upstream ID"))?,
            enabled: true,
            tier_memberships: BoundedList(Vec::new()),
            efforts: frame::texts(&efforts).ok_or_else(|| invalid("efforts"))?,
            image_input: n.vision,
            tools: n.tools,
            revision: frame::text("1").ok_or_else(|| invalid("revision"))?,
            context_tokens,
            connection_id,
        },
        expected_revision: None,
    })
}

/// The request key and `router.configure` action of a frame this panel sent.
fn sent_configure(frame: &[u8]) -> Option<(String, RouterConfigAction)> {
    use devworks_core::admission::{CallerKey, Selection, decode};
    use devworks_core::operations::{OperationInput, router};
    let decoded = decode(
        Selection {
            operation: "router.configure",
            mode: devworks_core::registry::Mode::Command,
        },
        frame,
    )
    .ok()?;
    let CallerKey::Command(key) = decoded.key else {
        return None;
    };
    match decoded.input {
        OperationInput::Router(router::Input::Configure(input)) => {
            Some((key.0.as_str().to_owned(), input.action))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn model_configuration_never_submits_query_facts() {
        let model: RouteCatalogModel = serde_json::from_value(json!({
            "id":"version-1", "displayName":"Version 1", "endpointProfile":"CompatibleChat", "upstreamModelId":"version-1",
            "enabled":true,"tierMemberships":[],"efforts":[],"imageInput":false,"tools":true,"revision":"1",
            "available":false,"availabilityReason":"NotDiscovered"
        })).unwrap();
        let action = model_action(
            &model,
            &ModelEdit {
                context: String::new(),
                connection: String::new(),
                enabled: true,
            },
        )
        .unwrap();
        let RouterConfigAction::Model {
            model: configured, ..
        } = action
        else {
            panic!("a Model action");
        };
        assert_eq!(configured.id.as_str(), "version-1");
        // The wire value of the model holds the configurable members only.
        let wire = serde_json::to_value(&configured).unwrap();
        for key in [
            "available",
            "availabilityReason",
            "latestFamily",
            "resolvesToModelIds",
        ] {
            assert!(wire.get(key).is_none());
        }
    }
}
