//! Where everything in Settings lives: the pages in menu order, their groups, and the settings
//! and panels of each. This is presentation only. The core catalog keeps its own categories,
//! which Help, evaluation and repository delivery read.
use crate::connections_screen::ConnectionsView;
use devworks_core::settings::catalog::Category;

/// A page of Settings, in menu order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Page {
    #[default]
    General,
    Connections,
    Models,
    Tiers,
    Embeddings,
    Roles,
    Access,
    Tools,
    Mcp,
    Limits,
    Repositories,
    GitHub,
    Delivery,
    Knowledge,
    Storage,
}

/// Content of a page that is not a catalog setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Panel {
    Updates,
    Notifications,
    Router(ConnectionsView),
    LocalSnapshots,
    AutoRubric,
    RolesAndSkills,
    Web,
    McpServers,
    IncomingMcp,
    AddOns,
    Indexing,
    ContainerHealth,
    GitHubAccount,
    Archives,
    Imports,
    Retention,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    /// A catalog setting, by key.
    Setting(&'static str),
    Panel(Panel),
}

/// A titled part of a page. An untitled part belongs to the page as a whole.
#[derive(Clone, Copy, Debug)]
pub struct Section {
    pub title: &'static str,
    pub entries: &'static [Entry],
}

/// Section titles with a fixed meaning on every page.
pub const ADVANCED: &str = "Advanced";
pub const FIXED: &str = "Fixed by DevWorks";

/// The role instruction settings. The Roles and skills panel edits them, with their history and
/// approvals, so they have no row of their own.
pub const ROLE_KEYS: [&str; 8] = [
    "roles.workspaceCoordinator.instructions",
    "roles.featureCoordinator.instructions",
    "roles.issueCoordinator.instructions",
    "roles.worker.instructions",
    "roles.codeReviewer.instructions",
    "roles.planReviewer.instructions",
    "roles.dreaming.instructions",
    "roles.scheduled.instructions",
];

use Entry::{Panel as P, Setting as S};

const fn section(title: &'static str, entries: &'static [Entry]) -> Section {
    Section { title, entries }
}

impl Page {
    pub const ALL: [Page; 15] = [
        Self::General,
        Self::Connections,
        Self::Models,
        Self::Tiers,
        Self::Embeddings,
        Self::Roles,
        Self::Access,
        Self::Tools,
        Self::Mcp,
        Self::Limits,
        Self::Repositories,
        Self::GitHub,
        Self::Delivery,
        Self::Knowledge,
        Self::Storage,
    ];

    /// The stable name the view state remembers.
    pub fn id(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Connections => "connections",
            Self::Models => "models",
            Self::Tiers => "tiers",
            Self::Embeddings => "embeddings",
            Self::Roles => "roles",
            Self::Access => "access",
            Self::Tools => "tools",
            Self::Mcp => "mcp",
            Self::Limits => "limits",
            Self::Repositories => "repositories",
            Self::GitHub => "github",
            Self::Delivery => "delivery",
            Self::Knowledge => "knowledge",
            Self::Storage => "storage",
        }
    }
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.id() == id)
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Connections => "Provider connections",
            Self::Models => "Models",
            Self::Tiers => "Tiers & Auto",
            Self::Embeddings => "Embeddings & decisions",
            Self::Roles => "Roles & skills",
            Self::Access => "Access & safety",
            Self::Tools => "Tools & web",
            Self::Mcp => "MCP & add-ons",
            Self::Limits => "Limits & watchers",
            Self::Repositories => "Repositories",
            Self::GitHub => "GitHub",
            Self::Delivery => "Review & delivery",
            Self::Knowledge => "Knowledge",
            Self::Storage => "Storage & backup",
        }
    }

    /// The accessible name of the page's menu entry. The main navigation has entries with the
    /// same visible text (Repositories, Knowledge).
    pub fn menu_label(self) -> String {
        format!("{} settings", self.title())
    }

    pub fn summary(self) -> &'static str {
        match self {
            Self::General => "The app itself: updates, notifications and power.",
            Self::Connections => "The accounts and endpoints DevWorks sends work to.",
            Self::Models => "Every model your connections offer.",
            Self::Tiers => "Which model handles which size of work.",
            Self::Embeddings => "Models with one specific job, kept apart from the chat tiers.",
            Self::Roles => "What each kind of agent is told, and the skills it can read.",
            Self::Access => "What agents may touch and run on this computer.",
            Self::Tools => "The built-in tools agents can use, including web search.",
            Self::Mcp => "Tools from outside DevWorks, and outside apps that use DevWorks.",
            Self::Limits => {
                "How many agents run, when context is compacted, and how waiting works."
            }
            Self::Repositories => {
                "Where code lives on this computer, what is indexed, and what runs it."
            }
            Self::GitHub => "Your GitHub account, and what DevWorks keeps in step with it.",
            Self::Delivery => "What has to happen before work is merged, released or deployed.",
            Self::Knowledge => "How documents are read, lessons become rules, and search is sized.",
            Self::Storage => "Back up the workspace, bring work in, and limit what is kept.",
        }
    }

    /// The menu heading the page stands under.
    pub fn group(self) -> &'static str {
        match self {
            Self::General => "",
            Self::Connections | Self::Models | Self::Tiers | Self::Embeddings => "Models",
            Self::Roles | Self::Access | Self::Tools | Self::Mcp | Self::Limits => "Agents",
            Self::Repositories | Self::GitHub | Self::Delivery => "Code",
            Self::Knowledge | Self::Storage => "Data",
        }
    }

    /// The local Help topic the page opens; `docs/help/check.py` checks that it is about the page.
    pub fn help_id(self) -> &'static str {
        match self {
            Self::General => "settings-Notifications",
            Self::Connections => "settings-connections",
            Self::Models => "settings-models",
            Self::Tiers => "settings-Routing",
            Self::Embeddings => "settings-embeddings",
            Self::Roles => "settings-Instructions",
            Self::Access => "settings-Safety",
            Self::Tools => "settings-Tools",
            Self::Mcp => "mcp-servers",
            Self::Limits => "settings-Agents",
            Self::Repositories => "settings-General",
            Self::GitHub => "settings-GitHub",
            Self::Delivery => "settings-Delivery",
            Self::Knowledge => "settings-Knowledge",
            Self::Storage => "settings-Storage",
        }
    }

    /// The page that now holds a category remembered by an earlier version.
    pub fn of_category(c: Category) -> Self {
        match c {
            Category::General | Category::Containers => Self::Repositories,
            Category::Routing => Self::Tiers,
            Category::Tools => Self::Tools,
            Category::Safety => Self::Access,
            Category::GitHub => Self::GitHub,
            Category::Delivery => Self::Delivery,
            Category::Agents => Self::Limits,
            Category::Instructions => Self::Roles,
            Category::Knowledge => Self::Knowledge,
            Category::Power => Self::General,
            Category::Storage => Self::Storage,
        }
    }

    /// The provider records the page shows, when it shows them.
    pub fn router(self) -> Option<ConnectionsView> {
        match self {
            Self::Connections => Some(ConnectionsView::Connections),
            Self::Models => Some(ConnectionsView::Models),
            Self::Embeddings => Some(ConnectionsView::Embeddings),
            _ => None,
        }
    }

    pub fn sections(self) -> &'static [Section] {
        match self {
            Self::General => {
                const A: &[Section] = &[section(
                    "App",
                    &[
                        P(Panel::Updates),
                        P(Panel::Notifications),
                        S("power.keepAwake"),
                    ],
                )];
                A
            }
            Self::Connections => {
                const A: &[Section] = &[section(
                    "",
                    &[P(Panel::Router(ConnectionsView::Connections))],
                )];
                A
            }
            Self::Models => {
                const A: &[Section] = &[
                    section("Local models", &[P(Panel::LocalSnapshots)]),
                    section(
                        "Provider models",
                        &[P(Panel::Router(ConnectionsView::Models))],
                    ),
                ];
                A
            }
            Self::Tiers => {
                const A: &[Section] = &[
                    section(
                        "Tiers",
                        &[
                            S("routing.tierMax.members"),
                            S("routing.tierHigh.members"),
                            S("routing.tierMid.members"),
                            S("routing.tierLow.members"),
                        ],
                    ),
                    section(
                        "Automatic choice",
                        &[S("routing.managedAuto"), P(Panel::AutoRubric)],
                    ),
                ];
                A
            }
            Self::Embeddings => {
                const A: &[Section] = &[section(
                    "",
                    &[P(Panel::Router(ConnectionsView::Embeddings))],
                )];
                A
            }
            Self::Roles => {
                const A: &[Section] = &[section("", &[P(Panel::RolesAndSkills)])];
                A
            }
            Self::Access => {
                const A: &[Section] = &[
                    section("Access", &[S("safety.accessProfile"), S("tools.shell")]),
                    section(ADVANCED, &[S("tools.processExecutables")]),
                    section(
                        FIXED,
                        &[
                            S("safety.reviewersReadOnly"),
                            S("safety.protectMainBranch"),
                            S("safety.destructiveOperationGuard"),
                        ],
                    ),
                ];
                A
            }
            Self::Tools => {
                const A: &[Section] = &[
                    section("Built-in tools", &[S("tools.overrides")]),
                    section(
                        "Web",
                        &[
                            S("tools.webSearch"),
                            S("web.searchProvider"),
                            S("web.searchCredential"),
                            S("tools.webFetch"),
                        ],
                    ),
                    section("Try it", &[P(Panel::Web)]),
                    section(
                        ADVANCED,
                        &[
                            S("web.timeoutMs"),
                            S("web.fetchMaxRedirects"),
                            S("web.fetchAllowPrivateNetwork"),
                        ],
                    ),
                ];
                A
            }
            Self::Mcp => {
                const A: &[Section] = &[
                    section("", &[P(Panel::McpServers), P(Panel::IncomingMcp)]),
                    section(
                        "Add-ons",
                        &[
                            P(Panel::AddOns),
                            S("packages.indexSources"),
                            S("packages.connections"),
                        ],
                    ),
                ];
                A
            }
            Self::Limits => {
                const A: &[Section] = &[
                    section(
                        "Agents",
                        &[
                            S("agents.maxSubagents"),
                            S("agents.compactionThresholdPercent"),
                        ],
                    ),
                    section("Watchers", &[S("watch.backupEnabled")]),
                    section(
                        ADVANCED,
                        &[S("watch.backupIntervalMs"), S("watch.maxLifetimeMs")],
                    ),
                ];
                A
            }
            Self::Repositories => {
                const A: &[Section] = &[
                    section("Location", &[S("repositories.baseDirectory")]),
                    section(
                        "Indexing",
                        &[P(Panel::Indexing), S("repositories.documentationDelivery")],
                    ),
                    section(
                        "Containers",
                        &[S("containers.preferredRuntime"), P(Panel::ContainerHealth)],
                    ),
                ];
                A
            }
            Self::GitHub => {
                const A: &[Section] = &[
                    section(
                        "Account",
                        &[S("github.credential"), P(Panel::GitHubAccount)],
                    ),
                    section(
                        "Sync",
                        &[
                            S("github.pollForChanges"),
                            S("github.importOpenIssues"),
                            S("github.syncLinkedIssueFields"),
                        ],
                    ),
                    section(ADVANCED, &[S("github.issueTriageIntervalSeconds")]),
                ];
                A
            }
            Self::Delivery => {
                const A: &[Section] = &[
                    section(
                        "Shipping",
                        &[
                            S("delivery.autoMerge"),
                            S("delivery.releasePublishing"),
                            S("delivery.deployment"),
                        ],
                    ),
                    section(
                        "Review",
                        &[
                            S("delivery.finalPullRequestReview"),
                            S("delivery.maxReviewFixCycles"),
                        ],
                    ),
                    section(
                        ADVANCED,
                        &[S("reviews.automationWaitSeconds"), S("reviews.githubBotId")],
                    ),
                    section(FIXED, &[S("delivery.mandatoryReview")]),
                ];
                A
            }
            Self::Knowledge => {
                const A: &[Section] = &[
                    section(
                        "Documents",
                        &[S("knowledge.visionExtraction"), S("knowledge.visionModels")],
                    ),
                    section("Lessons", &[S("knowledge.lessonRecurrenceThreshold")]),
                    section(
                        ADVANCED,
                        &[
                            S("knowledge.searchTokenBudget"),
                            S("knowledge.searchTokenBudgetMax"),
                        ],
                    ),
                ];
                A
            }
            Self::Storage => {
                const A: &[Section] = &[
                    section(
                        "Workspace",
                        &[P(Panel::Archives), P(Panel::Imports), P(Panel::Retention)],
                    ),
                    section(
                        "Artifacts",
                        &[
                            S("storage.artifactQuotaBytes"),
                            S("storage.artifactMaxFileBytes"),
                        ],
                    ),
                    section(
                        ADVANCED,
                        &[
                            S("diagnostics.logRetentionDays"),
                            S("diagnostics.logMaxRecords"),
                            S("indexing.overlayRecordRetentionDays"),
                            S("indexing.overlayRecordsKept"),
                        ],
                    ),
                    section(
                        FIXED,
                        &[
                            S("storage.backupPolicy"),
                            S("storage.artifactLocation"),
                            S("storage.artifactRetention"),
                        ],
                    ),
                ];
                A
            }
        }
    }

    /// The page that holds a catalog setting.
    pub fn of_setting(key: &str) -> Option<Self> {
        if ROLE_KEYS.contains(&key) {
            return Some(Self::Roles);
        }
        Self::ALL.into_iter().find(|p| {
            p.sections()
                .iter()
                .flat_map(|s| s.entries)
                .any(|e| matches!(e, S(k) if *k == key))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use devworks_core::settings::catalog::{ScopeKind, catalog};

    #[test]
    fn every_workspace_setting_and_panel_is_on_exactly_one_page() {
        let mut settings: Vec<&str> = ROLE_KEYS.to_vec();
        let mut panels = Vec::new();
        for page in Page::ALL {
            for entry in page.sections().iter().flat_map(|s| s.entries) {
                match entry {
                    S(key) => settings.push(key),
                    P(panel) => panels.push(*panel),
                }
            }
        }
        for d in catalog() {
            let workspace = d.allows(ScopeKind::Workspace);
            let n = settings.iter().filter(|k| **k == d.key).count();
            assert_eq!(n, usize::from(workspace), "{} is on {n} pages", d.key);
            assert_eq!(Page::of_setting(d.key).is_some(), workspace, "{}", d.key);
        }
        assert_eq!(
            settings.len(),
            catalog()
                .iter()
                .filter(|d| d.allows(ScopeKind::Workspace))
                .count(),
            "a page names an unknown key"
        );
        for (i, panel) in panels.iter().enumerate() {
            assert!(!panels[..i].contains(panel), "{panel:?} is on two pages");
        }
        assert_eq!(panels.len(), 18);
        assert!(
            Page::Models
                .sections()
                .iter()
                .any(|section| section.entries.contains(&P(Panel::LocalSnapshots)))
        );
    }

    #[test]
    fn enforced_settings_stand_under_their_own_heading() {
        for page in Page::ALL {
            for s in page.sections() {
                for entry in s.entries {
                    let S(key) = entry else { continue };
                    let locked = devworks_core::settings::catalog::descriptor(key)
                        .unwrap()
                        .locked();
                    assert_eq!(locked, s.title == FIXED, "{key}");
                }
            }
        }
    }

    #[test]
    fn pages_keep_their_group_together_and_their_names_apart() {
        let mut groups: Vec<&str> = Page::ALL.into_iter().map(Page::group).collect();
        groups.dedup();
        assert_eq!(groups, ["", "Models", "Agents", "Code", "Data"]);
        for page in Page::ALL {
            assert_eq!(Page::from_id(page.id()), Some(page));
            let same = Page::ALL.into_iter().filter(|p| p.title() == page.title());
            assert_eq!(same.count(), 1);
        }
    }
}
