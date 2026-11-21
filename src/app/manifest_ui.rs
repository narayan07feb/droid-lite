use super::*;
use crate::manifest::{Kind, Manifest, Snapshot, Source, Unavailable};
use std::{sync::Arc, time::Duration};

const REFRESH: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(super) struct View {
    selected: Option<PathBuf>,
    loaded: Option<Loaded>,
}

struct Loaded {
    module: PathBuf,
    variant: String,
    generation: u64,
    next_check: Instant,
    snapshot: Snapshot,
    layout: HashMap<usize, Arc<egui::Galley>>,
    visible: std::ops::Range<usize>,
    layout_style: Option<(FontId, bool, f32)>,
    caret: Option<usize>,
    hovered: Option<usize>,
    inspected: Option<usize>,
    #[cfg(test)]
    row_positions: HashMap<usize, egui::Pos2>,
}

impl App {
    pub(super) fn manifest_tab_available(&self, path: &Path) -> bool {
        path.file_name()
            .is_some_and(|name| name == "AndroidManifest.xml")
            && self
                .project
                .as_ref()
                .and_then(|p| p.module_of(path))
                .is_some_and(|m| {
                    path.strip_prefix(&m.dir)
                        .is_ok_and(|rel| !rel.starts_with("build"))
                        && !crate::manifest::gradle_cache(path)
                        && !crate::libs::is_archive_path(path)
                })
    }

    pub(super) fn merged_manifest_selected(&self) -> bool {
        self.tabs.get(self.active).is_some_and(|tab| {
            self.manifest_view.selected.as_ref() == Some(&tab.path)
                && self.manifest_tab_available(&tab.path)
        })
    }

    pub(super) fn select_merged_manifest(&mut self, path: Option<PathBuf>) {
        self.manifest_view.selected = path;
        self.completion = None;
    }

    pub(super) fn goto_manifest_source(&mut self) -> bool {
        if !self.merged_manifest_selected() {
            return false;
        }
        self.refresh_manifest();
        let source = (!self.unsaved_manifest())
            .then_some(self.manifest_view.loaded.as_ref())
            .flatten()
            .and_then(|loaded| {
                if loaded.snapshot.changed() {
                    return None;
                }
                let doc = loaded.snapshot.result.as_ref().ok()?;
                let span = doc.link_at(loaded.hovered.or(loaded.caret)?)?;
                span.sources
                    .first()
                    .filter(|source| source.position.is_some())
                    .cloned()
            });
        if let Some(source) = source {
            self.open_manifest_source(source);
        }
        true
    }

    fn open_manifest_source(&mut self, source: Source) {
        let Some((line, col)) = source.position else {
            return;
        };
        self.open_file(&source.path, None);
        if let Some(tab) = self
            .tabs
            .get_mut(self.active)
            .filter(|t| t.path == source.path.as_ref())
        {
            if source.kind == Kind::Library {
                tab.readonly = true;
            }
            tab.goto = Some(lsp::offset(&tab.text, line - 1, col - 1));
        }
    }

    fn unsaved_manifest(&self) -> bool {
        self.manifest_view.loaded.as_ref().is_some_and(|loaded| {
            self.tabs
                .iter()
                .any(|tab| tab.dirty() && loaded.snapshot.uses(&tab.path))
        })
    }

    fn refresh_manifest(&mut self) {
        let Some(project) = &self.project else { return };
        let Some(module) = project.module_of(&self.tabs[self.active].path) else {
            return;
        };
        let now = Instant::now();
        let load = self.manifest_view.loaded.as_mut().is_none_or(|loaded| {
            loaded.module != module.dir
                || loaded.variant != self.variant
                || loaded.generation != self.outputs_gen
                || (now >= loaded.next_check && {
                    loaded.next_check = now + REFRESH;
                    loaded.snapshot.changed()
                })
        });
        if load {
            self.manifest_view.loaded = Some(Loaded {
                module: module.dir.clone(),
                variant: self.variant.clone(),
                generation: self.outputs_gen,
                next_check: now + REFRESH,
                snapshot: Snapshot::load(project, &module.dir, &self.variant),
                layout: HashMap::new(),
                visible: 0..0,
                layout_style: None,
                caret: None,
                hovered: None,
                inspected: None,
                #[cfg(test)]
                row_positions: HashMap::new(),
            });
        }
    }

    pub(super) fn merged_manifest(&mut self, ui: &mut Ui) {
        self.refresh_manifest();
        ui.ctx().request_repaint_after(REFRESH);
        let unsaved = self.unsaved_manifest();
        let Some(loaded) = &mut self.manifest_view.loaded else {
            return;
        };
        if let Err(reason) = loaded.snapshot.result {
            let detail = match reason {
                Unavailable::Missing => "Merged manifest or merger report is missing.",
                Unavailable::Stale => "A source manifest changed after the last merge.",
                Unavailable::Invalid => "The merged XML or merger report could not be read.",
            };
            build_first(ui, &self.variant, detail);
            return;
        }
        if unsaved {
            build_first(
                ui,
                &self.variant,
                "Save your manifest changes before building.",
            );
            return;
        }
        let root = &self.project.as_ref().unwrap().root;
        let id = egui::IdSalt::new((&loaded.module, &loaded.variant));
        let source = ui
            .push_id(id, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&loaded.variant).strong());
                    ui.label(RichText::new("Read-only").weak());
                });
                ui.separator();
                ui.spacing_mut().item_spacing.x = 0.0;
                let side_width = (ui.available_width() * 0.31).clamp(132.0, 280.0);
                let xml_width = (ui.available_width() - side_width).max(40.0);
                let height = ui.available_height();
                ui.horizontal_top(|ui| {
                    let xml = ui
                        .allocate_ui_with_layout(
                            egui::vec2(xml_width, height),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.set_max_width(xml_width);
                                ui.set_clip_rect(ui.clip_rect().intersect(
                                    egui::Rect::from_min_size(
                                        ui.min_rect().min,
                                        egui::vec2(xml_width, height),
                                    ),
                                ));
                                manifest_xml(ui, loaded)
                            },
                        )
                        .inner;
                    ui.separator();
                    let list = ui
                        .vertical(|ui| {
                            ui.set_max_width(side_width);
                            let doc = loaded.snapshot.result.as_ref().unwrap();
                            let selected = loaded.inspected.and_then(|at| doc.link_at(at));
                            sources(ui, doc, selected.map_or(&[], |span| &span.sources), root)
                        })
                        .inner;
                    xml.or(list)
                })
                .inner
            })
            .inner;
        if let Some(source) = source
            && !loaded.snapshot.changed()
        {
            self.open_manifest_source(source);
        }
    }
}

fn build_first(ui: &mut Ui, variant: &str, detail: &str) {
    ui.add_space(12.0);
    ui.heading(format!("Build {variant} first"));
    ui.label(detail);
}

fn tint(ui: &Ui, kind: Kind) -> Color32 {
    let (light, dark) = match kind {
        Kind::Own => ([22, 112, 75], [121, 207, 169]),
        Kind::Module => ([32, 91, 167], [130, 181, 242]),
        Kind::Library => ([133, 63, 159], [210, 159, 233]),
        Kind::Generated => ([133, 91, 18], [219, 187, 113]),
    };
    let [r, g, b] = if ui.visuals().dark_mode { dark } else { light };
    Color32::from_rgb(r, g, b)
}

fn manifest_xml(ui: &mut Ui, loaded: &mut Loaded) -> Option<Source> {
    let doc = loaded.snapshot.result.as_ref().unwrap();
    let font = FontId::monospace(crate::theme::font_size());
    let style = (
        font.clone(),
        ui.visuals().dark_mode,
        ui.ctx().pixels_per_point(),
    );
    if loaded.layout_style.as_ref() != Some(&style) {
        loaded.layout.clear();
        loaded.layout_style = Some(style);
    }
    let (row_height, character_width) =
        ui.fonts_mut(|fonts| (fonts.row_height(&font), fonts.glyph_width(&font, '0')));
    let focus = ui.scope_id().with("merged_manifest_focus");
    let focused = ui.memory(|memory| memory.has_focus(focus));
    let mut scroll = egui::ScrollArea::both()
        .id_salt("merged_xml")
        .auto_shrink([false, false]);
    if focused {
        let caret = loaded.caret.unwrap_or(0);
        if let Some(next) = move_caret(ui, doc, caret) {
            loaded.caret = Some(next);
            loaded.inspected = Some(next);
            let row = doc.line_of(next);
            if !loaded.visible.contains(&row) {
                scroll = scroll.vertical_scroll_offset(row.saturating_sub(2) as f32 * row_height);
            }
        }
    }
    let width = (doc.longest_line as f32 * character_width + 12.0).max(ui.available_width());
    loaded.hovered = None;
    #[cfg(test)]
    loaded.row_positions.clear();
    ui.spacing_mut().item_spacing.y = 0.0;
    let output = scroll.show_rows(ui, row_height, doc.line_count(), |ui, rows| {
        loaded
            .layout
            .retain(|row, _| (rows.start.saturating_sub(24)..rows.end + 24).contains(row));
        let mut jump = None;
        for row in rows.clone() {
            let range = doc.line_range(row);
            let row_text = &doc.xml[range.clone()];
            let galley = loaded.layout.entry(row).or_insert_with(|| {
                let mut job = egui::text::LayoutJob::default();
                let mut end = range.start;
                let base = ui.visuals().text_color();
                for span in doc.spans_in(&range) {
                    let start = span.range.start.max(range.start);
                    let stop = span.range.end.min(range.end);
                    let color = span
                        .sources
                        .first()
                        .map_or(base, |source| tint(ui, source.kind));
                    if end < start {
                        job.append(
                            &doc.xml[end..start],
                            0.0,
                            egui::TextFormat::simple(font.clone(), base),
                        );
                    }
                    job.append(
                        &doc.xml[start..stop],
                        0.0,
                        egui::TextFormat::simple(font.clone(), color),
                    );
                    end = stop;
                }
                if end < range.end {
                    job.append(
                        &doc.xml[end..range.end],
                        0.0,
                        egui::TextFormat::simple(font.clone(), base),
                    );
                }
                ui.fonts_mut(|fonts| fonts.layout_job(job))
            });
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(width, row_height), egui::Sense::click());
            response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, row_text));
            let pos = rect.min + egui::vec2(5.0, 0.0);
            ui.painter()
                .galley(pos, galley.clone(), ui.visuals().text_color());
            #[cfg(test)]
            loaded.row_positions.insert(row, pos);
            if focused
                && let Some(at) = loaded
                    .caret
                    .filter(|&at| range.start <= at && at <= range.end)
            {
                let i = doc.xml[range.start..at].chars().count();
                let cursor = galley
                    .pos_from_cursor(CCursor::new(i))
                    .translate(pos.to_vec2());
                ui.painter().vline(
                    cursor.min.x,
                    cursor.min.y..=cursor.max.y,
                    (1.0, ui.visuals().text_color()),
                );
            }
            let pointer = response
                .hover_pos()
                .or_else(|| response.interact_pointer_pos());
            if let Some(pointer) = pointer {
                let cursor = galley.cursor_from_pos(pointer - pos);
                let caret = range.start + cursor_byte(row_text, cursor.index.into());
                let link = (pointer.x >= pos.x
                    && pointer.x < pos.x + galley.size().x
                    && caret < range.end)
                    .then(|| doc.link_at(caret))
                    .flatten();
                if let Some(span) = link.filter(|span| !span.sources.is_empty()) {
                    loaded.hovered = Some(caret);
                    loaded.inspected = Some(caret);
                    if let Some(source) = span
                        .sources
                        .first()
                        .filter(|source| source.position.is_some())
                    {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        if response.clicked() {
                            jump = Some(source.clone());
                        }
                    }
                }
                if response.clicked() {
                    ui.memory_mut(|memory| memory.request_focus(focus));
                    loaded.caret = Some(caret);
                }
            }
        }
        loaded.visible = rows;
        jump
    });
    ui.interact(
        output.inner_rect,
        focus,
        egui::Sense::focusable_noninteractive(),
    );
    output.inner
}

fn cursor_byte(line: &str, column: usize) -> usize {
    line.char_indices()
        .nth(column)
        .map_or(line.len(), |(byte, _)| byte)
}

fn move_caret(ui: &mut Ui, doc: &Manifest, caret: usize) -> Option<usize> {
    let row = doc.line_of(caret);
    let line = doc.line_range(row);
    let key = ui.input_mut(|input| {
        [
            Key::ArrowLeft,
            Key::ArrowRight,
            Key::ArrowUp,
            Key::ArrowDown,
            Key::Home,
            Key::End,
        ]
        .into_iter()
        .find(|&key| input.consume_key(Modifiers::NONE, key))
    })?;
    let next = match key {
        Key::ArrowLeft => doc.xml[..caret]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i),
        Key::ArrowRight => caret + doc.xml[caret..].chars().next().map_or(0, char::len_utf8),
        Key::Home => line.start,
        Key::End => line.end,
        Key::ArrowUp | Key::ArrowDown => {
            let col = doc.xml[line.start..caret].chars().count();
            let row = if key == Key::ArrowUp {
                row.saturating_sub(1)
            } else {
                (row + 1).min(doc.line_count() - 1)
            };
            let line = doc.line_range(row);
            line.start + cursor_byte(&doc.xml[line], col)
        }
        _ => unreachable!(),
    };
    Some(next)
}

fn sources(ui: &mut Ui, doc: &Manifest, selected: &[Source], root: &Path) -> Option<Source> {
    egui::ScrollArea::vertical()
        .id_salt("manifest_sources")
        .show(ui, |ui| {
            let mut open = None;
            if !selected.is_empty() {
                ui.strong("Contributors");
                for source in selected {
                    if source_button(ui, source, root, true) {
                        open = Some(source.clone());
                    }
                }
                ui.separator();
            }
            ui.strong("Manifest Sources");
            for (kind, label) in [
                (Kind::Own, "Own module"),
                (Kind::Module, "Other modules"),
                (Kind::Library, "Libraries"),
            ] {
                let mut entries = doc.sources.iter().filter(|s| s.kind == kind).peekable();
                if entries.peek().is_some() {
                    ui.label(RichText::new(label).color(tint(ui, kind)).small());
                    for source in entries {
                        if source_button(ui, source, root, false) {
                            open = Some(source.clone());
                        }
                    }
                }
            }
            open
        })
        .inner
}

fn source_button(ui: &mut Ui, source: &Source, root: &Path, position: bool) -> bool {
    let color = tint(ui, source.kind);
    let Some((line, col)) = source.position else {
        ui.label(RichText::new("Generated by manifest merger").color(color));
        return false;
    };
    let path = source.path.strip_prefix(root).unwrap_or(&source.path);
    let name = source
        .library
        .as_deref()
        .map_or_else(|| path.display().to_string(), str::to_owned);
    let label = if position {
        format!("{name}:{line}:{col}")
    } else {
        name
    };
    ui.add(
        egui::Button::new(RichText::new(label).color(color))
            .truncate()
            .frame(false),
    )
    .on_hover_text(format!("{}:{line}:{col}", source.path.display()))
    .clicked()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::tests::Fixture;
    use egui_kittest::{Harness, kittest::Queryable};

    fn harness(fixture: &Fixture) -> Harness<'static, App> {
        let root = fixture.0.clone();
        let mut h = Harness::builder()
            .with_size([1440.0, 900.0])
            .build_eframe(move |cc| App::new(cc, Some(root)));
        for _ in 0..300 {
            h.step();
            if h.state().project.is_some() {
                return h;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("fixture project did not open");
    }

    fn token_position(h: &Harness<'static, App>, token: &str) -> egui::Pos2 {
        let loaded = h.state().manifest_view.loaded.as_ref().unwrap();
        let doc = loaded.snapshot.result.as_ref().unwrap();
        let i = doc.xml.find(token).unwrap();
        let row = doc.line_of(i);
        let col = doc.xml[doc.line_range(row).start..i].chars().count();
        loaded.layout[&row]
            .pos_from_cursor(CCursor::new(col + 1))
            .translate(loaded.row_positions[&row].to_vec2())
            .center()
    }

    fn click(h: &mut Harness<'static, App>, point: egui::Pos2) {
        h.hover_at(point);
        for pressed in [true, false] {
            h.event(egui::Event::PointerButton {
                pos: point,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            });
            h.step();
        }
        h.step();
    }

    #[test]
    fn merged_manifest_tab_navigates_to_module_and_read_only_library_sources() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor");
        let mut h = harness(&fixture);
        let app = fixture.0.join("app/src/main/AndroidManifest.xml");
        h.state_mut().open_file(&app, None);
        h.step();
        h.get_by_label("Merged Manifest").click();
        h.step();
        h.get_by_label("Manifest Sources");

        let point = token_position(&h, "<activity");
        h.hover_at(point);
        h.step();
        h.get_by_label("feature/src/main/AndroidManifest.xml:3:9")
            .click();
        for _ in 0..3 {
            h.step();
        }
        let active = &h.state().tabs[h.state().active];
        assert!(
            active
                .path
                .ends_with("feature/src/main/AndroidManifest.xml")
        );
        assert!(active.text[active.cursor..].starts_with("<activity"));
        h.state_mut().open_file(&app, None);
        h.step();
        h.get_by_label("Merged Manifest").click();
        h.step();

        let point = token_position(&h, "android:enabled");
        h.hover_at(point);
        h.step();
        h.key_press_modifiers(Modifiers::COMMAND, Key::B);
        for _ in 0..3 {
            h.step();
        }
        let active = &h.state().tabs[h.state().active];
        assert!(
            active
                .path
                .ends_with("feature/src/main/AndroidManifest.xml")
        );
        assert!(active.text[active.cursor..].starts_with("android:enabled"));

        h.state_mut().open_file(&app, None);
        h.step();
        h.get_by_label("Merged Manifest").click();
        h.step();
        let point = token_position(&h, "<receiver");
        click(&mut h, point);
        let active = &h.state().tabs[h.state().active];
        assert!(
            active
                .path
                .ends_with("transformed/library/AndroidManifest.xml")
        );
        assert!(active.readonly);
        assert!(active.text[active.cursor..].starts_with("<receiver"));
        h.event(egui::Event::Text("changed".into()));
        h.key_press(Key::Enter);
        h.step();
        assert!(!h.state().tabs[h.state().active].dirty());

        h.state_mut().open_file(&app, None);
        h.step();
        h.get_by_label("Merged Manifest").click();
        h.step();
        h.state_mut().variant = "release".into();
        h.step();
        token_position(&h, "android.permission.INTERNET");
    }
    #[test]
    fn opens_1400_line_view_under_300_ms() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor perf");
        fixture.make_large();
        let mut h = harness(&fixture);
        let source = fixture.0.join("app/src/release/AndroidManifest.xml");
        h.state_mut().open_file(&source, None);
        h.step();

        let start = Instant::now();
        h.get_by_label("Merged Manifest").click();
        h.step();
        let elapsed = start.elapsed();
        eprintln!("1,400-line merged view opened in {elapsed:?}");
        h.get_by_label("Manifest Sources");
        assert!(elapsed < Duration::from_millis(300), "{elapsed:?}");
    }
}
