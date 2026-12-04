//! DevWorks native desktop shell (egui/eframe) and its composition root.
//!
//! # Boundary rationale (ARCH-02/03/06/07/08)
//!
//! * **One composition root.** [`host::Engine::start`] opens the single SQLite store, composes
//!   the core services over it and boots only through `devworks_engine::boot`, so recovery and
//!   every required consumer run before the first UI request is admitted (A3). Window close
//!   drives [`shell::Lifecycle`] to `Runtime::shutdown`; nothing keeps running in a tray.
//! * **The same operations as agent tools.** The shell reaches the application only through
//!   [`backend::Backend`]: framed queries and commands for host-selected operations, admitted by
//!   the runtime's gateway with the host-bound human context, and host-ingress upload tickets.
//!   There is no store, SQL or business rule here; views hold view state and drafts only.
//! * **Never blocking the frame loop.** [`backend::Client`] runs every request on worker
//!   threads and returns replies by slot; runtime "queue state may have changed" hints wake the
//!   loop and visible data is re-queried incrementally (a transcript fetches only entries after
//!   its tail cursor).
//! * **Testable without a window.** [`shell::Shell::ui`] renders into any `egui::Ui`; tests drive
//!   it headlessly with `egui_kittest` over the real runtime in a temporary data root and assert
//!   on the AccessKit tree. Native dialogs sit behind [`shell::Dialogs`].
//! * **Honest states.** Screens whose content belongs to later items keep their route, pane
//!   binding, integrated header, subviews and inner sidebars, and show designed unavailable,
//!   offline, loading, failed, stale and partial states ([`widgets::ViewState`]) — never
//!   fabricated values (UI-06). The coordinator (DW-16) is not part of this build, and the composer
//!   says so instead of pretending to send to a model. The composer's route and effort selectors
//!   are bound to the router ([`routing`]), which reads the provider connections configured in
//!   Settings → Provider connections ([`connections_screen`]); with none connected they report
//!   that no model is eligible rather than pretending one is.
//!
//! The approved UI reference is `docs/planning/ui-reference.md`; the HTML prototype is a design
//! reference only (ARCH-06: the shipped UI is egui, with no WebView).

// Replies and faults are core's wire DTOs carried by value, as in core itself; boxing them would
// change only ergonomics, and none sits on a hot path.
#![allow(clippy::large_enum_variant, clippy::result_large_err)]

pub mod addons;
pub mod addons_ops;
pub mod agents_screen;
pub mod analysis_screen;
pub mod app_updates;
pub mod artifacts_screen;
pub mod attachments;
pub mod backend;
mod build_evaluation;
pub mod chat;
pub mod connections_screen;
pub mod conventions_ops;
pub mod conventions_screen;
pub mod conventions_transfer;
pub mod decision_ops;
pub mod decisions_screen;
pub mod document_extraction;
pub mod documents_ops;
pub mod documents_screen;
pub mod dreaming_screen;
pub mod edit;
pub mod embedding_spaces_screen;
pub mod evals_screen;
pub mod files;
pub mod frame;
#[cfg(test)]
mod frame_golden;
pub mod graph_ops;
pub mod graph_screen;
pub mod help_ops;
pub mod help_screen;
pub mod host;
#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
mod hosted_agents;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod hosted_antigravity;
pub mod hosted_claude;
pub mod indexing_ops;
pub mod indexing_screen;
pub mod instructions_ops;
pub mod instructions_screen;
pub mod jobs_ops;
pub mod jobs_screen;
pub mod knowledge_ops;
pub mod knowledge_screen;
mod mcp_inbound_panel;
mod mcp_inbound_server;
#[cfg(any(unix, windows))]
pub use mcp_inbound_server::ipc::run as run_mcp_bridge;
pub mod mcp_panel;
pub mod memory;
pub mod native_notifications;
pub mod notifications;
pub mod ops;
pub mod paged;
pub mod placeholder_screen;
pub mod platform;
pub mod project_purge;
pub mod projects_ops;
pub mod projects_screen;
pub mod purge_ops;
pub mod purge_screen;
pub mod repository_deletion;
pub mod repository_delivery;
pub mod route;
pub mod routing;
pub mod running_image;
pub mod screen;
pub mod settings_ops;
pub mod settings_screen;
pub mod shell;
pub mod theme;
pub(crate) mod units;
pub mod usage_ops;
pub mod usage_screen;
pub mod virtual_list;
pub mod watch_ops;
pub mod watchers_screen;
pub mod web_panel;
pub mod widgets;
pub mod work_ops;
pub mod work_screen;

/// The application version shown in the sidebar footer.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub mod databases_ops;
pub mod databases_screen;
