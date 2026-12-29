//! The rail (redesign B, picture B2-1): project, branch, the seven rooms with their state in words,
//! and at the bottom the build variant, the device, App, Help and Settings. It takes the place of
//! the old toolbar. A room is a view of the panels that are already there (the bottom panel's tab,
//! the sidebar's Pull requests), so nothing new is stored and the session file does not change.

use super::{App, Bottom};
use crate::icons as ic;
use crate::keymap::{self, Action};
use crate::theme;
use egui::{Align2, CornerRadius, FontId, RichText, Stroke, Ui};

pub(super) const WIDTH: f32 = 136.0;
/// A room's row (name over its state), and where its text starts.
const ROOM_H: f32 = 46.0;
const INSET: f32 = 8.0;
const PAD: f32 = 16.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Room {
    Code,
    Find,
    Review,
    Build,
    Device,
    Tests,
    Speed,
}

impl Room {
    pub(super) const ALL: [Room; 7] = [
        Room::Code,
        Room::Find,
        Room::Review,
        Room::Build,
        Room::Device,
        Room::Tests,
        Room::Speed,
    ];

    pub(super) fn name(self) -> &'static str {
        match self {
            Room::Code => "Code",
            Room::Find => "Find",
            Room::Review => "Review",
            Room::Build => "Build",
            Room::Device => "Device",
            Room::Tests => "Tests",
            Room::Speed => "Speed",
        }
    }

    /// The bottom panel's tab that shows this room (Code and Review have none).
    fn bottom(self) -> Option<Bottom> {
        match self {
            Room::Find => Some(Bottom::Find),
            Room::Build => Some(Bottom::Build),
            Room::Device => Some(Bottom::Logcat),
            Room::Tests => Some(Bottom::Tests),
            Room::Speed => Some(Bottom::Performance),
            Room::Code | Room::Review => None,
        }
    }
}

impl App {
    /// The room the window shows now: an open bottom tab (Problems belongs to Code), else the pull
    /// requests in the sidebar, else Code (also in focus mode).
    pub(super) fn room(&self) -> Room {
        if self.focus {
            return Room::Code; // focus mode shows only the editor
        }
        if self.show_bottom
            && let Some(r) = Room::ALL.into_iter().find(|r| r.bottom() == Some(self.bottom))
        {
            return r;
        }
        if self.show_project && self.prs.shown {
            return Room::Review;
        }
        Room::Code
    }

    /// Shows a room with the panels that are there: its bottom tab, or the pull requests.
    pub(super) fn go_room(&mut self, room: Room) {
        self.focus = false;
        match room {
            // Problems is Code's tab: Logcat and the test watchers, which run while their tab is
            // the one picked, stop when the panel closes
            Room::Code => {
                self.show_bottom = false;
                self.bottom = Bottom::Problems;
                self.prs.shown = false;
                // the drawer as it was before Review opened it
                if let Some(was) = self.drawer_before_review.take() {
                    self.show_project = was;
                }
            }
            Room::Review => {
                if self.drawer_before_review.is_none() && !(self.show_project && self.prs.shown) {
                    self.drawer_before_review = Some(self.show_project);
                }
                self.show_bottom = false;
                self.bottom = Bottom::Problems;
                self.prs.shown = true;
                self.show_project = true;
            }
            _ => {
                if let Some(b) = room.bottom() {
                    self.bottom = b;
                }
                self.show_bottom = true;
                // the Find room takes the old search box's place: with nothing found yet, search
                if room == Room::Find && self.found.is_empty() && self.find_rx.is_none() {
                    self.search = Some(super::Search::new(super::SearchKind::Everywhere));
                }
            }
        }
    }

    /// Shows a list of found places (or cases to pick) in its bottom tab, with the panel (also out
    /// of focus mode): it has no toast, so after the Code or Review room closed the panel it would stay hidden.
    /// Builds, tests and runs only switch the tab; a toast tells when they end (`toast`).
    pub(super) fn open_bottom(&mut self, b: Bottom) {
        self.bottom = b;
        self.show_bottom = true;
        self.focus = false;
    }

    /// Runs a search that redoes one the user asked for earlier (after a download, or as a
    /// fallback): it fills the Find list in place, and a panel the user left since stays as it is.
    pub(super) fn search_again(&mut self, f: impl FnOnce(&mut Self)) {
        let was = (self.bottom, self.show_bottom, self.focus);
        f(self);
        if was.0 != Bottom::Find || !was.1 || was.2 {
            (self.bottom, self.show_bottom, self.focus) = was;
        }
    }

    /// The problems of the open file and of the last build (the Problems tab shows the same).
    pub(super) fn problem_count(&self) -> usize {
        self.tabs
            .get(self.active)
            .map_or(0, |t| t.lints.len() + t.diagnostics.len())
            + self.build_problems.values().map(Vec::len).sum::<usize>()
    }

    /// A room's live state in a few words, under its name.
    pub(super) fn room_state(&self, room: Room) -> String {
        let count = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        match room {
            Room::Code => match self.problem_count() {
                0 => "No problems".into(),
                n => count(n, "problem", "problems"),
            },
            Room::Find if self.find_rx.is_some() => "Searching…".into(),
            Room::Find if self.found.is_empty() => "Shift Shift".into(),
            Room::Find => count(self.found.len(), "result", "results"),
            Room::Review => match self.prs.filter.and_then(|f| self.prs.lists.get(&f)) {
                Some(Ok(list)) => format!("{} open", list.len()),
                _ => "Pull requests".into(),
            },
            Room::Build if self.gradle.is_some() => "Building…".into(),
            Room::Build => match self.build_done {
                None => "Not run".into(),
                Some(None) => "Stopped".into(),
                Some(Some(code)) => {
                    let errors = self.build_problems.values().flatten().filter(|p| p.2 == 1).count();
                    match (errors, code) {
                        (_, -1) | (0, 1..) | (0, ..0) => "Failed".into(), // -1: could not start
                        (0, 0) => "Done".into(),
                        (n, _) => count(n, "error", "errors"),
                    }
                }
            },
            Room::Device => self
                .logcat
                .device
                .as_ref()
                .and_then(|s| self.logcat.devices().iter().find(|d| &d.serial == s))
                .map_or_else(|| "No device".into(), |d| d.label.clone()),
            Room::Tests if self.tests.running() => "Testing…".into(),
            Room::Tests if self.tests.discovering.is_some() => "Checking…".into(),
            Room::Tests if self.tests.plugins.is_empty() => "Not set up".into(),
            Room::Tests => count(self.tests.plugins.len(), "plugin", "plugins"),
            Room::Speed => match self.perf.summary() {
                Some((median, _)) => format!("{median:.0} ms a frame"),
                None => "Idle".into(),
            },
        }
    }

    /// The rail. Before a project is open it holds only the project menu.
    pub(super) fn rail(&mut self, ui: &mut Ui) {
        let t = theme::t();
        // egui's own widgets on the grey rail: light text, no edges, the rail's hover
        let v = ui.visuals_mut();
        v.override_text_color = Some(t.rail_text);
        v.indent_has_left_vline = false; // egui's indent line showed down the rail's left edge
        for w in [
            &mut v.widgets.inactive,
            &mut v.widgets.hovered,
            &mut v.widgets.active,
            &mut v.widgets.open,
        ] {
            w.fg_stroke.color = t.rail_text;
            w.bg_stroke = Stroke::NONE;
            w.bg_fill = t.rail_hover;
            w.weak_bg_fill = t.rail_hover;
        }
        v.widgets.inactive.bg_fill = t.rail;
        v.widgets.inactive.weak_bg_fill = t.rail;
        let id = ui.scope_id().with("rail_bottom_h");
        let bottom_h: f32 = ui.data(|d| d.get_temp(id)).unwrap_or(150.0);
        egui::ScrollArea::vertical()
            .id_salt("rail")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.add_space(4.0);
                self.rail_project(ui);
                let open = self.project.is_some();
                if open {
                    if let Some(b) = self.branch.clone() {
                        self.rail_branch(ui, &b);
                    }
                    ui.add_space(14.0);
                    let now = self.room();
                    for room in Room::ALL {
                        let state = self.room_state(room);
                        if room_row(ui, room.name(), &state, room == now).clicked() {
                            self.go_room(room);
                        }
                    }
                }
                // the rest sits at the bottom when the window is tall enough, else after the rooms
                ui.add_space((ui.available_height() - bottom_h).max(12.0));
                let top = ui.cursor().top();
                ui.indent("rail_bottom", |ui| {
                    ui.set_max_width(WIDTH - 2.0 * PAD);
                    self.run_controls(ui, WIDTH - 2.0 * PAD);
                    ui.add_space(6.0);
                    // before a project opens the Device room's captures sit here (the old toolbar
                    // had them), on the editor's ground so their colours read as in the room
                    if !open {
                        egui::Frame::NONE
                            .fill(t.editor_bg)
                            .corner_radius(6)
                            .inner_margin(4)
                            .show(ui, |ui| {
                                ui.set_style(ui.ctx().global_style());
                                ui.horizontal(|ui| self.capture_controls(ui));
                            });
                        ui.add_space(6.0);
                    }
                    ui.horizontal(|ui| {
                        self.help_menu(ui);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add(egui::Button::new(RichText::new("Settings").color(t.rail_weak)).frame(false))
                                .on_hover_text("Settings")
                                .clicked()
                            {
                                self.show_settings = true;
                            }
                        });
                    });
                });
                let used = ui.cursor().top() - top + 4.0;
                ui.data_mut(|d| d.insert_temp(id, used));
            });
    }

    /// The project's name: a menu with Translations, Open project and New window.
    fn rail_project(&mut self, ui: &mut Ui) {
        let name = self
            .project
            .as_ref()
            .map_or("Open project…".to_string(), |p| p.name.clone());
        let font = egui::TextStyle::Button.resolve(ui.style());
        let shown = theme::elide(ui, &name, &font, WIDTH - 2.0 * PAD - 20.0);
        ui.indent("rail_project", |ui| {
            ui.menu_button(RichText::new(format!("{shown}  ▾")).strong(), |ui| {
                if ui.button("Translations…").clicked() {
                    ui.close();
                    self.translations.open = true;
                }
                if ui.button("Open project…").clicked() {
                    ui.close();
                    if let Some(dir) = rfd::FileDialog::new()
                        .set_title("Open an Android project folder")
                        .pick_folder()
                    {
                        self.open_project(&dir, &ui.ctx().clone());
                    }
                }
                if ui
                    .add(
                        egui::Button::new("New window…")
                            .shortcut_text(keymap::text(self.keymap, Action::NewWindow)),
                    )
                    .clicked()
                {
                    ui.close();
                    self.new_window();
                }
            })
            .response
            .on_hover_text(format!("{name}\nOpen a project, or a second one in a new window"));
        });
    }

    /// The branch, cut with … to the rail's width: it opens the branch's changes.
    fn rail_branch(&mut self, ui: &mut Ui, branch: &str) {
        let t = theme::t();
        let font = egui::TextStyle::Button.resolve(ui.style());
        let shown = theme::elide(ui, branch, &font, WIDTH - 2.0 * PAD - 16.0);
        ui.indent("rail_branch", |ui| {
            let text = RichText::new(format!("{}  {shown}", ic::GIT_BRANCH)).color(t.rail_weak);
            if ui
                .add(egui::Button::new(text).frame(false))
                .on_hover_text(format!("{branch}\nShow this branch's changes"))
                .clicked()
            {
                self.right = super::Right::Changes;
                self.show_right = true;
                self.focus = false;
            }
        });
    }
}

/// One room: its name, its state under it; the room shown now sits on the editor's ground.
fn room_row(ui: &mut Ui, name: &str, state: &str, on: bool) -> egui::Response {
    let t = theme::t();
    let (rect, r) = ui.allocate_exact_size(egui::vec2(WIDTH, ROOM_H), egui::Sense::click());
    r.widget_info(|| {
        let mut info = egui::WidgetInfo::selected(egui::Role::Tab, true, on, name);
        info.hint_text = Some(state.to_string());
        info
    });
    if ui.is_rect_visible(rect) {
        let row = rect.with_min_x(rect.left() + INSET);
        let p = ui.painter();
        let left = CornerRadius { nw: 8, sw: 8, ne: 0, se: 0 };
        let (fg, weak) = if on {
            p.rect_filled(row, left, t.editor_bg);
            // the accent line, like the active file tab: the grey room alone is about 1.3:1 on the
            // grey rail in dark
            let bar = egui::Rect::from_min_size(row.left_top() + egui::vec2(0.0, 8.0), egui::vec2(3.0, row.height() - 16.0));
            p.rect_filled(bar, 1.5, t.accent);
            (t.text, t.weak)
        } else {
            if r.hovered() {
                p.rect_filled(row, left, t.rail_hover);
            }
            (t.rail_text, t.rail_weak)
        };
        let x = row.left() + PAD;
        p.text(egui::pos2(x, row.top() + 5.0), Align2::LEFT_TOP, name, FontId::proportional(13.0), fg);
        let font = FontId::proportional(11.0);
        let state = theme::elide(ui, state, &font, WIDTH - INSET - PAD - 6.0);
        p.text(egui::pos2(x, row.top() + 24.0), Align2::LEFT_TOP, state, font, weak);
        if r.has_focus() {
            // keyboard focus (Tab): an outline, as egui's own widgets show
            let edge = if on { t.control } else { t.rail_weak }; // 3:1 on the editor, the rail and its hover
            p.rect_stroke(row.shrink(1.0), left, egui::Stroke::new(1.5, edge), egui::StrokeKind::Inside);
        }
    }
    if r.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    r
}
