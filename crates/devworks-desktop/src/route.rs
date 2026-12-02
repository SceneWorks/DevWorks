//! Typed navigation targets and the screen registry: each screen's stable ID, title, Help topic,
//! navigation group, subviews, inner sidebar and the item that delivers its content. The shell,
//! later coordinator screen context (COORD-09, DW-15/16) and Help bindings (DW-52) read the same
//! registry, so titles and topics cannot drift between hard-coded catalogs.
use crate::screen::ScreenId;
use serde::{Deserialize, Serialize};

pub(crate) const REPOSITORY_TABS: &[&str] = &["Overview", "Nodes", "Graph", "Health", "Reviews"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Route {
    Chat,
    Approvals,
    Portfolio,
    Overview,
    Features,
    Issues,
    Repositories,
    Agents,
    Artifacts,
    Knowledge,
    Dreaming,
    Evals,
    Databases,
    Jobs,
    /// Every agent's watchers.
    Watchers,
    Usage,
    Help,
    Settings,
    /// Resource reservations (reached from Agents).
    Resources,
    /// Indexing runs and logs (reached from Repositories).
    Indexing,
    /// Installed and available add-ons (reached from Settings).
    AddOns,
    /// Owned browser sessions agents test with (reached from Resources).
    Browser,
}

/// Where a route sits in the left navigation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavGroup {
    /// Chat, Approvals (directly below Chat, UI-14) and All projects.
    Global,
    /// The selected project's screens.
    Project,
    /// The collapsible Intelligence group (UI-14).
    Intelligence,
    /// Jobs, usage, Help and Settings at the bottom.
    Bottom,
    /// Reached from another screen's header action, not the navigation.
    Secondary,
}

/// One registered screen.
#[derive(Debug)]
pub struct Screen {
    pub route: Route,
    /// Stable screen ID (screen context, Help bindings, persisted navigation).
    pub id: &'static str,
    pub title: &'static str,
    /// The header's one-line description.
    pub summary: &'static str,
    pub group: NavGroup,
    /// Local Help topic.
    pub help_topic: &'static str,
    /// Subviews, shown as tabs inside the integrated header.
    pub subviews: &'static [&'static str],
    /// Title of the right inner sidebar, where the approved design places one (UI-15).
    pub inner_sidebar: Option<&'static str>,
    /// Labels of the inline summary strip directly beneath the header (Overview, Features).
    pub summary_strip: &'static [&'static str],
    /// What the screen shows and the CodeGraph item that delivers it, when that content is not
    /// bound in this build. `None`: bound to an implemented service now.
    pub pending: Option<Pending>,
    /// A header action that opens a secondary route.
    pub link: Option<(&'static str, Route)>,
    /// The screen that loads, refreshes and draws this route.
    pub owner: ScreenId,
}

/// Content owned by a later item.
#[derive(Debug, Clone, Copy)]
pub struct Pending {
    pub what: &'static str,
    pub owner: &'static str,
}

pub static SCREENS: [Screen; 22] = [
    Screen {
        route: Route::Chat,
        id: "chat",
        title: "Workspace coordinator",
        summary: "One conversation across all your projects.",
        group: NavGroup::Global,
        help_topic: "chat",
        subviews: &[],
        inner_sidebar: Some("Current / Chat History"),
        summary_strip: &[],
        pending: None,
        link: None,
        owner: ScreenId::Chat,
    },
    Screen {
        route: Route::Approvals,
        id: "approvals",
        title: "Approvals",
        summary: "Decisions waiting for you across every project.",
        group: NavGroup::Global,
        help_topic: "approvals",
        subviews: &["Inbox", "History", "Knowledge review"],
        inner_sidebar: Some("Decision"),
        summary_strip: &[],
        pending: None,
        link: None,
        owner: ScreenId::Decisions,
    },
    Screen {
        route: Route::Portfolio,
        id: "portfolio",
        title: "All projects",
        summary: "Every project in this workspace.",
        group: NavGroup::Global,
        help_topic: "projects",
        subviews: &["Active", "Archived", "Deleted"],
        inner_sidebar: Some("Project"),
        summary_strip: &[],
        pending: None,
        link: None,
        owner: ScreenId::Projects,
    },
    Screen {
        route: Route::Overview,
        id: "overview",
        title: "Overview",
        summary: "The selected project at a glance, with its activity history.",
        group: NavGroup::Project,
        help_topic: "overview",
        subviews: &["Summary", "Activity"],
        inner_sidebar: None,
        summary_strip: &["Features", "Issues", "Working", "Needs you"],
        pending: None,
        link: None,
        owner: ScreenId::Work,
    },
    Screen {
        route: Route::Features,
        id: "features",
        title: "Features",
        summary: "Planned features and their delivery.",
        group: NavGroup::Project,
        help_topic: "features",
        subviews: &["List", "Board"],
        inner_sidebar: Some("Feature"),
        summary_strip: &["Planned", "In progress", "In review", "Complete"],
        pending: None,
        link: None,
        owner: ScreenId::Work,
    },
    Screen {
        route: Route::Issues,
        id: "issues",
        title: "Issues",
        summary: "Standalone issues without a feature.",
        group: NavGroup::Project,
        help_topic: "issues",
        subviews: &["List", "History"],
        inner_sidebar: Some("Issue"),
        summary_strip: &[],
        pending: None,
        link: None,
        owner: ScreenId::Work,
    },
    Screen {
        route: Route::Repositories,
        id: "repositories",
        title: "Repositories",
        summary: "Source, structure, health and review history.",
        group: NavGroup::Project,
        help_topic: "repositories",
        subviews: REPOSITORY_TABS,
        inner_sidebar: Some("Repository"),
        summary_strip: &[],
        pending: None,
        link: Some(("Indexing logs", Route::Indexing)),
        owner: ScreenId::Projects,
    },
    Screen {
        route: Route::Agents,
        id: "agents",
        title: "Agents & sessions",
        summary: "Coordinators and workers in the selected project.",
        group: NavGroup::Project,
        help_topic: "agents",
        subviews: &["Active", "Finished"],
        inner_sidebar: None,
        summary_strip: &[],
        pending: None,
        link: Some(("Resource reservations", Route::Resources)),
        owner: ScreenId::Agents,
    },
    Screen {
        route: Route::Artifacts,
        id: "artifacts",
        title: "Artifacts",
        summary: "Files and outputs kept by DevWorks.",
        group: NavGroup::Project,
        help_topic: "artifacts",
        subviews: &["Workspace", "Project"],
        inner_sidebar: None,
        summary_strip: &[],
        pending: None,
        link: None,
        owner: ScreenId::Artifacts,
    },
    Screen {
        route: Route::Knowledge,
        id: "knowledge",
        title: "Knowledge",
        summary: "Claims, entities, evidence and documents.",
        group: NavGroup::Intelligence,
        help_topic: "knowledge",
        subviews: &["Entries", "Documents", "Conventions"],
        inner_sidebar: Some("Entry"),
        summary_strip: &[],
        pending: None,
        link: None,
        owner: ScreenId::Knowledge,
    },
    Screen {
        route: Route::Dreaming,
        id: "dreaming",
        title: "Dreaming",
        summary: "Knowledge consolidation runs and their proposals.",
        group: NavGroup::Intelligence,
        help_topic: "dreaming",
        subviews: &[],
        inner_sidebar: Some("Run history"),
        summary_strip: &[],
        pending: None,
        link: None,
        owner: ScreenId::Dreaming,
    },
    Screen {
        route: Route::Evals,
        id: "evals",
        title: "Evals",
        summary: "Suite revisions, recorded results and evidence.",
        group: NavGroup::Intelligence,
        help_topic: "evaluations",
        subviews: &[],
        inner_sidebar: None,
        summary_strip: &[],
        pending: None,
        link: None,
        owner: ScreenId::Evals,
    },
    Screen {
        route: Route::Databases,
        id: "databases",
        title: "Databases",
        summary: "Indexed database structure and separately permitted access.",
        group: NavGroup::Intelligence,
        help_topic: "databases",
        subviews: &["Schema", "Relationships", "Access"],
        inner_sidebar: Some("Database sources"),
        summary_strip: &[],
        pending: None,
        link: None,
        owner: ScreenId::Databases,
    },
    Screen {
        route: Route::Jobs,
        id: "jobs",
        title: "Scheduled jobs",
        summary: "Durable schedules, manual jobs and background deliveries.",
        group: NavGroup::Bottom,
        help_topic: "jobs",
        subviews: &["Schedules", "Runs", "Deliveries"],
        inner_sidebar: None,
        summary_strip: &[],
        pending: None,
        link: None,
        owner: ScreenId::Jobs,
    },
    Screen {
        route: Route::Watchers,
        id: "watchers",
        title: "Watchers",
        summary: "What agents are watching for, across every project.",
        group: NavGroup::Bottom,
        help_topic: "watchers",
        subviews: &[],
        inner_sidebar: None,
        summary_strip: &[],
        pending: None,
        link: None,
        owner: ScreenId::Watchers,
    },
    Screen {
        route: Route::Usage,
        id: "usage",
        title: "Usage & costs",
        summary: "Attributed requests, prices, budgets and cache.",
        group: NavGroup::Bottom,
        help_topic: "usage",
        subviews: &["Reports", "Attempts", "Prices"],
        inner_sidebar: None,
        summary_strip: &[],
        pending: None,
        link: None,
        owner: ScreenId::Usage,
    },
    Screen {
        route: Route::Help,
        id: "help",
        title: "Help",
        summary: "Local documentation for people and agents.",
        group: NavGroup::Bottom,
        help_topic: "help",
        subviews: &[],
        inner_sidebar: None,
        summary_strip: &[],
        pending: None,
        link: None,
        owner: ScreenId::Help,
    },
    Screen {
        route: Route::Settings,
        id: "settings",
        title: "Settings",
        summary: "Workspace configuration, scope and effective values.",
        group: NavGroup::Bottom,
        help_topic: "settings",
        subviews: &[],
        inner_sidebar: None,
        summary_strip: &[],
        pending: None,
        link: Some(("Add-ons", Route::AddOns)),
        owner: ScreenId::Settings,
    },
    Screen {
        route: Route::Resources,
        id: "resources",
        title: "Resource reservations",
        summary: "Shared machine resources, holders and waiters.",
        group: NavGroup::Secondary,
        help_topic: "resources",
        subviews: &[],
        inner_sidebar: None,
        summary_strip: &[],
        pending: None,
        link: Some(("Browser sessions", Route::Browser)),
        owner: ScreenId::Resources,
    },
    Screen {
        route: Route::Browser,
        id: "browser",
        title: "Browser sessions",
        summary: "Owned browsers agents test with; close one to interrupt it.",
        group: NavGroup::Secondary,
        help_topic: "browser",
        subviews: &[],
        inner_sidebar: None,
        summary_strip: &[],
        pending: None,
        link: None,
        owner: ScreenId::Browser,
    },
    Screen {
        route: Route::Indexing,
        id: "indexing",
        title: "Indexing",
        summary: "Structural and semantic index runs and logs.",
        group: NavGroup::Secondary,
        help_topic: "indexing",
        subviews: &["Runs", "Logs"],
        inner_sidebar: None,
        summary_strip: &[],
        // Runs, their diagnostics and the indexing sources (DW-23).
        pending: None,
        link: None,
        owner: ScreenId::Indexing,
    },
    Screen {
        route: Route::AddOns,
        id: "addons",
        title: "Add-ons",
        summary: "Managed executable packages and their access.",
        group: NavGroup::Secondary,
        help_topic: "addons",
        subviews: &[],
        inner_sidebar: None,
        summary_strip: &[],
        pending: None,
        link: None,
        owner: ScreenId::AddOns,
    },
];

/// The navigation order of the left sidebar (UI-14).
pub const NAV_ORDER: [Route; 18] = [
    Route::Chat,
    Route::Approvals,
    Route::Portfolio,
    Route::Overview,
    Route::Features,
    Route::Issues,
    Route::Repositories,
    Route::Agents,
    Route::Artifacts,
    Route::Knowledge,
    Route::Dreaming,
    Route::Evals,
    Route::Databases,
    Route::Jobs,
    Route::Watchers,
    Route::Usage,
    Route::Help,
    Route::Settings,
];

impl Route {
    pub fn screen(self) -> &'static Screen {
        SCREENS
            .iter()
            .find(|s| s.route == self)
            .expect("every route is registered")
    }
    /// The navigation label (the Home chat screen is "Chat").
    pub fn nav_label(self) -> &'static str {
        match self {
            Self::Chat => "Chat",
            Self::Agents => "Agents",
            other => other.screen().title,
        }
    }
    pub fn all() -> impl Iterator<Item = Route> {
        SCREENS.iter().map(|s| s.route)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_route_is_registered_once_with_a_stable_id() {
        let mut ids: Vec<&str> = SCREENS.iter().map(|s| s.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), SCREENS.len());
        for r in Route::all() {
            assert_eq!(r.screen().route, r);
        }
    }

    #[test]
    fn approvals_sit_directly_below_chat_and_intelligence_is_grouped() {
        assert_eq!(&NAV_ORDER[..2], &[Route::Chat, Route::Approvals]);
        let intelligence: Vec<Route> = NAV_ORDER
            .iter()
            .copied()
            .filter(|r| r.screen().group == NavGroup::Intelligence)
            .collect();
        assert_eq!(
            intelligence,
            [
                Route::Knowledge,
                Route::Dreaming,
                Route::Evals,
                Route::Databases
            ]
        );
        // Activity lives inside Overview, not in the navigation.
        assert!(Route::Overview.screen().subviews.contains(&"Activity"));
    }

    #[test]
    fn inner_sidebars_sit_where_the_approved_design_places_them() {
        for r in [
            Route::Approvals,
            Route::Knowledge,
            Route::Dreaming,
            Route::Databases,
        ] {
            assert!(r.screen().inner_sidebar.is_some(), "{r:?}");
        }
        for r in [Route::Overview, Route::Features] {
            assert!(!r.screen().summary_strip.is_empty(), "{r:?}");
        }
    }
}
