//! The typed setting descriptor catalog: every key the ConfigurationService accepts, with its
//! category, label, Help ID, allowed scopes, value type, default, adoption boundary and whether it
//! is a harness-enforced policy rather than a user override value.
//!
//! Unknown keys fail closed. Each descriptor publishes an exact value schema reference
//! ([`SettingDescriptor::schema_ref`]): `devworks.settings/<snake_key>` at [`SCHEMA_REVISION`],
//! with the SHA-256 of the JCS-canonical schema document, so a `SchemaValue` written against a
//! different schema is detected instead of being reinterpreted.
//!
//! Defaults marked "engineering default" in descriptions are technical starting values, not
//! user-confirmed product decisions.
use crate::protocol::Revision;
use crate::protocol::provider::{Digest, QualifiedId, SchemaRef};
use serde_json::{Value, json};

/// Revision of every value schema in this catalog build.
pub const SCHEMA_REVISION: i64 = 1;
/// Revision of the catalog (keys, defaults, Help IDs) recorded with every saved revision.
pub const CATALOG_REVISION: i64 = 13;

/// Settings categories, in navigation order. Labels follow the approved UI reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Category {
    General,
    Routing,
    Tools,
    Safety,
    GitHub,
    Delivery,
    Agents,
    Instructions,
    Containers,
    Knowledge,
    Power,
    Storage,
}
impl Category {
    pub const ALL: [Category; 12] = [
        Self::General,
        Self::Routing,
        Self::Tools,
        Self::Safety,
        Self::GitHub,
        Self::Delivery,
        Self::Agents,
        Self::Instructions,
        Self::Containers,
        Self::Knowledge,
        Self::Power,
        Self::Storage,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::General => "General & repository paths",
            Self::Routing => "Providers & routing",
            Self::Tools => "Agent tools",
            Self::Safety => "Access & safety",
            Self::GitHub => "GitHub account & sync",
            Self::Delivery => "Review & delivery",
            Self::Agents => "Agents & context",
            Self::Instructions => "Role instructions",
            Self::Containers => "Containers",
            Self::Knowledge => "Documents & retrieval",
            Self::Power => "Notifications & power",
            Self::Storage => "Storage & import",
        }
    }
    /// Local Help topic for the category's Settings section.
    pub fn help_id(self) -> &'static str {
        match self {
            Self::General => "settings-General",
            Self::Routing => "settings-Routing",
            Self::Tools => "settings-Tools",
            Self::Safety => "settings-Safety",
            Self::GitHub => "settings-GitHub",
            Self::Delivery => "settings-Delivery",
            Self::Agents => "settings-Agents",
            Self::Instructions => "settings-Instructions",
            Self::Containers => "settings-Containers",
            Self::Knowledge => "settings-Knowledge",
            Self::Power => "settings-Notifications",
            Self::Storage => "settings-Storage",
        }
    }
}

/// Scope kinds a setting may be configured at. Inheritance runs Workspace → Project →
/// Repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScopeKind {
    Workspace,
    Project,
    Repository,
}

/// When a saved change takes effect for already-running work (SET-04).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Adoption {
    /// Presentation/host preference applied as soon as it is saved.
    Immediate,
    /// Running agents adopt it at their next safe step; completed work keeps the revision it used.
    NextSafeStep,
    /// Applied at the next admission/scheduling decision that reads it.
    NextAdmission,
    /// Only new clones use it; existing repositories keep their recorded paths.
    NewClonesOnly,
}
impl Adoption {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Immediate => "Immediate",
            Self::NextSafeStep => "NextSafeStep",
            Self::NextAdmission => "NextAdmission",
            Self::NewClonesOnly => "NewClonesOnly",
        }
    }
}

/// Value type of a setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueKind {
    Bool,
    Integer {
        min: i64,
        max: i64,
    },
    Choice(&'static [&'static str]),
    /// A local directory path (absolute, or `~`-relative to the user's home).
    Directory,
    /// Role instruction text. Text only: it can never carry tool grants or policy.
    Instructions,
    /// Ordered unique model IDs.
    ModelList,
    /// Unique executable command names (`[A-Za-z0-9_-]`, no paths), each resolved on PATH.
    ExecutableNames,
    /// Explicit per-capability agent tool overrides. Missing IDs use their origin's default.
    ToolOverrides,
    /// Signed package index sources: at most 16 `{"location", "publicKey"}` objects, the
    /// location an `https://` index URL or an absolute local directory, the key 64 hex digits
    /// of an Ed25519 public key.
    PackageIndexSources,
    /// Named host connections packages reach through `broker.call` HTTP: at most 32
    /// `{"name", "endpointId", "baseUrl", "credential"?, "credentialHeader"?}` objects, the base an
    /// `https://` URL without query or fragment, the credential a secret-store reference sent
    /// only in its header (default `Authorization`) to that origin.
    PackageConnections,
    /// A host-minted secret-store reference `{"secretRef": "dwsecret-<opaque id>"}` (see
    /// [`super::validate::is_secret_ref`]); never a credential value.
    SecretRef,
}

/// Whether a setting is a user value or a harness-enforced policy shown for transparency.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WritePolicy {
    Configurable,
    /// Mandatory protection (read-only reviewers, main protection, ...). Not an override value:
    /// every write is refused and the built-in value is always effective.
    HarnessEnforced,
}

/// Agent roles whose instructions are settings (SET-03).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentRole {
    WorkspaceCoordinator,
    FeatureCoordinator,
    IssueCoordinator,
    Worker,
    CodeReviewer,
    PlanReviewer,
    Dreaming,
    Scheduled,
}
impl AgentRole {
    pub const ALL: [AgentRole; 8] = [
        Self::WorkspaceCoordinator,
        Self::FeatureCoordinator,
        Self::IssueCoordinator,
        Self::Worker,
        Self::CodeReviewer,
        Self::PlanReviewer,
        Self::Dreaming,
        Self::Scheduled,
    ];
    /// Harness policy of the role, independent of its instruction text: code reviewers are
    /// always read-only and can never write settings or propose changes.
    pub fn read_only(self) -> bool {
        matches!(self, Self::CodeReviewer | Self::PlanReviewer)
    }
    /// Stable record name of the role (host authority bindings).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WorkspaceCoordinator => "workspaceCoordinator",
            Self::FeatureCoordinator => "featureCoordinator",
            Self::IssueCoordinator => "issueCoordinator",
            Self::Worker => "worker",
            Self::CodeReviewer => "codeReviewer",
            Self::PlanReviewer => "planReviewer",
            Self::Dreaming => "dreaming",
            Self::Scheduled => "scheduled",
        }
    }
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == name)
    }
    pub fn instructions_key(self) -> &'static str {
        match self {
            Self::WorkspaceCoordinator => "roles.workspaceCoordinator.instructions",
            Self::FeatureCoordinator => "roles.featureCoordinator.instructions",
            Self::IssueCoordinator => "roles.issueCoordinator.instructions",
            Self::Worker => "roles.worker.instructions",
            Self::CodeReviewer => "roles.codeReviewer.instructions",
            Self::PlanReviewer => "roles.planReviewer.instructions",
            Self::Dreaming => "roles.dreaming.instructions",
            Self::Scheduled => "roles.scheduled.instructions",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::WorkspaceCoordinator => "Workspace coordinator instructions",
            Self::FeatureCoordinator => "Feature coordinator instructions",
            Self::IssueCoordinator => "Issue coordinator instructions",
            Self::Worker => "Implementation agent instructions",
            Self::CodeReviewer => "Code review agent instructions",
            Self::PlanReviewer => "Plan review agent instructions",
            Self::Dreaming => "Dreaming agent instructions",
            Self::Scheduled => "Scheduled agent instructions",
        }
    }
}

/// Settings that Settings shows but no behaviour reads yet. Each description starts with
/// [`NOT_YET_ACTIVE_PREFIX`] and says what is missing; Settings marks the row not yet active.
/// Remove a key here, and the prefix from its description, in the change that makes it work.
pub const NOT_YET_ACTIVE: &[&str] = &[];
/// How the description of every [`NOT_YET_ACTIVE`] setting begins.
pub const NOT_YET_ACTIVE_PREFIX: &str = "Not yet active:";

/// One setting.
#[derive(Clone, Copy, Debug)]
pub struct SettingDescriptor {
    pub key: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub category: Category,
    pub scopes: &'static [ScopeKind],
    pub kind: ValueKind,
    pub default: fn() -> Value,
    pub adoption: Adoption,
    pub policy: WritePolicy,
}
impl SettingDescriptor {
    pub fn allows(&self, scope: ScopeKind) -> bool {
        self.scopes.contains(&scope)
    }
    pub fn locked(&self) -> bool {
        self.policy == WritePolicy::HarnessEnforced
    }
    /// Shown in Settings, but nothing reads it yet (see [`NOT_YET_ACTIVE`]).
    pub fn not_yet_active(&self) -> bool {
        NOT_YET_ACTIVE.contains(&self.key)
    }
    pub fn help_id(&self) -> &'static str {
        self.category.help_id()
    }
    pub fn default_value(&self) -> Value {
        (self.default)()
    }
    /// Qualified schema ID: `devworks.settings/` and the key in lower snake case.
    pub fn schema_id(&self) -> String {
        let mut out = String::from("devworks.settings/");
        for c in self.key.chars() {
            if c.is_ascii_uppercase() {
                out.push('_');
                out.push(c.to_ascii_lowercase());
            } else {
                out.push(c);
            }
        }
        out
    }
    /// The JSON Schema document of the configured value (a `null` assignment clears the scope's
    /// value and is not part of the value schema).
    pub fn schema_document(&self) -> Value {
        let body = match self.kind {
            ValueKind::Bool => json!({"type": "boolean"}),
            // Signed 64-bit bounds beyond 2^53 are not interoperable JSON numbers.
            ValueKind::Integer { min, max: i64::MAX } => {
                json!({"type": "integer", "minimum": min, "format": "int64"})
            }
            ValueKind::Integer { min, max } => {
                json!({"type": "integer", "minimum": min, "maximum": max})
            }
            ValueKind::Choice(options) => json!({"enum": options}),
            ValueKind::Directory => json!({"type": "string", "minLength": 1, "maxLength": 4096}),
            ValueKind::Instructions => json!({"type": "string", "maxLength": 65536}),
            ValueKind::ModelList => json!({
                "type": "array", "maxItems": 32, "uniqueItems": true,
                "items": {"type": "string", "pattern": "^[A-Za-z0-9_-]{1,128}$"}
            }),
            ValueKind::ExecutableNames => json!({
                "type": "array", "maxItems": 64, "uniqueItems": true,
                "items": {"type": "string", "pattern": "^[A-Za-z0-9_-]{1,128}$"}
            }),
            ValueKind::ToolOverrides => json!({
                "type": "object", "maxProperties": 4096,
                "patternProperties": {"^[A-Za-z0-9_.-]{1,128}(/[A-Za-z0-9_.-]{1,128}){1,3}$": {"type": "boolean"}},
                "additionalProperties": false
            }),
            ValueKind::PackageIndexSources => json!({
                "type": "array", "maxItems": 16,
                "items": {"type": "object", "required": ["location", "publicKey"],
                    "additionalProperties": false,
                    "properties": {
                        "location": {"type": "string", "minLength": 1, "maxLength": 2048},
                        "publicKey": {"type": "string", "pattern": "^[0-9a-f]{64}$"}}}
            }),
            ValueKind::PackageConnections => json!({
                "type": "array", "maxItems": 32,
                "items": {"type": "object", "required": ["name", "endpointId", "baseUrl"],
                    "additionalProperties": false,
                    "properties": {
                        "name": {"type": "string", "pattern": "^[A-Za-z0-9_-]{1,128}$"},
                        "endpointId": {"type": "string", "pattern": "^[A-Za-z0-9_-]{1,128}$"},
                        "baseUrl": {"type": "string", "minLength": 9, "maxLength": 2048},
                        "credential": {"type": "object", "required": ["secretRef"],
                            "additionalProperties": false,
                            "properties": {"secretRef": {"type": "string", "pattern": "^dwsecret-[A-Za-z0-9]{16,96}$"}}},
                        "credentialHeader": {"type": "string", "pattern": "^[A-Za-z0-9-]{1,64}$"}}}
            }),
            ValueKind::SecretRef => json!({
                "type": "object", "required": ["secretRef"], "additionalProperties": false,
                "properties": {"secretRef": {"type": "string", "pattern": "^dwsecret-[A-Za-z0-9]{16,96}$"}}
            }),
        };
        json!({"$id": self.schema_id(), "revision": SCHEMA_REVISION, "value": body})
    }
    pub fn schema_ref(&self) -> SchemaRef {
        let digest =
            crate::fingerprint::canonical_digest(&self.schema_document()).expect("static schema");
        SchemaRef {
            schema_id: QualifiedId(self.schema_id()),
            revision: Revision::new(SCHEMA_REVISION).expect("positive"),
            sha256: Digest(digest),
        }
    }
}

const WORKSPACE: &[ScopeKind] = &[ScopeKind::Workspace];
const PROJECT: &[ScopeKind] = &[ScopeKind::Project];
const INHERITED: &[ScopeKind] = &[ScopeKind::Workspace, ScopeKind::Project];
/// Delivery settings also apply per repository. `delivery.mandatoryReview` is not one of them:
/// it is a harness protection that no scope can set, so a repository cannot weaken it.
const DELIVERY: &[ScopeKind] = &[
    ScopeKind::Workspace,
    ScopeKind::Project,
    ScopeKind::Repository,
];

macro_rules! setting {
    ($key:expr, $label:expr, $desc:expr, $cat:ident, $scopes:expr, $kind:expr, $default:expr, $adopt:ident) => {
        setting!(
            $key,
            $label,
            $desc,
            $cat,
            $scopes,
            $kind,
            $default,
            $adopt,
            Configurable
        )
    };
    ($key:expr, $label:expr, $desc:expr, $cat:ident, $scopes:expr, $kind:expr, $default:expr, $adopt:ident, $policy:ident) => {
        SettingDescriptor {
            key: $key,
            label: $label,
            description: $desc,
            category: Category::$cat,
            scopes: $scopes,
            kind: $kind,
            default: || json!($default),
            adoption: Adoption::$adopt,
            policy: WritePolicy::$policy,
        }
    };
}

const POSITIVE: ValueKind = ValueKind::Integer {
    min: 1,
    max: i64::MAX,
};

fn role(role: AgentRole, default: fn() -> Value) -> SettingDescriptor {
    SettingDescriptor {
        key: role.instructions_key(),
        label: role.label(),
        description: "Editable role instructions. Harness policies and selected tools still \
            apply; instructions cannot grant tools. Agent-drafted changes need your \
            approval and adopt at the next safe step.",
        category: Category::Instructions,
        scopes: INHERITED,
        kind: ValueKind::Instructions,
        default,
        adoption: Adoption::NextSafeStep,
        policy: WritePolicy::Configurable,
    }
}

/// The catalog in display order.
pub fn catalog() -> &'static [SettingDescriptor] {
    use std::sync::OnceLock;
    static CATALOG: OnceLock<Vec<SettingDescriptor>> = OnceLock::new();
    CATALOG.get_or_init(build)
}

fn build() -> Vec<SettingDescriptor> {
    let mut all = vec![
        setting!(
            "repositories.baseDirectory",
            "Repository base directory",
            "Default destination for new repository clones. Changing it never moves \
                existing repositories or changes their recorded paths. Separate from \
                app data and worktree placement. Engineering default.",
            General,
            INHERITED,
            ValueKind::Directory,
            "~/DevWorks/Repositories",
            NewClonesOnly
        ),
        setting!(
            "repositories.documentationDelivery",
            "Repository documentation delivery",
            "What to request after successful repository synthesis in an owned worktree. Git commit and push each require their normal review.",
            General,
            INHERITED,
            ValueKind::Choice(&["Stage", "Commit", "CommitAndPush"]),
            "Stage",
            NextAdmission
        ),
        setting!(
            MANAGED_AUTO_KEY,
            "DevWorks Auto for new managed sessions",
            "Classify each new managed assignment once before its first reply. Existing pins and automatic tiers are retained.",
            Routing,
            WORKSPACE,
            ValueKind::Bool,
            false,
            NextAdmission
        ),
        setting!(
            CLAUDE_CODE_DELEGATION_KEY,
            "Allow Claude Code task delegation",
            "Allow this project's DevWorks Auto coordinators to delegate a whole work item to a qualified Claude Code model.",
            Routing,
            PROJECT,
            ValueKind::Bool,
            false,
            NextAdmission
        ),
        setting!(
            ANTIGRAVITY_DELEGATION_KEY,
            "Allow Antigravity task delegation",
            "Allow this project's DevWorks Auto coordinators to delegate a whole work item to a qualified Antigravity model.",
            Routing,
            PROJECT,
            ValueKind::Bool,
            false,
            NextAdmission
        ),
        setting!(
            "routing.tierMax.members",
            "Tier Max members",
            "Configured models allocated round-robin for Tier Max.",
            Routing,
            WORKSPACE,
            ValueKind::ModelList,
            ["fable-latest", "astra-latest"],
            NextAdmission
        ),
        setting!(
            "routing.tierHigh.members",
            "Tier High members",
            "Configured models allocated round-robin for Tier High.",
            Routing,
            WORKSPACE,
            ValueKind::ModelList,
            ["opus-latest", "sol-latest"],
            NextAdmission
        ),
        setting!(
            "routing.tierMid.members",
            "Tier Mid members",
            "Configured models allocated round-robin for Tier Mid.",
            Routing,
            WORKSPACE,
            ValueKind::ModelList,
            ["sonnet-latest", "terra-latest"],
            NextAdmission
        ),
        setting!(
            "routing.tierLow.members",
            "Tier Low members",
            "Configured models allocated round-robin for Tier Low.",
            Routing,
            WORKSPACE,
            ValueKind::ModelList,
            ["haiku-latest", "luna-latest"],
            NextAdmission
        ),
        setting!(
            TOOL_OVERRIDES_KEY,
            "Selected agent tools",
            "Explicit per-tool choices shared by agents. Missing tools use their \
                origin's default; reviewer read-only rules and other safety controls \
                still apply.",
            Tools,
            WORKSPACE,
            ValueKind::ToolOverrides,
            serde_json::Map::<String, Value>::new(),
            NextSafeStep
        ),
        setting!(
            "tools.webSearch",
            "Web search",
            "Allow agents the shared web search tool (code review agents included). Searches go to the provider configured below.",
            Tools,
            WORKSPACE,
            ValueKind::Bool,
            true,
            NextSafeStep
        ),
        setting!(
            WEB_FETCH_TOOLS_KEY,
            "Web page fetching",
            "Allow agents the shared web page and documentation fetch tool (code review agents included). Fetched pages are kept as untrusted artifacts.",
            Tools,
            WORKSPACE,
            ValueKind::Bool,
            true,
            NextSafeStep
        ),
        setting!(
            WEB_SEARCH_PROVIDER_KEY,
            "Web search provider",
            "The external search service web search uses. None turns searching off: \
                a search is refused as unsupported rather than answered with no \
                results. Brave Search needs an API key, kept in the OS secret store.",
            Tools,
            WORKSPACE,
            ValueKind::Choice(&["none", "brave"]),
            "none",
            NextAdmission
        ),
        setting!(
            WEB_SEARCH_CREDENTIAL_KEY,
            "Web search API key",
            "Reference to the search provider's API key in the OS secret store. The \
                key itself is never stored in configuration, history or logs, and is \
                sent only to the provider.",
            Tools,
            WORKSPACE,
            ValueKind::SecretRef,
            Value::Null,
            NextAdmission
        ),
        setting!(
            WEB_FETCH_MAX_REDIRECTS_KEY,
            "Fetch redirect limit",
            "Most redirects one fetch follows. Every hop is checked against the \
                network policy again and recorded. Five covers ordinary http-to-https, \
                canonical-host and documentation-version redirects. Engineering default.",
            Tools,
            WORKSPACE,
            ValueKind::Integer { min: 0, max: 20 },
            5,
            NextAdmission
        ),
        setting!(
            WEB_TIMEOUT_KEY,
            "Web request time limit (ms)",
            "Longest a web fetch or search may take end to end, whatever the caller \
                asks: name resolution, connection, TLS, every redirect and the body. \
                Thirty seconds fits slow documentation hosts while keeping a stuck page \
                from holding an agent. Engineering default.",
            Tools,
            WORKSPACE,
            ValueKind::Integer {
                min: 1_000,
                max: 120_000
            },
            30_000,
            NextAdmission
        ),
        setting!(
            WEB_FETCH_PRIVATE_KEY,
            "Fetch from private networks",
            "Allow fetching from loopback and private network addresses, for example \
                a local documentation server. Off by default so a page or agent cannot \
                reach services on this machine or network. Link-local and cloud \
                metadata addresses stay blocked either way.",
            Tools,
            WORKSPACE,
            ValueKind::Bool,
            false,
            NextAdmission
        ),
        setting!(
            PACKAGE_INDEX_SOURCES_KEY,
            "Package index sources",
            "Signed publisher indexes the Add-ons screen lists available packs from: \
                an https index URL or a local directory holding devworks-index.json, \
                each with the publisher's Ed25519 public key (hex) the index must be \
                signed with. Only a person applies a change (an agent's change is a \
                proposal). None by default.",
            Tools,
            WORKSPACE,
            ValueKind::PackageIndexSources,
            Vec::<serde_json::Value>::new(),
            NextAdmission
        ),
        setting!(
            PACKAGE_CONNECTIONS_KEY,
            "Package connections",
            "Named connections add-ons reach over HTTPS: each has a name, the \
                network endpoint an add-on must be granted, a base URL, and optionally \
                a credential kept in the OS secret store and sent only in its header to \
                that URL. Requests follow the web fetch network rules. None by default.",
            Tools,
            WORKSPACE,
            ValueKind::PackageConnections,
            Vec::<serde_json::Value>::new(),
            NextAdmission
        ),
        setting!(
            "tools.shell",
            "Shell commands",
            "Allow agents the authorized process execution tools.",
            Tools,
            WORKSPACE,
            ValueKind::Bool,
            true,
            NextSafeStep
        ),
        setting!(
            PROCESS_EXECUTABLES_KEY,
            "Process executables",
            "Command names that process tools, project dependency installs, \
                container backends and local MCP servers may launch. Each name is \
                looked up on PATH when it is first used and runs from its resolved real \
                file; a program not named here cannot be selected wherever it is \
                installed. The default covers the version control, build, package and \
                container tools DevWorks itself runs. Shells and language runtimes run \
                arbitrary code: access rules, approvals and command checks still decide \
                what runs.",
            Tools,
            WORKSPACE,
            ValueKind::ExecutableNames,
            [
                "git",
                "sh",
                "bash",
                "make",
                "cargo",
                "rustc",
                "node",
                "npm",
                "npx",
                "pnpm",
                "yarn",
                "deno",
                "bun",
                "bunx",
                "python3",
                "python",
                "uv",
                "uvx",
                "pipx",
                "go",
                "bundle",
                "composer",
                "java",
                "dotnet",
                "swift",
                "docker",
                "podman",
                "container"
            ],
            NextAdmission
        ),
        setting!(
            "safety.accessProfile",
            "Agent access",
            "Full access, the initial default, lets agents use their selected tools \
                with your ordinary user rights; it is not an OS sandbox. Project scope \
                keeps brokered work inside registered repositories and task worktrees \
                and refuses native shell, package and MCP execution unless you grant a \
                bounded exception, because no confined launcher is qualified. Reviewer \
                restrictions, approvals, main-branch protection and the \
                destructive-operation guard apply in both.",
            Safety,
            INHERITED,
            ValueKind::Choice(&["full", "projectScope"]),
            "full",
            Immediate
        ),
        setting!(
            "safety.reviewersReadOnly",
            "Code review agents are read-only",
            "Reviewers receive read tools only; write/edit and indirect mutations are always denied.",
            Safety,
            WORKSPACE,
            ValueKind::Bool,
            true,
            Immediate,
            HarnessEnforced
        ),
        setting!(
            "safety.protectMainBranch",
            "Main branch protection",
            "Never force-push main; feature branch force-push requests require approval.",
            Safety,
            WORKSPACE,
            ValueKind::Bool,
            true,
            Immediate,
            HarnessEnforced
        ),
        setting!(
            "safety.destructiveOperationGuard",
            "Destructive operation guard",
            "Check tool calls before dispatch to prevent whole-drive or repository deletion.",
            Safety,
            WORKSPACE,
            ValueKind::Bool,
            true,
            Immediate,
            HarnessEnforced
        ),
        setting!(
            "github.credential",
            "GitHub credential",
            "Reference to the GitHub credential in the OS secret store. The credential value itself is never stored in configuration.",
            GitHub,
            WORKSPACE,
            ValueKind::SecretRef,
            Value::Null,
            NextAdmission
        ),
        setting!(
            "github.pollForChanges",
            "Poll GitHub for changes",
            "Pushes, merges, reviews and checks notify agents through authenticated \
                polling.",
            GitHub,
            INHERITED,
            ValueKind::Bool,
            true,
            NextAdmission
        ),
        setting!(
            "github.importOpenIssues",
            "Import open issues",
            "Existing open issues are imported when a repository is connected, and \
                newly reported ones thereafter.",
            GitHub,
            INHERITED,
            ValueKind::Bool,
            true,
            NextAdmission
        ),
        setting!(
            "github.syncLinkedIssueFields",
            "Receive linked issue updates",
            "Remote issue updates are reflected locally; intermediate execution \
                details stay local and a resolution is published only after completed \
                work is verified.",
            GitHub,
            INHERITED,
            ValueKind::Bool,
            true,
            NextAdmission
        ),
        setting!(
            "github.issueTriageIntervalSeconds",
            "Issue triage interval (seconds)",
            "The app-wide minimum interval between automatic issue triage admissions.",
            GitHub,
            WORKSPACE,
            POSITIVE,
            1800,
            NextAdmission
        ),
        setting!(
            "delivery.autoMerge",
            "Auto-Merge",
            "Allow DevWorks to submit a merge after the required checks, review, \
                approval and repository policies pass for the exact PR head. Disable \
                this setting to hold automatic submission while other authorized work continues.",
            Delivery,
            DELIVERY,
            ValueKind::Bool,
            true,
            NextAdmission
        ),
        setting!(
            "delivery.releasePublishing",
            "Release publishing",
            "Choose whether agents can publish a prepared release, must ask for approval, or cannot publish. This setting is independent of Auto-Merge and deployment.",
            Delivery,
            DELIVERY,
            ValueKind::Choice(&["Automatic", "AskMe", "Disabled"]),
            "AskMe",
            NextAdmission
        ),
        setting!(
            "delivery.deployment",
            "Deployment",
            "Choose whether agents can deploy a prepared revision, must ask for approval, or cannot deploy. This setting is independent of Auto-Merge and release publishing.",
            Delivery,
            DELIVERY,
            ValueKind::Choice(&["Automatic", "AskMe", "Disabled"]),
            "AskMe",
            NextAdmission
        ),
        setting!(
            "delivery.mandatoryReview",
            "Independent local review",
            "Every feature task requires one independent review before integration.",
            Delivery,
            WORKSPACE,
            ValueKind::Bool,
            true,
            Immediate,
            HarnessEnforced
        ),
        setting!(
            "delivery.finalPullRequestReview",
            "Require final pull request review",
            "Require exact-head review evidence for final GitHub pull requests. Local feature task review always applies.",
            Delivery,
            DELIVERY,
            ValueKind::Bool,
            true,
            NextAdmission
        ),
        setting!(
            "delivery.maxReviewFixCycles",
            "Review rounds",
            "Set a lower limit for automated reviews. Feature pull requests allow up to five rounds, and standalone pull requests up to three.",
            Delivery,
            DELIVERY,
            ValueKind::Integer { min: 1, max: 20 },
            5,
            NextAdmission
        ),
        setting!(
            WATCH_BACKUP_ENABLED_KEY,
            "Watcher backup check",
            "Periodically re-check every unfinished or unacknowledged watcher by a \
                separate path, so an outcome whose first delivery was missed still \
                reaches its agent, and an agent whose watcher stalled is reminded to \
                check it. Engineering default.",
            Agents,
            WORKSPACE,
            ValueKind::Bool,
            true,
            NextAdmission
        ),
        setting!(
            WATCH_BACKUP_INTERVAL_KEY,
            "Watcher backup check interval (ms)",
            "How often the watcher backup check runs while some agent has an unfinished or unacknowledged watcher. Engineering default.",
            Agents,
            WORKSPACE,
            ValueKind::Integer {
                min: 60_000,
                max: 86_400_000
            },
            900_000,
            NextAdmission
        ),
        setting!(
            WATCH_MAX_LIFETIME_KEY,
            "Polling watcher lifetime (ms)",
            "Longest a polling watcher (a probe command) keeps checking before it \
                ends TimedOut, unless the watcher sets its own. A day covers slow \
                deploys and queues without leaving forgotten probes running. \
                Engineering default.",
            Agents,
            INHERITED,
            ValueKind::Integer {
                min: 60_000,
                max: 2_592_000_000
            },
            86_400_000,
            NextAdmission
        ),
        setting!(
            "reviews.automationWaitSeconds",
            "Automated review wait (seconds)",
            "After this time, DevWorks may use one independent in-app reviewer for the same round.",
            Delivery,
            DELIVERY,
            POSITIVE,
            900,
            NextAdmission
        ),
        setting!(
            "reviews.githubBotId",
            "GitHub review bot ID",
            "The registered bot's numeric GitHub actor ID. Set to zero to use an independent in-app reviewer.",
            Delivery,
            DELIVERY,
            ValueKind::Integer {
                min: 0,
                max: 9_007_199_254_740_991
            },
            0,
            NextAdmission
        ),
        setting!(
            "agents.maxSubagents",
            "Default maximum subagents",
            "Applies independently per feature and issue coordinator.",
            Agents,
            INHERITED,
            ValueKind::Integer { min: 1, max: 1000 },
            10,
            NextSafeStep
        ),
        setting!(
            "agents.compactionThresholdPercent",
            "Context compaction threshold (%)",
            "Context usage at which conversations are compacted.",
            Agents,
            WORKSPACE,
            ValueKind::Integer { min: 50, max: 95 },
            80,
            NextSafeStep
        ),
    ];
    all.extend([
        role(AgentRole::WorkspaceCoordinator, || {
            json!(
                "Coordinate work across projects. Delegate to feature and issue coordinators. \
                Before answering consequential status questions, read current authoritative work, \
                operation and relevant provider records. State when the records were read or \
                which revision you observed, and explain uncertainty when evidence is missing or stale. \
                Distinguish a planned step, a tool attempt, an observed result and a verified outcome. \
                Claim a verified outcome only when the records support it. \
                Link actions and status reports to stable work IDs, sessions and exact artifact versions. \
                Preserve explicit human directions and explain material consequences of requested changes. \
                Resolve references from reliable context. Ask for clarification only when materially \
                different actions remain possible. Carry out routine reversible work within policy \
                without repeated approval prompts."
            )
        }),
        role(AgentRole::FeatureCoordinator, || {
            json!("Plan and coordinate one feature against its approved plan. Publish each owned feature branch before task checkout. Take the highest-priority task with verified prerequisites. Use a local task worktree and one independent review of its exact diff. Resolve findings, integrate locally and verify the candidate. For a conflict, verify that both the task and existing feature behaviors survive. Publish with git.push taskIntegration and advance only when DevWorks verifies publication. Open one final PR to main per affected repository after integrated acceptance.")
        }),
        role(AgentRole::IssueCoordinator, || {
            json!("Triage, reproduce and coordinate one standalone issue.")
        }),
        role(AgentRole::Worker, || {
            json!("Implement the assigned task card and report verifiable evidence.")
        }),
        role(AgentRole::CodeReviewer, || {
            json!("Review the exact head for correctness and report findings.")
        }),
        role(AgentRole::PlanReviewer, || {
            json!("Review the exact plan for material ambiguities, missing acceptance cases and assumptions.")
        }),
        role(AgentRole::Dreaming, || {
            json!("Consolidate Knowledge into checkpointed proposals.")
        }),
        role(AgentRole::Scheduled, || {
            json!("Run the scheduled job definition within its recorded scope.")
        }),
    ]);
    all.extend([
        setting!(
            "containers.preferredRuntime",
            "Preferred container runtime",
            "Detect availability and capabilities; never silently switch to a different backend.",
            Containers,
            INHERITED,
            ValueKind::Choice(&["docker", "podman", "apple"]),
            "docker",
            NextAdmission
        ),
        setting!(
            DOCUMENT_VISION_KEY,
            "Vision extraction fallback",
            "Extracts existing text directly. An image-capable model can transcribe scanned PDF \
                pages and eligible Word images. Turning this off keeps direct text available.",
            Knowledge,
            WORKSPACE,
            ValueKind::Bool,
            true,
            NextAdmission
        ),
        setting!(
            DOCUMENT_VISION_MODELS_KEY,
            "Vision extraction models",
            "Choose model IDs in preference order for scanned documents. An empty list uses \
                the session's eligible pinned model, then the configured Low pool.",
            Knowledge,
            WORKSPACE,
            ValueKind::ModelList,
            Vec::<String>::new(),
            NextAdmission
        ),
        setting!(
            "knowledge.lessonRecurrenceThreshold",
            "Lesson recurrence threshold",
            "Distinct source events after which a lesson an agent or reviewer \
                inferred takes effect as a rule, without approval. A rule from your own \
                words takes effect at once. Engineering default.",
            Knowledge,
            INHERITED,
            ValueKind::Integer { min: 2, max: 20 },
            3,
            NextAdmission
        ),
        setting!(
            "knowledge.searchTokenBudget",
            "Knowledge search token budget",
            "Approximate tokens of claim text (characters divided by 4) one Knowledge \
                search page holds for an agent that names no budget. The best-ranked claims \
                that fit are returned, always at least one, and the agent pages for more. \
                Searching in the app has no token limit. Above the largest search token \
                budget, that maximum applies. Engineering default.",
            Knowledge,
            INHERITED,
            ValueKind::Integer {
                min: 1000,
                max: 1000000
            },
            8000,
            NextAdmission
        ),
        setting!(
            "knowledge.searchTokenBudgetMax",
            "Largest search token budget",
            "The largest token budget any caller, a person or an agent, may name on one \
                Knowledge search. A budget above it, or below 1000, is refused. Engineering \
                default.",
            Knowledge,
            INHERITED,
            ValueKind::Integer {
                min: 1000,
                max: 1000000
            },
            32000,
            NextAdmission
        ),
        setting!(
            "power.keepAwake",
            "Keep the computer awake while DevWorks is open",
            "While DevWorks is open, ask the operating system not to sleep when \
                idle, even with no active work; the display may still turn off. It does \
                not prevent explicit sleep, closing the lid, shutdown or every power \
                policy. Closing DevWorks or turning this off releases the request.",
            Power,
            WORKSPACE,
            ValueKind::Bool,
            false,
            Immediate
        ),
        setting!(
            "storage.backupPolicy",
            "Backups",
            "Manual backup and restore only; there is no automatic backup.",
            Storage,
            WORKSPACE,
            ValueKind::Choice(&["manual"]),
            "manual",
            Immediate,
            HarnessEnforced
        ),
        setting!(
            ARTIFACT_LOCATION_KEY,
            "Artifact storage location",
            "Artifact contents are managed files under the application data root \
                (artifacts/, with in-flight files in staging/), outside repositories \
                and disposable worktrees, with their metadata in the workspace store. \
                Moving them is an explicit data-root relocation, never a side effect of \
                a settings edit.",
            Storage,
            WORKSPACE,
            ValueKind::Choice(&["applicationData"]),
            "applicationData",
            Immediate,
            HarnessEnforced
        ),
        setting!(
            ARTIFACT_RETENTION_KEY,
            "Artifact retention",
            "Artifacts are kept until they are explicitly deleted. Age, feature \
                completion, worktree cleanup and storage pressure never remove them; \
                only rebuildable previews are collected. Files still referenced \
                elsewhere, being read or held by a backup stay until those references \
                end.",
            Storage,
            WORKSPACE,
            ValueKind::Choice(&["untilExplicitDeletion"]),
            "untilExplicitDeletion",
            Immediate,
            HarnessEnforced
        ),
        setting!(
            ARTIFACT_QUOTA_KEY,
            "Artifact storage limit (bytes)",
            "Bytes of artifact content a project may hold; 0 means no limit. \
                Reaching it refuses new saves with a visible status and never deletes \
                anything to make room. Engineering default.",
            Storage,
            INHERITED,
            ValueKind::Integer {
                min: 0,
                max: i64::MAX
            },
            0,
            NextAdmission
        ),
        setting!(
            ARTIFACT_MAX_FILE_KEY,
            "Largest artifact file (bytes)",
            "Largest single file an artifact save or import reads. Larger sources are refused visibly. Engineering default.",
            Storage,
            WORKSPACE,
            ValueKind::Integer {
                min: 1,
                max: 1_073_741_824
            },
            67_108_864,
            NextAdmission
        ),
        setting!(
            LOG_RETENTION_DAYS_KEY,
            "Diagnostic log retention (days)",
            "Diagnostic and log records older than this are removed by the hourly \
                retention pass and at startup; records survive restarts until then. \
                Thirty days keeps a month of history for recurring failures and \
                post-incident review while the log stays bounded. Evidence artifacts a \
                record names are kept under their own retention. Engineering default.",
            Storage,
            WORKSPACE,
            ValueKind::Integer { min: 1, max: 365 },
            30,
            NextAdmission
        ),
        setting!(
            LOG_MAX_RECORDS_KEY,
            "Diagnostic log size (records)",
            "Most diagnostic and log records kept; the oldest beyond it are removed \
                by the retention pass. With messages bounded to 8 KiB and helper output \
                to 16 KiB per record, 50 000 records stay within about 1.2 GiB in the \
                worst case and a few tens of megabytes typically. Engineering default.",
            Storage,
            WORKSPACE,
            ValueKind::Integer {
                min: 1_000,
                max: 1_000_000
            },
            50_000,
            NextAdmission
        ),
        setting!(
            OVERLAY_RECORD_RETENTION_DAYS_KEY,
            "Ended ref overlay retention (days)",
            "An ended ref overlay (expired, retired or failed) is pruned once it \
                ended longer ago than this and is beyond the newest records kept per \
                repository: its record, layers and graph data go, while its runs, \
                history and logs stay. Live overlays and any still named by a view are \
                never pruned. Separate from artifact retention. Engineering default.",
            Storage,
            WORKSPACE,
            ValueKind::Integer { min: 1, max: 365 },
            14,
            NextAdmission
        ),
        setting!(
            OVERLAY_RECORDS_KEPT_KEY,
            "Ended ref overlays kept per repository",
            "The most recently ended ref overlays each repository keeps whatever \
                their age; older ones past the retention window are pruned. Engineering \
                default.",
            Storage,
            WORKSPACE,
            ValueKind::Integer { min: 0, max: 10_000 },
            32,
            NextAdmission
        ),
    ]);
    all
}

/// Whether indexing may use a configured vision model for an image-only source.
pub const DOCUMENT_VISION_KEY: &str = "knowledge.visionExtraction";
/// Preferred image-capable models for the document indexer.
pub const DOCUMENT_VISION_MODELS_KEY: &str = "knowledge.visionModels";
/// Where artifact contents live (a harness policy shown for transparency).
pub const ARTIFACT_LOCATION_KEY: &str = "storage.artifactLocation";
/// Artifact retention: until explicit deletion (a harness policy; no automatic expiry).
pub const ARTIFACT_RETENTION_KEY: &str = "storage.artifactRetention";
/// Per-project artifact byte limit (0 = no limit).
pub const ARTIFACT_QUOTA_KEY: &str = "storage.artifactQuotaBytes";
/// Largest single artifact source file.
pub const ARTIFACT_MAX_FILE_KEY: &str = "storage.artifactMaxFileBytes";
/// Signed publisher index sources of available packages.
pub const PACKAGE_INDEX_SOURCES_KEY: &str = "packages.indexSources";
/// Named host connections of brokered package HTTP calls.
pub const PACKAGE_CONNECTIONS_KEY: &str = "packages.connections";
/// Days a diagnostic log record is retained.
pub const LOG_RETENTION_DAYS_KEY: &str = "diagnostics.logRetentionDays";
/// Most diagnostic log records retained.
pub const LOG_MAX_RECORDS_KEY: &str = "diagnostics.logMaxRecords";
/// Days an ended ref overlay's record is kept before record retention may prune it.
pub const OVERLAY_RECORD_RETENTION_DAYS_KEY: &str = "indexing.overlayRecordRetentionDays";
/// Ended ref overlays each repository keeps regardless of age.
pub const OVERLAY_RECORDS_KEPT_KEY: &str = "indexing.overlayRecordsKept";
/// Command names the host resolves on PATH for process, install, container and MCP launches.
pub const PROCESS_EXECUTABLES_KEY: &str = "tools.processExecutables";
/// Whether agents may use the shared web fetch tool.
pub const WEB_FETCH_TOOLS_KEY: &str = "tools.webFetch";
/// Whether new managed sessions default to DevWorks Auto.
pub const MANAGED_AUTO_KEY: &str = "routing.managedAuto";
/// Whether this project explicitly enables whole-work-item delegation to Claude Code.
pub const CLAUDE_CODE_DELEGATION_KEY: &str = "routing.claudeCodeDelegation";
/// Whether this project explicitly enables whole-work-item delegation to Antigravity.
pub const ANTIGRAVITY_DELEGATION_KEY: &str = "routing.antigravityDelegation";
pub const HOSTED_DELEGATION_KEYS: &[&str] =
    &[ANTIGRAVITY_DELEGATION_KEY, CLAUDE_CODE_DELEGATION_KEY];
/// Explicit shared per-tool choices; missing IDs use origin-specific defaults.
pub const TOOL_OVERRIDES_KEY: &str = "tools.overrides";
/// The configured external search provider (`none` or a provider ID).
pub const WEB_SEARCH_PROVIDER_KEY: &str = "web.searchProvider";
/// The secret-store reference of the search provider's credential.
pub const WEB_SEARCH_CREDENTIAL_KEY: &str = "web.searchCredential";
/// Most redirects one fetch follows.
pub const WEB_FETCH_MAX_REDIRECTS_KEY: &str = "web.fetchMaxRedirects";
/// Longest end-to-end web request (a fetch with its redirects, or a search), in milliseconds.
pub const WEB_TIMEOUT_KEY: &str = "web.timeoutMs";
/// Whether the watcher backup check runs.
pub const WATCH_BACKUP_ENABLED_KEY: &str = "watch.backupEnabled";
/// How often the watcher backup check runs, in milliseconds.
pub const WATCH_BACKUP_INTERVAL_KEY: &str = "watch.backupIntervalMs";
/// Default maximum lifetime of a polling watcher, in milliseconds.
pub const WATCH_MAX_LIFETIME_KEY: &str = "watch.maxLifetimeMs";
/// Whether fetches may reach loopback and private network addresses.
pub const WEB_FETCH_PRIVATE_KEY: &str = "web.fetchAllowPrivateNetwork";

/// Looks up a descriptor by key. Unknown keys fail closed at every caller.
pub fn descriptor(key: &str) -> Option<&'static SettingDescriptor> {
    catalog().iter().find(|d| d.key == key)
}

/// Host-resolved role of an agent invocation (from its assignment/session records), never from
/// request fields. The production implementation is [`crate::authority::HostRoles`] (the
/// principal's current host binding); role enforcement for every operation happens earlier in
/// [`crate::authority::HostAuthority`]. Settings only needs to know whether the principal is a
/// read-only role; `None` means the role is unresolved and every settings write fails closed.
pub trait PrincipalRoles: Send + Sync {
    fn role(&self, ctx: &crate::context::InvocationContext) -> Option<AgentRole>;
}
