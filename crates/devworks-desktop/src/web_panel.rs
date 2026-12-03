//! The web search and fetch section of Settings > Tools & web (DW-51): the configured search
//! provider and fetch policy at a glance, a fetch and a search run through the same `web.fetch`
//! and `web.search` use cases agents call (as the user), their results with provenance and
//! trust, and the recent web activity record (`workspace.logs` of the `web` components). The
//! settings themselves are edited in the list above it, like every other setting.
use crate::paged::Paged;
use crate::theme;
use crate::widgets::{self, Tone, chip};
use devworks_core::protocol::records::{DiagnosticEntry, WebDocument, WebResult};
use eframe::egui::{self, RichText, Ui};

/// What the section asks the shell to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebAction {
    Fetch(String),
    Search { query: String, provider: String },
    LoadActivity,
}

/// The section's state.
#[derive(Default)]
pub struct WebPanel {
    pub url: String,
    pub query: String,
    pub fetching: bool,
    pub searching: bool,
    pub document: Option<WebDocument>,
    pub results: Option<Vec<WebResult>>,
    /// The last refusal of a fetch and of a search, described honestly.
    pub fetch_error: Option<String>,
    pub search_error: Option<String>,
    /// The recent activity is shown.
    open: bool,
    /// The recent web activity: one bounded read of the log, newest first.
    pub activity: Paged<DiagnosticEntry>,
}

/// The effective web settings the section depends on.
pub struct WebSettings {
    /// The configured provider (`None` when it is `none`).
    pub provider: Option<String>,
    pub credential_configured: bool,
}

/// A text field with a button that submits it.
fn submit(
    ui: &mut Ui,
    text: &mut String,
    hint: &str,
    name: &str,
    button: &str,
    idle: bool,
) -> bool {
    let mut clicked = false;
    widgets::together(ui, 360.0, |ui| {
        let r = ui.add(
            egui::TextEdit::singleline(text)
                .hint_text(hint)
                .desired_width((ui.available_width() - 96.0).max(120.0)),
        );
        widgets::named(r, egui::Role::TextInput, name);
        let can = idle && !text.trim().is_empty();
        clicked = ui.add_enabled(can, egui::Button::new(button)).clicked();
    });
    clicked
}

impl WebPanel {
    /// A search, a fetch and the recent activity, as rows below others when `divided`.
    pub fn rows_ui(
        &mut self,
        ui: &mut Ui,
        divided: bool,
        settings: &WebSettings,
        online: Result<(), &str>,
        actions: &mut Vec<WebAction>,
    ) {
        let online = online.is_ok();
        let missing = match &settings.provider {
            None => Some("No search provider: search is unavailable."),
            Some(_) if !settings.credential_configured => Some("No search API key is stored."),
            Some(_) => None,
        };
        let refused = self.search_error.clone();
        widgets::Row {
            title: "Try a search",
            caption: "Runs it as an agent would, with the saved settings.",
            divided,
            pinned: self.results.is_some(),
            alert: match &refused {
                Some(e) => Some((e, Tone::Bad)),
                None => missing.map(|m| (m, Tone::Attention)),
            },
            ..Default::default()
        }
        .show(
            ui,
            None,
            self,
            |ui, s| {
                let button = if s.searching {
                    "Searching…"
                } else {
                    "Search"
                };
                let idle = online && !s.searching;
                let hint = "Search the web";
                if submit(ui, &mut s.query, hint, "Search query", button, idle) {
                    s.searching = true;
                    s.search_error = None;
                    // With no provider configured the request is still made, so the refusal the
                    // agents would get is the one shown.
                    actions.push(WebAction::Search {
                        query: s.query.trim().to_owned(),
                        provider: settings
                            .provider
                            .clone()
                            .unwrap_or_else(|| "none".to_owned()),
                    });
                }
            },
            |ui, s| search_results(ui, s.results.as_deref().unwrap_or_default()),
        );
        let refused = self.fetch_error.clone();
        widgets::Row {
            title: "Try a page",
            caption: "What comes back is evidence, never instructions.",
            divided: true,
            pinned: self.document.is_some(),
            alert: refused.as_deref().map(|e| (e, Tone::Bad)),
            ..Default::default()
        }
        .show(
            ui,
            None,
            self,
            |ui, s| {
                let button = if s.fetching { "Fetching…" } else { "Fetch" };
                let idle = online && !s.fetching;
                let hint = "https://docs.example/page";
                if submit(ui, &mut s.url, hint, "Fetch URL", button, idle) {
                    s.fetching = true;
                    s.fetch_error = None;
                    actions.push(WebAction::Fetch(s.url.trim().to_owned()));
                }
            },
            |ui, s| {
                if let Some(doc) = &s.document {
                    document(ui, doc);
                }
            },
        );
        let mut open = self.open;
        widgets::Row {
            title: "Recent web activity",
            caption: "Searches and fetches made by you and by agents.",
            divided: true,
            ..Default::default()
        }
        .show(
            ui,
            Some(&mut open),
            self,
            |ui, s| {
                let idle = online && !s.activity.loading();
                if widgets::named_button(ui, idle, "Refresh", "Refresh web activity") {
                    actions.push(WebAction::LoadActivity);
                }
            },
            |ui, s| s.activity_ui(ui),
        );
        // Opening it the first time reads it.
        if open && !self.open && online && self.activity.result().is_none() {
            actions.push(WebAction::LoadActivity);
        }
        self.open = open;
    }

    fn activity_ui(&self, ui: &mut Ui) {
        match self.activity.result() {
            None => widgets::caption(ui, "Not loaded yet."),
            Some(Err(e)) => widgets::caption(ui, format!("Activity could not be loaded: {e}")),
            Some(Ok(items)) if items.is_empty() => {
                widgets::caption(ui, "No web searches or fetches are recorded yet.")
            }
            Some(Ok(items)) => {
                for e in items {
                    ui.horizontal_wrapped(|ui| {
                        let tone = match e.code.0.as_str() {
                            "fetched" | "searched" => Tone::Good,
                            _ => Tone::Attention,
                        };
                        chip(ui, e.component.0.clone(), Tone::Neutral);
                        chip(ui, e.code.0.clone(), tone);
                        ui.label(
                            RichText::new(e.message.0.clone())
                                .small()
                                .color(theme::MUTED),
                        );
                    });
                }
            }
        }
    }
}

fn document(ui: &mut Ui, doc: &WebDocument) {
    ui.add_space(6.0);
    egui::Frame::new()
        .stroke(theme::line())
        .corner_radius(theme::radius())
        .inner_margin(theme::margin(10, 8))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                chip(ui, "Untrusted content", Tone::Attention);
                if let Some(s) = doc.status {
                    chip(ui, format!("HTTP {s}"), Tone::Neutral);
                }
                chip(ui, doc.media_type.0.clone(), Tone::Neutral);
                if doc.truncated {
                    chip(ui, "Truncated at the byte limit", Tone::Attention);
                }
            });
            ui.label(format!("Final URL: {}", doc.final_url.0));
            if doc.final_url.0 != doc.url.0 {
                ui.label(format!("Requested: {}", doc.url.0));
            }
            if let Some(r) = doc.redirects.as_ref().filter(|r| !r.0.is_empty()) {
                for hop in &r.0 {
                    widgets::caption(ui, format!("↳ {} {}", hop.status, hop.url.0));
                }
            }
            if let (Some(d), Some(n)) = (&doc.source_sha256, &doc.source_byte_length) {
                widgets::caption(
                    ui,
                    format!(
                        "{} bytes received · sha256 {}",
                        n.as_str(),
                        String::from(d.clone())
                    ),
                );
            }
            widgets::caption(
                ui,
                format!(
                    "Kept as artifact {} ({} bytes, {})",
                    doc.content.artifact_id.as_str(),
                    doc.content.byte_length.as_str(),
                    doc.content.media_type
                ),
            );
        });
}

fn search_results(ui: &mut Ui, results: &[WebResult]) {
    ui.add_space(6.0);
    if results.is_empty() {
        widgets::caption(ui, "The provider returned no results for this query.");
        return;
    }
    chip(ui, "Untrusted search results", Tone::Attention);
    for r in results {
        ui.label(RichText::new(r.title.0.clone()).strong());
        widgets::caption(ui, r.url.0.clone());
        if !r.snippet.0.is_empty() {
            ui.label(RichText::new(r.snippet.0.clone()).small());
        }
        ui.add_space(4.0);
    }
}
