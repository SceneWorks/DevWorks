//! Shared native components that carry the approved treatment through every page (UI-15):
//! a primary pane whose header is integrated into its continuous outer border with a divider
//! into the body, secondary panes that start alongside that header, inline summary strips,
//! chips, and designed empty / loading / offline / unavailable / failed / stale states (UI-06).
use crate::theme;
use eframe::egui::accesskit::Action;
use eframe::egui::{
    self, Align, Color32, Layout, Rect, RichText, Sense, Stroke, Ui, UiBuilder, Vec2,
};

/// Tone of a chip or state block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Neutral,
    Accent,
    Good,
    Attention,
    Bad,
}
impl Tone {
    fn colors(self) -> (Color32, Color32) {
        match self {
            Self::Neutral => (theme::MUTED, theme::RAISED),
            Self::Accent => (theme::ACCENT, theme::ACCENT_BG),
            Self::Good => (theme::GREEN, theme::GREEN_BG),
            Self::Attention => (theme::AMBER, theme::AMBER_BG),
            Self::Bad => (theme::RED, theme::RED_BG),
        }
    }
}

/// A stored instant (milliseconds since the epoch) in the user's local time, with its zone:
/// `2026-11-18 14:05 CET`. Every screen uses this one format and this one fallback text.
pub fn local_time(ms: i64) -> String {
    time_in(ms, &jiff::tz::TimeZone::system())
}

/// A stored instant in UTC with its zone, in the same format as [`local_time`]. For values the
/// contract defines in UTC (a report's range and buckets), which local time would shift.
pub fn utc_time(ms: i64) -> String {
    time_in(ms, &jiff::tz::TimeZone::UTC)
}

/// What [`local_time`] shows when the instant cannot be converted.
pub const TIME_UNAVAILABLE: &str = "Time unavailable";

/// [`local_time`] with the seconds, for an instant that is a few seconds away (a cooldown).
pub fn local_time_seconds(ms: i64) -> String {
    format_time(ms, &jiff::tz::TimeZone::system(), "%Y-%m-%d %H:%M:%S %Z")
}

fn time_in(ms: i64, zone: &jiff::tz::TimeZone) -> String {
    format_time(ms, zone, "%Y-%m-%d %H:%M %Z")
}

fn format_time(ms: i64, zone: &jiff::tz::TimeZone, format: &str) -> String {
    jiff::Timestamp::from_millisecond(ms)
        .map(|t| t.to_zoned(zone.clone()).strftime(format).to_string())
        .unwrap_or_else(|_| TIME_UNAVAILABLE.into())
}

/// A small bordered label.
pub fn chip(ui: &mut Ui, text: impl Into<String>, tone: Tone) -> egui::Response {
    let (fg, bg) = tone.colors();
    egui::Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0, fg.gamma_multiply(0.35)))
        .corner_radius(egui::CornerRadius::same(4))
        .inner_margin(theme::margin(6, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text.into()).small().color(fg));
        })
        .response
}

/// A quieter secondary action.
pub fn secondary_button(ui: &mut Ui, text: &str) -> egui::Response {
    ui.add(secondary(text))
}
fn secondary(text: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(text).color(theme::MUTED))
}

/// A designed non-success state. Every variant says what is missing and why; none renders a
/// fabricated value.
#[derive(Clone, Debug, PartialEq)]
pub enum ViewState {
    /// The source answered and there is nothing yet.
    Empty {
        title: String,
        body: String,
    },
    Loading {
        what: String,
    },
    /// The runtime is not available (it did not start, or it is shutting down).
    Offline {
        reason: String,
    },
    /// The content belongs to an item not delivered in this build.
    Unavailable {
        what: String,
        owner: String,
    },
    /// The request failed; it can be retried.
    Failed {
        what: String,
        error: String,
    },
    /// Showing earlier data while a refresh is pending or after it failed.
    Stale {
        what: String,
    },
    /// Only part of the data could be shown.
    Partial {
        what: String,
        missing: String,
    },
}

/// What a state block asks the caller to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateAction {
    None,
    Retry,
}

pub fn state_block(ui: &mut Ui, state: &ViewState) -> StateAction {
    let (title, body, tone, retry) = match state {
        ViewState::Empty { title, body } => (title.clone(), body.clone(), Tone::Neutral, false),
        ViewState::Loading { what } => (
            format!("Loading {what}…"),
            String::new(),
            Tone::Neutral,
            false,
        ),
        ViewState::Offline { reason } => (
            "Offline".to_owned(),
            format!(
                "The DevWorks runtime is not available: {reason} Local screens stay open; nothing is shown as current."
            ),
            Tone::Attention,
            false,
        ),
        ViewState::Unavailable { what, owner } => (
            "Not available in this build".to_owned(),
            format!(
                "{} — delivered by {owner}. Nothing is shown until it is real.",
                capitalize(what)
            ),
            Tone::Neutral,
            false,
        ),
        ViewState::Failed { what, error } => (
            format!("Could not load {what}"),
            error.clone(),
            Tone::Bad,
            true,
        ),
        ViewState::Stale { what } => (
            format!("Showing earlier {what}"),
            "A refresh is pending; values may be out of date.".to_owned(),
            Tone::Attention,
            false,
        ),
        ViewState::Partial { what, missing } => (
            format!("Partial {what}"),
            format!("Not shown: {missing}."),
            Tone::Attention,
            false,
        ),
    };
    let (fg, _) = tone.colors();
    let mut action = StateAction::None;
    egui::Frame::new()
        .fill(theme::PANEL)
        .stroke(theme::line())
        .corner_radius(theme::radius())
        .inner_margin(theme::margin(14, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let loading = matches!(state, ViewState::Loading { .. });
            ui.horizontal(|ui| {
                if loading {
                    ui.add(egui::Spinner::new().size(14.0));
                }
                ui.label(RichText::new(&title).strong().color(fg));
            });
            if !body.is_empty() {
                ui.label(RichText::new(&body).color(theme::MUTED));
            }
            if retry && ui.button("Retry").clicked() {
                action = StateAction::Retry;
            }
        });
    action
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// The integrated header of a primary pane.
pub struct Header<'a> {
    pub title: &'a str,
    pub summary: &'a str,
    /// Subview tabs (empty: none).
    pub tabs: &'a [&'a str],
    /// The selected subview.
    pub tab: usize,
}

/// A primary pane: one continuous bordered surface, the header inside it, a divider, then the
/// body. `actions` renders right-aligned header actions and `body` the content for the selected
/// subview; both share `state`. Returns the body's result and the selected subview.
pub fn pane<S, R>(
    ui: &mut Ui,
    header: Header<'_>,
    state: &mut S,
    actions: impl FnOnce(&mut Ui, &mut S),
    body: impl FnOnce(&mut Ui, &mut S, usize) -> R,
) -> (R, usize) {
    let Header {
        title,
        summary,
        tabs,
        mut tab,
    } = header;
    let r = egui::Frame::new()
        .fill(theme::PANEL)
        .stroke(theme::line())
        .corner_radius(theme::radius())
        .show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            egui::Frame::new()
                .inner_margin(theme::margin(22, 16))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_top(|ui| {
                        ui.vertical(|ui| {
                            ui.heading(RichText::new(title).color(theme::TEXT));
                            if !summary.is_empty() {
                                ui.label(RichText::new(summary).color(theme::MUTED));
                            }
                        });
                        ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                            actions(ui, &mut *state);
                        });
                    });
                    if !tabs.is_empty() {
                        ui.add_space(8.0);
                        tab_row(ui, title, tabs, &mut tab);
                    }
                });
            divider(ui);
            egui::Frame::new()
                .inner_margin(theme::margin(22, 16))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    body(ui, state, tab)
                })
                .inner
        })
        .inner;
    (r, tab)
}

/// The full-width divider between an integrated header and its body.
pub fn divider(ui: &mut Ui) {
    let rect = ui.available_rect_before_wrap();
    let y = ui.cursor().min.y;
    ui.painter().hline(rect.x_range(), y, theme::soft_line());
    ui.add_space(1.0);
}

/// The title of a part of a page, with an optional line under it.
pub fn section_title(ui: &mut Ui, title: &str, note: &str) {
    let r = ui.label(RichText::new(title).size(15.0).color(theme::TEXT));
    show_if_wanted(&r, title);
    if !note.is_empty() {
        caption(ui, note);
    }
}

/// The least width a [`Row`] gives its title beside the controls.
const TITLE_ROOM: f32 = 150.0;

/// The bordered surface [`Row`]s stand in. Returns what `rows` returns.
pub fn row_group<R>(ui: &mut Ui, rows: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::new()
        .fill(theme::BG)
        .stroke(theme::soft_line())
        .corner_radius(theme::radius())
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            rows(ui)
        })
        .inner
}

/// One thing in a [`row_group`]: its title and a line under it, with `controls` on the right (or
/// below, where there is no room) and
/// `details` below while `open` is true. `None` is a row without details. The arrow flips `open`
/// and is named for `title`; a row whose details must stay visible passes `pinned`.
#[derive(Clone, Copy, Default)]
pub struct Row<'a> {
    /// What [`want`] knows it by, when that is not its title.
    pub id: &'a str,
    pub title: &'a str,
    pub caption: &'a str,
    /// Draws a divider above the row (every row but the first).
    pub divided: bool,
    pub pinned: bool,
    /// What is wrong with it, under the caption whether or not the details are open.
    pub alert: Option<(&'a str, Tone)>,
}
impl Row<'_> {
    /// `st` is what both `controls` and `details` work on.
    pub fn show<S>(
        self,
        ui: &mut Ui,
        open: Option<&mut bool>,
        st: &mut S,
        controls: impl FnOnce(&mut Ui, &mut S),
        details: impl FnOnce(&mut Ui, &mut S),
    ) {
        if self.divided {
            divider(ui);
        }
        let shown = open.as_deref().copied().unwrap_or(false) || self.pinned;
        let row = egui::Frame::new()
            .inner_margin(theme::margin(14, 9))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                // Controls that would leave the title too little room go below it. What counts is
                // the width they take beside it, which is known from when they were last there;
                // below it, a field can be narrower, so only a change of that width counts.
                let id = ui.make_persistent_id(("row-controls", self.title));
                let (mut wide, below): (f32, Option<f32>) =
                    ui.data(|d| d.get_temp(id)).unwrap_or_default();
                let arrow = ui.spacing().interact_size.y + ui.spacing().item_spacing.x;
                let room = ui.available_width() - arrow - TITLE_ROOM;
                let beside = wide <= room;
                let mut controls = Some(controls);
                let mut draw = |ui: &mut Ui, st: &mut S| {
                    let Some(controls) = controls.take() else {
                        return 0.0;
                    };
                    let before = ui.min_rect().width();
                    controls(ui, st);
                    ui.min_rect().width() - before
                };
                let (_, drawn) = egui::Sides::new().shrink_left().wrap().show(
                    ui,
                    |ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            ui.label(RichText::new(self.title).color(theme::TEXT));
                            if !self.caption.is_empty() {
                                caption(ui, self.caption);
                            }
                            if let Some((text, tone)) = self.alert {
                                ui.label(RichText::new(text).small().color(tone.colors().0));
                            }
                        });
                    },
                    |ui| {
                        if let Some(open) = open {
                            let response = disclosure(ui, shown, !self.pinned, self.title);
                            if !self.pinned && response.enabled() {
                                if response.clicked() {
                                    *open = !shown;
                                }
                                ui.ctx().input_mut(|input| {
                                    input.consume_accesskit_action_requests(
                                        response.id,
                                        |request| {
                                            *open = match request.action {
                                                Action::Expand => true,
                                                Action::Collapse => false,
                                                _ => return false,
                                            };
                                            true
                                        },
                                    );
                                });
                                if *open != shown {
                                    ui.ctx().request_repaint();
                                }
                            }
                        }
                        if beside { draw(ui, st) } else { 0.0 }
                    },
                );
                let below = if beside {
                    wide = drawn;
                    None
                } else {
                    let drawn = ui.horizontal_wrapped(|ui| draw(ui, st)).inner;
                    wide += drawn - below.unwrap_or(drawn);
                    Some(drawn)
                };
                ui.data_mut(|d| d.insert_temp(id, (wide, below)));
                if (wide <= room) != beside {
                    ui.ctx()
                        .request_discard("a settings row moved its controls");
                }
                if shown {
                    ui.add_space(2.0);
                    details(ui, st);
                }
            });
        let id = if self.id.is_empty() {
            self.title
        } else {
            self.id
        };
        show_if_wanted(&row.response, id);
    }
}

impl Row<'_> {
    /// A row with one button, named `name` for screen readers.
    pub fn show_button(self, ui: &mut Ui, text: &str, name: &str, on: impl FnOnce()) {
        let mut clicked = false;
        let controls = |ui: &mut Ui, clicked: &mut bool| {
            *clicked = named_button(ui, true, text, name);
        };
        self.show(ui, None, &mut clicked, controls, |_, _| {});
        if clicked {
            on();
        }
    }
}

/// Gives a widget its accessible name.
pub fn named(r: egui::Response, role: egui::Role, name: impl Into<String>) -> egui::Response {
    let (enabled, name) = (r.enabled(), name.into());
    r.widget_info(|| egui::WidgetInfo::labeled(role, enabled, name.clone()));
    r
}

/// An on/off switch named for what it switches. Returns whether it was changed.
pub fn switch(ui: &mut Ui, on: &mut bool, name: &str) -> bool {
    let r = ui.checkbox(on, if *on { "On" } else { "Off" });
    let (enabled, on) = (r.enabled(), *on);
    r.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, enabled, on, name));
    r.changed()
}

/// A secondary button with a name that says more than its text. Returns whether it was clicked.
pub fn named_button(ui: &mut Ui, enabled: bool, text: &str, name: &str) -> bool {
    // Added to `ui` itself, so a wrapped row can put it on its next line.
    let b = ui.add_enabled(enabled, secondary(text));
    named(b, egui::Role::Button, name).clicked()
}

/// Widgets that read from left to right on either side of a [`Row`], in at most `width`.
pub fn together<R>(ui: &mut Ui, width: f32, add: impl FnOnce(&mut Ui) -> R) -> R {
    let size = egui::vec2(
        width.min(ui.available_width()),
        ui.spacing().interact_size.y,
    );
    let layout = egui::Layout::left_to_right(egui::Align::Center);
    ui.allocate_ui_with_layout(size, layout, add).inner
}

/// While `id` is wanted, the row or section with it (or with it as its title) scrolls into view
/// when it is drawn.
pub fn want(ctx: &egui::Context, id: &str) {
    ctx.data_mut(|d| d.insert_temp(wanted_id(), id.to_owned()));
}
/// Stops wanting it. Answers whether it was not drawn.
pub fn unwant(ctx: &egui::Context) -> bool {
    ctx.data_mut(|d| d.remove_temp::<String>(wanted_id()))
        .is_some()
}
pub fn is_wanted(ctx: &egui::Context, id: &str) -> bool {
    let wanted: Option<String> = ctx.data(|d| d.get_temp(wanted_id()));
    wanted.as_deref() == Some(id)
}
/// Scrolls a drawn thing into view when it is the one wanted.
pub fn show_if_wanted(r: &egui::Response, id: &str) {
    if is_wanted(&r.ctx, id) {
        r.scroll_to_me(Some(egui::Align::Center));
        unwant(&r.ctx);
    }
}
fn wanted_id() -> egui::Id {
    egui::Id::unique("wanted-row")
}

/// Facts about one thing: each name with its value beside it.
pub fn facts<N: Into<String>>(ui: &mut Ui, facts: impl IntoIterator<Item = (N, String)>) {
    egui::Grid::new("facts")
        .num_columns(2)
        .min_row_height(0.0)
        .spacing([18.0, 4.0])
        .show(ui, |ui| {
            for (name, value) in facts {
                caption(ui, name);
                ui.add(egui::Label::new(RichText::new(value).small()).wrap());
                ui.end_row();
            }
        });
}

/// The arrow that shows or hides the details of `title`.
pub fn disclosure(ui: &mut Ui, open: bool, enabled: bool, title: &str) -> egui::Response {
    let enabled = enabled && ui.is_enabled();
    let size = egui::Vec2::splat(ui.spacing().interact_size.y);
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    let name = format!("Details of {title}");
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, &name));
    ui.ctx()
        .accesskit_node_builder(response.id, |n| n.set_expanded(open));
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect,
            theme::radius(),
            Stroke::new(1.5, theme::ACCENT),
            egui::StrokeKind::Inside,
        );
    }
    let icon = response.clone().with_new_rect(egui::Rect::from_center_size(
        rect.center(),
        egui::Vec2::splat(ui.spacing().icon_width_inner + 4.0),
    ));
    egui::collapsing_header::paint_default_icon(ui, if open { 1.0 } else { 0.0 }, &icon);
    response
}

/// Subview tabs: selectable buttons in a row, reachable with Tab and named for screen readers.
pub fn tab_row(ui: &mut Ui, owner: &str, labels: &[&str], selected: &mut usize) {
    ui.horizontal_wrapped(|ui| {
        for (i, label) in labels.iter().enumerate() {
            let r = ui
                .selectable_label(*selected == i, *label)
                .on_hover_text(format!("{owner}: {label}"));
            if r.clicked() {
                *selected = i;
            }
        }
    });
}

/// A secondary pane (inner sidebar) with its own bordered surface and title.
pub fn secondary_pane<R>(ui: &mut Ui, title: &str, body: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::new()
        .fill(theme::PANEL)
        .stroke(theme::line())
        .corner_radius(theme::radius())
        .show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            egui::Frame::new()
                .inner_margin(theme::margin(16, 14))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new(title).strong());
                });
            divider(ui);
            egui::Frame::new()
                .inner_margin(theme::margin(16, 12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    body(ui)
                })
                .inner
        })
        .inner
}

/// The compact inline summary strip beneath an integrated header: each value sits beside its
/// label on one baseline with one size and spacing. `None` values are not known and are shown
/// as unavailable, never as zero.
pub fn summary_strip(ui: &mut Ui, items: &[(&str, Option<String>)], unavailable: &str) {
    egui::Frame::new()
        .stroke(theme::soft_line())
        .corner_radius(theme::radius())
        .inner_margin(theme::margin(14, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                for (label, value) in items {
                    let shown = value.clone().unwrap_or_else(|| "—".to_owned());
                    let r = ui.label(RichText::new(format!("{shown} {label}")).color(
                        if value.is_some() {
                            theme::TEXT
                        } else {
                            theme::DIM
                        },
                    ));
                    if value.is_none() {
                        r.on_hover_text(format!("{label}: {unavailable}"));
                    }
                    ui.add_space(18.0);
                }
            });
        });
}

/// Splits `ui` into a primary area and a right secondary area of `side` width that starts at
/// the same top edge (aligned with the integrated header). Below [`theme::NARROW`] the
/// secondary area stacks under the primary one.
pub fn with_right_sidebar<S>(
    ui: &mut Ui,
    side: f32,
    state: &mut S,
    primary: impl FnOnce(&mut Ui, &mut S),
    secondary: impl FnOnce(&mut Ui, &mut S),
) {
    let full = ui.available_rect_before_wrap();
    let gap = 16.0;
    let (left, right) = if full.width() < theme::NARROW + side {
        let (top, bottom) = full.split_top_bottom_at_fraction(0.62);
        (
            top,
            Rect::from_min_max(bottom.min + Vec2::new(0.0, gap), bottom.max),
        )
    } else {
        (
            Rect::from_min_max(full.min, egui::pos2(full.max.x - side - gap, full.max.y)),
            Rect::from_min_max(egui::pos2(full.max.x - side, full.min.y), full.max),
        )
    };
    ui.scope_builder(UiBuilder::new().max_rect(left), |ui| primary(ui, state));
    ui.scope_builder(UiBuilder::new().max_rect(right), |ui| secondary(ui, state));
    ui.allocate_rect(full, Sense::hover());
}

/// `272000` as `272,000`.
pub(crate) fn grouped(digits: &str) -> String {
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A muted caption.
pub fn caption(ui: &mut Ui, text: impl Into<String>) {
    caption_response(ui, text);
}

pub(crate) fn caption_response(ui: &mut Ui, text: impl Into<String>) -> egui::Response {
    ui.label(RichText::new(text.into()).small().color(theme::DIM))
}

/// Painted icons (the default fonts carry no icon glyphs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Chat,
    Bell,
    Plus,
    ChevronDown,
    ChevronRight,
    Dot,
}

/// Paints `icon` centred in `rect` with `color`.
pub fn paint_icon(ui: &Ui, rect: Rect, icon: Icon, color: Color32) {
    let p = ui.painter();
    let c = rect.center();
    let s = Stroke::new(1.4, color);
    match icon {
        Icon::Chat => {
            let r = Rect::from_center_size(c - Vec2::new(0.0, 1.0), Vec2::new(14.0, 10.0));
            p.rect_stroke(r, 2.0, s, egui::StrokeKind::Middle);
            p.line_segment(
                [
                    r.left_bottom() + Vec2::new(3.0, 0.0),
                    r.left_bottom() + Vec2::new(2.0, 4.0),
                ],
                s,
            );
            p.line_segment(
                [
                    r.left_bottom() + Vec2::new(2.0, 4.0),
                    r.left_bottom() + Vec2::new(7.0, 0.0),
                ],
                s,
            );
        }
        Icon::Bell => {
            let top = c - Vec2::new(0.0, 6.0);
            p.circle_stroke(c - Vec2::new(0.0, 1.0), 4.5, s);
            p.line_segment([c + Vec2::new(-6.0, 4.0), c + Vec2::new(6.0, 4.0)], s);
            p.circle_filled(c + Vec2::new(0.0, 6.0), 1.4, color);
            p.circle_filled(top, 1.0, color);
        }
        Icon::Plus => {
            p.line_segment([c - Vec2::new(5.0, 0.0), c + Vec2::new(5.0, 0.0)], s);
            p.line_segment([c - Vec2::new(0.0, 5.0), c + Vec2::new(0.0, 5.0)], s);
        }
        Icon::ChevronDown => {
            p.line_segment([c + Vec2::new(-4.0, -2.0), c + Vec2::new(0.0, 2.0)], s);
            p.line_segment([c + Vec2::new(0.0, 2.0), c + Vec2::new(4.0, -2.0)], s);
        }
        Icon::ChevronRight => {
            p.line_segment([c + Vec2::new(-2.0, -4.0), c + Vec2::new(2.0, 0.0)], s);
            p.line_segment([c + Vec2::new(2.0, 0.0), c + Vec2::new(-2.0, 4.0)], s);
        }
        Icon::Dot => {
            p.circle_filled(c, 3.0, color);
        }
    }
}

/// An icon-only button with an accessible name and tooltip (`selected` for toggles).
pub fn icon_button(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    tooltip: &str,
    enabled: bool,
    selected: Option<bool>,
) -> egui::Response {
    let size = Vec2::new(30.0, 26.0);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    let visuals = ui
        .style()
        .interact_selectable(&response, selected.unwrap_or(false));
    if response.hovered() || selected == Some(true) {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(5), visuals.weak_bg_fill);
    }
    ui.painter().rect_stroke(
        rect,
        egui::CornerRadius::same(5),
        theme::line(),
        egui::StrokeKind::Inside,
    );
    let color = if enabled {
        visuals.fg_stroke.color
    } else {
        theme::DIM
    };
    paint_icon(ui, rect, icon, color);
    let label = label.to_owned();
    response.widget_info(|| match selected {
        Some(s) => egui::WidgetInfo::selected(egui::Role::Button, enabled, s, label.clone()),
        None => egui::WidgetInfo::labeled(egui::Role::Button, enabled, label.clone()),
    });
    response.on_hover_text(tooltip)
}

/// Formats an authenticated/public `https://github.com/<owner>/<repo>...` URL as an identifiable
/// `owner/repo` label (`GH-04`), returning `None` for any non-GitHub or credential-bearing URL.
pub fn github_link_label(raw: &str) -> Option<String> {
    let rest = raw.strip_prefix("https://github.com/")?;
    if rest.is_empty() || rest.chars().any(char::is_control) {
        return None;
    }
    let (before_frag, fragment) = match rest.split_once('#') {
        Some((p, f)) => (p, f),
        None => (rest, ""),
    };
    let path = before_frag.split_once('?').map_or(before_frag, |(p, _)| p);
    if path.contains('@') || path.starts_with('/') {
        return None;
    }
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() < 2 {
        return None;
    }
    let (owner, repo_raw) = (segments[0], segments[1]);
    let repo = repo_raw.strip_suffix(".git").unwrap_or(repo_raw);
    if owner.is_empty() || repo.is_empty() || owner.contains(':') || repo.contains(':') {
        return None;
    }
    let base = format!("{owner}/{repo}");
    let label = match segments.get(2..) {
        Some([]) | None => base,
        Some(["issues" | "pull", number, ..])
            if number.bytes().all(|b| b.is_ascii_digit()) && !number.is_empty() =>
        {
            if fragment.starts_with("issuecomment-") {
                format!("{base} #{number} (comment)")
            } else if fragment.starts_with("pullrequestreview-")
                || fragment.starts_with("discussion_r")
            {
                format!("{base} #{number} (review)")
            } else {
                format!("{base} #{number}")
            }
        }
        Some(["commit", sha, ..]) if !sha.is_empty() => {
            let short = &sha[..sha.len().min(7)];
            format!("{base}@{short}")
        }
        Some(["tree" | "blob", reference, ..]) if !reference.is_empty() => {
            format!("{base}:{reference}")
        }
        Some(["actions", "runs", run_id, ..])
            if run_id.bytes().all(|b| b.is_ascii_digit()) && !run_id.is_empty() =>
        {
            format!("{base} run #{run_id}")
        }
        Some(rest) => format!("{base}/{}", rest.join("/")),
    };
    Some(label)
}

/// Extracts unique `https://github.com/<owner>/<repo>...` URLs with their identifiable `owner/repo`
/// labels from prose or markdown links (`[text](<url>)`, `[text](url)`, or bare URLs).
pub fn extract_github_links(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(idx) = rest.find("https://github.com/") {
        let candidate = &rest[idx..];
        let end = candidate
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '>' | ')' | ']' | '"' | '\'' | '`' | ',')
            })
            .unwrap_or(candidate.len());
        let raw = candidate[..end].trim_end_matches(['.', ';', ':']);
        if let Some(label) = github_link_label(raw)
            && !out
                .iter()
                .any(|(_, existing): &(String, String)| existing == raw)
        {
            out.push((label, raw.to_owned()));
        }
        rest = &candidate[end.max(1)..];
    }
    out
}

/// Renders `text` and, when it references any GitHub repository/issue/PR/commit/check URLs,
/// adds clickable hyperlinks labeled with identifiable `owner/repo` context (`GH-04`).
pub fn text_with_github_links(ui: &mut Ui, text: &str) {
    ui.label(text);
    let links = extract_github_links(text);
    if !links.is_empty() {
        ui.horizontal_wrapped(|ui| {
            for (label, url) in links {
                ui.hyperlink_to(label, url);
            }
        });
    }
}

#[cfg(test)]
mod time_tests {
    use super::*;

    #[test]
    fn a_time_shows_date_minute_and_zone_in_the_given_zone() {
        let utc = jiff::tz::TimeZone::UTC;
        assert_eq!(time_in(1_700_000_000_000, &utc), "2023-11-14 22:13 UTC");
        let tokyo = jiff::tz::TimeZone::get("Asia/Tokyo").unwrap();
        assert_eq!(time_in(1_700_000_000_000, &tokyo), "2023-11-15 07:13 JST");
    }

    #[test]
    fn the_seconds_variant_tells_apart_instants_within_a_minute() {
        let utc = jiff::tz::TimeZone::UTC;
        let a = format_time(1_700_000_005_000, &utc, "%Y-%m-%d %H:%M:%S %Z");
        let b = format_time(1_700_000_035_000, &utc, "%Y-%m-%d %H:%M:%S %Z");
        assert_eq!(a, "2023-11-14 22:13:25 UTC");
        assert_ne!(a, b);
        assert_eq!(
            time_in(1_700_000_005_000, &utc),
            time_in(1_700_000_035_000, &utc),
            "the minute format cannot"
        );
    }

    #[test]
    fn an_instant_outside_the_supported_range_shows_one_fallback_text() {
        assert_eq!(
            time_in(i64::MAX, &jiff::tz::TimeZone::UTC),
            TIME_UNAVAILABLE
        );
    }

    #[test]
    fn github_links_carry_identifiable_owner_and_repository_context() {
        assert_eq!(
            github_link_label("https://github.com/Acme/kit/issues/42").as_deref(),
            Some("Acme/kit #42")
        );
        assert_eq!(
            github_link_label("https://github.com/Acme/kit/issues/42#issuecomment-77").as_deref(),
            Some("Acme/kit #42 (comment)")
        );
        assert_eq!(
            github_link_label("https://github.com/Acme/kit/pull/81#pullrequestreview-9").as_deref(),
            Some("Acme/kit #81 (review)")
        );
        assert_eq!(
            github_link_label("https://github.com/Acme/kit/commit/0123456789abcdef").as_deref(),
            Some("Acme/kit@0123456")
        );
        assert_eq!(
            github_link_label("https://user:secret@github.com/Acme/kit/issues/42"),
            None
        );
        let extracted = extract_github_links(
            "Observed [GitHub issue #42 changed](<https://github.com/Acme/kit/issues/42>) and PR https://github.com/Acme/kit/pull/81.",
        );
        assert_eq!(
            extracted,
            vec![
                (
                    "Acme/kit #42".to_owned(),
                    "https://github.com/Acme/kit/issues/42".to_owned()
                ),
                (
                    "Acme/kit #81".to_owned(),
                    "https://github.com/Acme/kit/pull/81".to_owned()
                ),
            ]
        );
    }
}

#[cfg(test)]
mod disclosure_tests {
    use super::*;
    use egui_kittest::Harness;
    use egui_kittest::kittest::{NodeT, Queryable};

    #[test]
    fn details_rows_honor_native_expand_and_collapse_actions() {
        let mut harness = Harness::new_ui_state(
            |ui, open: &mut [bool; 3]| {
                for (index, title) in ["Connection", "Pinned", "Disabled"].into_iter().enumerate() {
                    ui.add_enabled_ui(index != 2, |ui| {
                        Row {
                            title,
                            pinned: index == 1,
                            ..Default::default()
                        }
                        .show(
                            ui,
                            Some(&mut open[index]),
                            &mut (),
                            |_, _| {},
                            |ui, _| {
                                ui.label(format!("{title} details"));
                            },
                        );
                    });
                }
            },
            [false, true, false],
        );
        harness.run_steps(2);

        for (title, action, open) in [
            ("Connection", Action::Collapse, false),
            ("Connection", Action::Expand, true),
            ("Connection", Action::Expand, true),
            ("Pinned", Action::Collapse, true),
            ("Disabled", Action::Expand, true),
            ("Connection", Action::Collapse, false),
            ("Connection", Action::Collapse, false),
        ] {
            let label = format!("Details of {title}");
            let node = harness.get_by_label(&label).accesskit_node();
            assert_eq!(node.is_disabled(), title != "Connection");
            let (target_node, target_tree) = node.locate();
            harness
                .input_mut()
                .events
                .push(egui::Event::AccessKitActionRequest(
                    egui::accesskit::ActionRequest {
                        action,
                        target_node,
                        target_tree,
                        data: None,
                    },
                ));
            harness.run_steps(2);
            assert_eq!(*harness.state(), [open, true, false]);
            assert_eq!(harness.query_by_label("Connection details").is_some(), open);
            assert!(harness.query_by_label("Pinned details").is_some());
            assert!(harness.query_by_label("Disabled details").is_none());
        }

        let disclosure = harness.get_by_label("Details of Connection");
        assert_eq!(
            disclosure.accesskit_node().data().is_expanded(),
            Some(false)
        );
        disclosure.click();
        harness.run_steps(2);
        let disclosure = harness.get_by_label("Details of Connection");
        assert_eq!(disclosure.accesskit_node().data().is_expanded(), Some(true));
        disclosure.focus();
        harness.run_steps(2);
        harness.key_press(egui::Key::Space);
        harness.run_steps(2);
        assert_eq!(*harness.state(), [false, true, false]);
    }
}
