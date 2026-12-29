//! Look and feel: a dark and a light palette (close to the new IntelliJ themes), the Mac system fonts
//! (SF Pro for the UI, SF Mono for code) and Phosphor icons as a fallback font.

use egui::{Color32, CornerRadius, FontData, FontDefinitions, FontFamily, Margin, Stroke, Visuals};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

pub struct Theme {
    pub text: Color32,
    pub weak: Color32,
    pub gutter: Color32,
    pub current_line: Color32,
    pub accent: Color32,
    pub editor_bg: Color32,
    pub panel_bg: Color32,
    pub border: Color32,
    /// The 1 pt edge of buttons, checkboxes and fields: at least 3:1 on the panel and the editor.
    pub control: Color32,
    pub selection: Color32,
    pub hover: Color32,
    /// The selected tab's pill, and the frame of popups.
    pub raised: Color32,
    pub link: Color32,
    // signals: passed / added, warning, error, info
    pub ok: Color32,
    pub warn: Color32,
    pub error: Color32,
    pub info: Color32,
    /// Fills of added and removed diff rows: code colours stay readable on them.
    pub added: Color32,
    pub removed: Color32,
    // syntax colours
    pub code: Color32,
    pub keyword: Color32,
    pub string: Color32,
    pub number: Color32,
    pub comment: Color32,
    pub annotation: Color32,
    pub call: Color32,
    pub type_: Color32,
    // the rail (redesign B): the same in dark and light
    pub rail: Color32,
    pub rail_text: Color32,
    /// A room's state and the small links at the bottom of the rail.
    pub rail_weak: Color32,
    /// A room or control under the pointer (no design token: the rail 7 % towards white).
    pub rail_hover: Color32,
    /// The App button on the rail, and its text.
    pub btn: Color32,
    pub on_btn: Color32,
}

// The rail (redesign PR 2), the same in dark and light: neutral dark grey (owner 25 Dec, "too green").
// `RAIL_HOVER` has no design token: the rail 7 % towards white. The App button keeps the mint fill.
const RAIL: Color32 = Color32::from_rgb(0x2A, 0x2C, 0x2F);
const RAIL_TEXT: Color32 = Color32::from_rgb(0xF1, 0xF2, 0xF3);
const RAIL_WEAK: Color32 = Color32::from_rgb(0xC4, 0xC8, 0xCC);
const RAIL_HOVER: Color32 = Color32::from_rgb(0x39, 0x3B, 0x3E);
const BTN: Color32 = Color32::from_rgb(0xA9, 0xF2, 0xCB);
const ON_BTN: Color32 = Color32::from_rgb(0x06, 0x28, 0x1A);

/// Redesign B, dark (owner 24 Dec; neutral grey 25 Dec: "too green"): grey ground, mint accent only
/// for Run, App, the active tab and signals. `hover` has no design token: it is
/// half-way between the panel and a raised row.
pub static DARK: Theme = Theme {
    text: Color32::from_rgb(0xE9, 0xEA, 0xEC),
    weak: Color32::from_rgb(0xB4, 0xB8, 0xBC),
    gutter: Color32::from_rgb(0xA8, 0xAE, 0xB4),
    current_line: Color32::from_rgb(0x21, 0x23, 0x26),
    accent: Color32::from_rgb(0x8C, 0xE9, 0xB9),
    editor_bg: Color32::from_rgb(0x17, 0x18, 0x1A),
    panel_bg: Color32::from_rgb(0x1F, 0x21, 0x23),
    border: Color32::from_rgb(0x36, 0x39, 0x3C),
    control: Color32::from_rgb(0x7E, 0x85, 0x8B),
    // moved a little from the 25 Dec list (comment and gutter 969CA2, selection 2F4A63): comments
    // keep 4.5:1 on an added row and on the selection
    selection: Color32::from_rgb(0x2A, 0x42, 0x59),
    hover: Color32::from_rgb(0x29, 0x2C, 0x2E),
    raised: Color32::from_rgb(0x34, 0x37, 0x3A),
    link: Color32::from_rgb(0xA5, 0xD8, 0xF3),
    ok: Color32::from_rgb(0x7F, 0xDD, 0xAE),
    warn: Color32::from_rgb(0xF5, 0xBA, 0x6B),
    error: Color32::from_rgb(0xFF, 0xA3, 0x9A),
    info: Color32::from_rgb(0xA5, 0xD8, 0xF3),
    added: Color32::from_rgb(0x16, 0x4A, 0x31),
    removed: Color32::from_rgb(0x4B, 0x26, 0x26),
    code: Color32::from_rgb(0xDF, 0xE1, 0xE4),
    keyword: Color32::from_rgb(0xC4, 0xB0, 0xF5),
    string: Color32::from_rgb(0xF2, 0xBE, 0x8A),
    number: Color32::from_rgb(0xF2, 0xBE, 0x8A),
    comment: Color32::from_rgb(0xA8, 0xAE, 0xB4),
    annotation: Color32::from_rgb(0xDD, 0xD2, 0x7E),
    call: Color32::from_rgb(0xA5, 0xD8, 0xF3),
    type_: Color32::from_rgb(0xDF, 0xE1, 0xE4),
    rail: RAIL,
    rail_text: RAIL_TEXT,
    rail_weak: RAIL_WEAK,
    rail_hover: RAIL_HOVER,
    btn: BTN,
    on_btn: ON_BTN,
};

/// Redesign B, light: white editor, neutral grey, deep green accent as in dark; `hover` as in dark.
pub static LIGHT: Theme = Theme {
    text: Color32::from_rgb(0x1C, 0x1D, 0x1F),
    weak: Color32::from_rgb(0x58, 0x5C, 0x60),
    gutter: Color32::from_rgb(0x62, 0x66, 0x6A),
    current_line: Color32::from_rgb(0xF3, 0xF4, 0xF5),
    accent: Color32::from_rgb(0x0B, 0x73, 0x48),
    editor_bg: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    panel_bg: Color32::from_rgb(0xF5, 0xF5, 0xF6),
    border: Color32::from_rgb(0xD6, 0xD8, 0xDA),
    control: Color32::from_rgb(0x7C, 0x81, 0x86),
    selection: Color32::from_rgb(0xD6, 0xE6, 0xF5),
    hover: Color32::from_rgb(0xEB, 0xEC, 0xED),
    raised: Color32::from_rgb(0xE2, 0xE4, 0xE6),
    link: Color32::from_rgb(0x17, 0x54, 0x7F),
    ok: Color32::from_rgb(0x0B, 0x73, 0x48),
    warn: Color32::from_rgb(0x95, 0x50, 0x00),
    error: Color32::from_rgb(0xB4, 0x23, 0x1C),
    info: Color32::from_rgb(0x17, 0x54, 0x7F),
    added: Color32::from_rgb(0xDF, 0xF3, 0xE4),
    removed: Color32::from_rgb(0xFB, 0xE4, 0xE1),
    code: Color32::from_rgb(0x1D, 0x1F, 0x21),
    keyword: Color32::from_rgb(0x6B, 0x3F, 0xA0),
    string: Color32::from_rgb(0x8F, 0x47, 0x00),
    number: Color32::from_rgb(0x8F, 0x47, 0x00),
    comment: Color32::from_rgb(0x62, 0x66, 0x6A),
    annotation: Color32::from_rgb(0x6B, 0x60, 0x00),
    call: Color32::from_rgb(0x17, 0x54, 0x7F),
    type_: Color32::from_rgb(0x1D, 0x1F, 0x21),
    rail: RAIL,
    rail_text: RAIL_TEXT,
    rail_weak: RAIL_WEAK,
    rail_hover: RAIL_HOVER,
    btn: BTN,
    on_btn: ON_BTN,
};

static LIGHT_ON: AtomicBool = AtomicBool::new(false);
static FONT_BITS: AtomicU32 = AtomicU32::new(0x4150_0000); // 13.0

/// The palette in use (Settings → Theme).
pub fn t() -> &'static Theme {
    if LIGHT_ON.load(Ordering::Relaxed) {
        &LIGHT
    } else {
        &DARK
    }
}

pub fn set_light(light: bool) {
    LIGHT_ON.store(light, Ordering::Relaxed);
}

/// Editor font size (Settings → Font size).
pub fn font_size() -> f32 {
    f32::from_bits(FONT_BITS.load(Ordering::Relaxed))
}

pub fn set_font_size(size: f32) {
    FONT_BITS.store(size.clamp(9.0, 28.0).to_bits(), Ordering::Relaxed);
}

const DEJAVU_SANS: &str = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf";
const DEJAVU_MONO: &str = "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf";

/// SF Pro and SF Mono from macOS (DejaVu on Linux), with Phosphor icons behind both. Missing files keep egui's fonts.
pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let mut add = |name: &str, family: FontFamily, data: Option<Vec<u8>>, first: bool| {
        let Some(bytes) = data else { return };
        fonts
            .font_data
            .insert(name.into(), Arc::new(FontData::from_owned(bytes)));
        let list = fonts.families.entry(family).or_default();
        if first {
            list.insert(0, name.into())
        } else {
            list.push(name.into())
        }
    };
    // Linux is only the test server: egui's own fonts lack ▾ and other symbols the UI tests draw
    let (sans, mono) = if cfg!(target_os = "linux") {
        (DEJAVU_SANS, DEJAVU_MONO)
    } else {
        ("/System/Library/Fonts/SFNS.ttf", "/System/Library/Fonts/SFNSMono.ttf")
    };
    let read = |p: &str| std::fs::read(p).ok();
    add("sf-pro", FontFamily::Proportional, read(sans), true);
    add("sf-mono", FontFamily::Monospace, read(mono), true);
    let icons = include_bytes!("../assets/Phosphor.ttf").to_vec();
    add(
        "phosphor",
        FontFamily::Proportional,
        Some(icons.clone()),
        false,
    );
    add("phosphor-mono", FontFamily::Monospace, Some(icons), false);
    ctx.set_fonts(fonts);
}

/// Visuals for the palette.
pub fn visuals() -> Visuals {
    visuals_for(self::t())
}

fn visuals_for(t: &Theme) -> Visuals {
    let mut v = if std::ptr::eq(t, &LIGHT) {
        Visuals::light()
    } else {
        Visuals::dark()
    };
    v.panel_fill = t.panel_bg;
    v.window_fill = t.panel_bg;
    v.extreme_bg_color = t.editor_bg;
    v.faint_bg_color = Color32::from_rgba_unmultiplied(255, 255, 255, 6);
    v.code_bg_color = t.editor_bg;
    v.window_stroke = Stroke::new(1.0, t.raised);
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(8);
    v.selection.bg_fill = t.selection;
    v.selection.stroke = Stroke::new(1.0, t.text);
    v.hyperlink_color = t.link;
    v.override_text_color = None;
    v.weak_text_color = Some(t.weak); // `.weak()` labels too, not egui's faded text colour
    let w = &mut v.widgets;
    // egui draws bold ("strong") text in the active colour, so the light theme needs dark text there
    let light = std::ptr::eq(t, &LIGHT);
    let strong = if light { t.text } else { Color32::WHITE };
    for (state, fill, text) in [
        (&mut w.noninteractive, t.panel_bg, t.text),
        (&mut w.inactive, t.raised, t.text),
        (&mut w.hovered, t.hover, strong),
        (&mut w.active, t.selection, strong), // not the accent: strong labels use this text colour
        (&mut w.open, t.hover, t.text),
    ] {
        state.corner_radius = CornerRadius::same(6);
        state.fg_stroke = Stroke::new(1.0, text);
        state.weak_bg_fill = fill;
        state.bg_fill = fill;
    }
    w.noninteractive.bg_stroke = Stroke::new(1.0, t.border);
    w.noninteractive.fg_stroke = Stroke::new(1.0, t.weak);
    w.inactive.weak_bg_fill = Color32::TRANSPARENT; // flat buttons until hovered, like a toolbar
    w.inactive.bg_stroke = Stroke::new(1.0, t.control); // seen at rest; hover shows the fill instead
    w.hovered.bg_stroke = Stroke::NONE;
    w.active.bg_stroke = Stroke::NONE;
    v
}

pub fn style(ctx: &egui::Context) {
    ctx.global_style_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 4.0);
        s.spacing.button_padding = egui::vec2(8.0, 4.0);
        s.animation_time = 0.15; // folders, popups and panels glide instead of jumping
        // jumps (go to declaration, search hits) glide 0.2-0.35 s, longer for longer distances
        s.scroll_animation =
            egui::style::ScrollAnimation::new(2400.0, egui::Rangef::new(0.2, 0.35));
        s.spacing.window_margin = Margin::same(12);
        s.spacing.menu_margin = Margin::same(6);
        s.spacing.interact_size.y = 22.0;
        s.text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(13.0));
        s.text_styles
            .insert(egui::TextStyle::Button, egui::FontId::proportional(13.0));
        s.text_styles
            .insert(egui::TextStyle::Small, egui::FontId::proportional(11.0));
        s.text_styles
            .insert(egui::TextStyle::Heading, egui::FontId::proportional(13.0));
        s.text_styles
            .insert(egui::TextStyle::Monospace, egui::FontId::monospace(13.0));
    });
}

/// Draws `add` in exactly the space left in `ui`. egui sizes a panel to its contents and keeps that
/// size, so a short tab shrank the panel and a wide one grew it; now only its drag handle does.
pub fn pinned<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let rect = ui.available_rect_before_wrap();
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("pinned")
            .max_rect(rect)
            .layout(*ui.layout()),
    );
    child.shrink_clip_rect(rect);
    let r = add(&mut child);
    ui.advance_cursor_after_rect(rect);
    r
}

/// An empty tab's message (and its buttons) in the middle of the space left; it scrolls when the
/// panel is lower than the content. Centred by the content's height of the last frame.
pub fn centred<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let h = ui.available_height();
    let id = ui.scope_id().with("centred");
    let last: f32 = ui.ctx().data(|d| d.get_temp(id)).unwrap_or(0.0);
    egui::ScrollArea::vertical()
        .id_salt(id)
        .min_scrolled_height(0.0)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if h.is_finite() {
                ui.add_space(((h - last) / 2.0).max(0.0));
            }
            let r = ui.vertical_centered(add);
            let now = r.response.rect.height();
            if (now - last).abs() > 0.5 {
                ui.ctx().data_mut(|d| d.insert_temp(id, now));
                ui.ctx().request_repaint(); // once, when the content's height changes
            }
            r.inner
        })
        .inner
}

/// Tool window title, like "Project": the icon dimmed, the name in normal case.
pub fn section(ui: &mut egui::Ui, icon: &str, title: &str) {
    ui.add_space(4.0);
    let mut job = egui::text::LayoutJob::default();
    let font = |color| egui::TextFormat {
        font_id: egui::FontId::proportional(12.0),
        color,
        ..Default::default()
    };
    job.append(icon, 0.0, font(t().weak));
    job.append(&format!("  {title}"), 0.0, font(t().text));
    ui.label(job);
    ui.add_space(2.0);
}

/// `id` glides to `target` in `secs` with a cubic ease-out, from wherever it is now.
/// Asks for the next frame only while it moves, so an idle window draws nothing.
pub fn ease(ctx: &egui::Context, id: egui::Id, target: f32, secs: f32) -> f32 {
    #[derive(Clone, Copy)]
    struct Glide {
        from: f32,
        to: f32,
        start: f64,
    }
    let at = |g: Glide, now: f64| {
        let p = (((now - g.start) as f32) / secs).clamp(0.0, 1.0);
        g.from + (g.to - g.from) * (1.0 - (1.0 - p).powi(3))
    };
    let now = ctx.input(|i| i.time);
    let g = ctx.data_mut(|d| {
        let g = d.get_temp_mut_or_insert_with(id, || Glide {
            from: target,
            to: target,
            start: now,
        });
        if g.to != target {
            *g = Glide {
                from: at(*g, now),
                to: target,
                start: now,
            };
        }
        *g
    });
    let v = at(g, now);
    if v != g.to {
        ctx.request_repaint();
    }
    v
}

/// Paints `text` in a click area with a fading hover fill; the shared base of the widgets below.
fn flat(
    ui: &mut egui::Ui,
    text: egui::WidgetText,
    enabled: bool,
    selected: Option<bool>,
) -> (egui::Response, f32, egui::Rect) {
    let pad = ui.spacing().button_padding;
    let galley = text.into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Button,
    );
    let size = egui::vec2(
        galley.size().x + 2.0 * pad.x,
        (galley.size().y + 2.0 * pad.y).max(ui.spacing().interact_size.y),
    );
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, r) = ui.allocate_exact_size(size, sense);
    let label = galley.text().to_owned();
    r.widget_info(|| match selected {
        Some(s) => egui::WidgetInfo::selected(egui::Role::Tab, enabled, s, &label),
        None => egui::WidgetInfo::labeled(egui::Role::Button, enabled, &label),
    });
    let hover = ease(ui.ctx(), r.id.with("hover"), r.hovered() as u8 as f32, 0.12);
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        if hover > 0.0 && selected != Some(true) {
            p.rect_filled(rect, CornerRadius::same(6), t().hover.gamma_multiply(hover));
        }
        let weak = !enabled || selected == Some(false);
        let color = if weak {
            t().weak
                .lerp_to_gamma(t().text, if enabled { hover } else { 0.0 })
        } else {
            t().text
        };
        let pos = rect.center() - galley.size() / 2.0;
        p.galley(pos, galley, color);
    }
    (r, hover, rect)
}

/// A flat toolbar button whose hover fill fades in and out.
/// Width of `text` on one line in `font`.
pub fn text_width(ui: &egui::Ui, text: &str, font: &egui::FontId) -> f32 {
    ui.fonts_mut(|f| f.layout_no_wrap(text.to_string(), font.clone(), egui::Color32::WHITE).size().x)
}

/// `text` cut to fit `max` points on one line, ending in "…" when cut (never broken mid-word onto a
/// second line). Callers show the full text on hover.
pub fn elide(ui: &egui::Ui, text: &str, font: &egui::FontId, max: f32) -> String {
    if text_width(ui, text, font) <= max {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let s: String = chars[..mid].iter().chain(std::iter::once(&'…')).collect();
        if text_width(ui, &s, font) <= max {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    chars[..lo].iter().chain(std::iter::once(&'…')).collect()
}

/// macOS "Reduce motion" (Accessibility → Display): read once in the background (a `defaults`
/// call takes a few ms, never on a frame); false until known.
pub fn reduce_motion() -> bool {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};
    static ON: AtomicBool = AtomicBool::new(false);
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        std::thread::spawn(|| {
            let on = std::process::Command::new("defaults")
                .args(["read", "com.apple.universalaccess", "reduceMotion"])
                .output()
                .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "1");
            ON.store(on, Ordering::Relaxed);
        });
    });
    ON.load(Ordering::Relaxed)
}

pub fn button(
    ui: &mut egui::Ui,
    enabled: bool,
    text: impl Into<egui::WidgetText>,
) -> egui::Response {
    flat(ui, text.into(), enabled, None).0
}

/// A row of tabs whose selected pill slides to the clicked tab.
pub struct Tabs {
    id: egui::Id,
    slot: egui::layers::ShapeIdx,
    target: Option<egui::Rect>,
}

impl Tabs {
    pub fn new(ui: &egui::Ui, name: &str) -> Tabs {
        Tabs {
            id: egui::Id::unique(("tabs", name)),
            slot: ui.painter().add(egui::Shape::Noop),
            target: None,
        }
    }

    pub fn tab(
        &mut self,
        ui: &mut egui::Ui,
        selected: bool,
        text: impl Into<egui::WidgetText>,
    ) -> egui::Response {
        let (r, _, rect) = flat(ui, text.into(), true, Some(selected));
        if selected {
            self.target = Some(rect);
        }
        r
    }

    /// Paints the pill under the tabs (its slot was taken before them, so text stays on top).
    pub fn finish(self, ui: &egui::Ui) {
        let Some(to) = self.target else { return };
        let ctx = ui.ctx();
        let x = ease(ctx, self.id.with("x"), to.left(), 0.18);
        let w = ease(ctx, self.id.with("w"), to.width(), 0.18);
        let pill = egui::Rect::from_min_size(egui::pos2(x, to.top()), egui::vec2(w, to.height()));
        ui.painter().set(
            self.slot,
            egui::epaint::RectShape::filled(pill, CornerRadius::same(6), t().raised),
        );
    }
}

/// One clickable row of a problem list: icon, message (`code` in backticks shows as code) and a dim
/// detail. The hover fill fades; the whole row is the target.
pub fn problem_row(
    ui: &mut egui::Ui,
    icon: &str,
    tint: Color32,
    msg: &str,
    detail: &str,
) -> egui::Response {
    let fmt = |font_id, color| egui::TextFormat {
        font_id,
        color,
        valign: egui::Align::Center,
        ..Default::default()
    };
    let body = egui::FontId::proportional(13.0);
    let mut job = egui::text::LayoutJob::default();
    job.append(icon, 0.0, fmt(body.clone(), tint));
    job.append("  ", 0.0, fmt(body.clone(), t().text));
    for (i, part) in msg.split('`').enumerate() {
        if i % 2 == 1 {
            let mut code = fmt(egui::FontId::monospace(12.0), t().code);
            code.background = t().raised.gamma_multiply(0.6);
            job.append(part, 0.0, code);
        } else {
            job.append(part, 0.0, fmt(body.clone(), t().text));
        }
    }
    if !detail.is_empty() {
        job.append(
            &format!("   {detail}"),
            0.0,
            fmt(egui::FontId::proportional(11.0), t().weak),
        );
    }
    job.wrap.max_width = ui.available_width() - 16.0;
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    let h = galley.size().y + 6.0;
    let (rect, r) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), h), egui::Sense::click());
    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Link, true, msg));
    let hover = ease(ui.ctx(), r.id.with("hover"), r.hovered() as u8 as f32, 0.12);
    if ui.is_rect_visible(rect) {
        if hover > 0.0 {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(4), t().hover.gamma_multiply(hover));
        }
        ui.painter()
            .galley(rect.left_top() + egui::vec2(8.0, 3.0), galley, t().text);
    }
    if r.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    r
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn the_linux_test_fonts_are_installed() {
        for p in [super::DEJAVU_SANS, super::DEJAVU_MONO] {
            assert!(std::path::Path::new(p).exists(), "{p} is missing: install fonts-dejavu-core, or the UI tests lack glyphs");
        }
    }

    #[test]
    fn ease_glides_to_a_new_target_with_ease_out_and_then_rests() {
        let ctx = egui::Context::default();
        let id = egui::Id::unique("glide");
        let at = |time: f64, target: f32| {
            let mut v = f32::NAN;
            let input = egui::RawInput {
                time: Some(time),
                ..Default::default()
            };
            ctx.run_ui(input, |ui| v = super::ease(ui.ctx(), id, target, 0.2))
                .textures_delta
                .clear(); // no renderer here to take the font texture
            v
        };
        assert_eq!(at(0.0, 0.0), 0.0);
        assert_eq!(
            at(0.1, 10.0),
            0.0,
            "a new target starts from where the value is"
        );
        assert!(
            (at(0.2, 10.0) - 8.75).abs() < 1e-3,
            "half the time, 87.5% of the way"
        );
        assert_eq!(at(0.3, 10.0), 10.0);
        assert_eq!(at(5.0, 10.0), 10.0);
        at(5.0, 20.0);
        assert!((at(5.1, 20.0) - 18.75).abs() < 1e-3);
        assert!(
            (at(5.1, 0.0) - 18.75).abs() < 1e-3,
            "a target changed mid-glide turns back from the current value, no jump"
        );
    }
}

#[cfg(test)]
mod readable_tests {
    use super::*;

    /// WCAG contrast ratio of two opaque colours.
    fn contrast(a: Color32, b: Color32) -> f32 {
        let lum = |c: Color32| {
            let f = |v: u8| {
                let v = f32::from(v) / 255.0;
                if v <= 0.040_45 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
            };
            0.2126 * f(c.r()) + 0.7152 * f(c.g()) + 0.0722 * f(c.b())
        };
        let (x, y) = (lum(a) + 0.05, lum(b) + 0.05);
        x.max(y) / x.min(y)
    }

    #[test]
    fn control_edges_and_weak_text_are_readable_in_both_themes() {
        assert!((contrast(Color32::WHITE, Color32::BLACK) - 21.0).abs() < 0.1);
        for (name, t) in [("dark", &DARK), ("light", &LIGHT)] {
            for (bg_name, bg) in [("panel", t.panel_bg), ("editor", t.editor_bg)] {
                let c = contrast(t.control, bg);
                assert!(c >= 3.0, "{name}: control edge on {bg_name} {c:.2}");
                let w = contrast(t.weak, bg);
                assert!(w >= 4.5, "{name}: weak text on {bg_name} {w:.2}");
            }
        }
    }

    /// Every pair the app draws, in both themes: 4.5:1 for text, 3:1 for control edges.
    #[test]
    fn text_signals_and_code_are_readable_on_every_ground_they_are_drawn_on() {
        for (name, t) in [("dark", &DARK), ("light", &LIGHT)] {
            let mut bad = vec![];
            let mut check = |fg: (&str, Color32), grounds: &[(&str, Color32)], need: f32| {
                for (g, bg) in grounds {
                    let c = contrast(fg.1, *bg);
                    if c < need {
                        bad.push(format!("{} on {g} {c:.2}", fg.0));
                    }
                }
            };
            let ui = [("panel", t.panel_bg), ("editor", t.editor_bg), ("hover", t.hover), ("raised", t.raised)];
            check(("text", t.text), &ui, 4.5);
            check(("text", t.text), &[("selection", t.selection), ("current line", t.current_line)], 4.5);
            check(("weak", t.weak), &ui, 4.5);
            check(("gutter", t.gutter), &[("editor", t.editor_bg), ("current line", t.current_line)], 4.5);
            let code_grounds = [
                ("editor", t.editor_bg),
                ("current line", t.current_line),
                ("added", t.added),
                ("removed", t.removed),
                ("selection", t.selection),
            ];
            for fg in [
                ("code", t.code),
                ("keyword", t.keyword),
                ("string", t.string),
                ("number", t.number),
                ("comment", t.comment),
                ("annotation", t.annotation),
                ("call", t.call),
                ("type", t.type_),
            ] {
                check(fg, &code_grounds, 4.5);
            }
            for fg in [("ok", t.ok), ("warn", t.warn), ("error", t.error), ("info", t.info), ("link", t.link)] {
                check(fg, &ui, 4.5);
            }
            // a line's problem message also sits on the current line and on a selection
            for fg in [("warn", t.warn), ("error", t.error), ("info", t.info)] {
                check(fg, &[("current line", t.current_line), ("selection", t.selection)], 4.5);
            }
            // the rail; its active room is drawn on the editor ground with `text` and `weak` (above)
            for fg in [("rail text", t.rail_text), ("rail weak", t.rail_weak)] {
                check(fg, &[("rail", t.rail), ("rail hover", t.rail_hover)], 4.5);
            }
            check(("on button", t.on_btn), &[("button", t.btn)], 4.5);
            check(("control edge", t.control), &[("panel", t.panel_bg), ("editor", t.editor_bg)], 3.0);
            assert!(bad.is_empty(), "{name}: {bad:?}");
        }
    }

    /// Owner 25 Dec, "it is too green": grounds, lines and grey texts are neutral grey (channels at
    /// most 8 apart); the cool greys of edges and comments have no green tint. Green is for Run,
    /// App, the active tab, `ok` and added lines.
    #[test]
    fn surfaces_and_grey_texts_are_neutral() {
        let spread = |c: Color32| c.r().max(c.g()).max(c.b()) - c.r().min(c.g()).min(c.b());
        for (name, t) in [("dark", &DARK), ("light", &LIGHT)] {
            for (what, c) in [
                ("editor", t.editor_bg),
                ("panel", t.panel_bg),
                ("current line", t.current_line),
                ("hover", t.hover),
                ("raised", t.raised),
                ("border", t.border),
                ("text", t.text),
                ("weak", t.weak),
                ("code", t.code),
                ("type", t.type_),
                ("rail", t.rail),
                ("rail hover", t.rail_hover),
                ("rail text", t.rail_text),
                ("rail weak", t.rail_weak),
            ] {
                assert!(spread(c) <= 8, "{name}: {what} {c:?} is tinted");
            }
            for (what, c) in [("gutter", t.gutter), ("comment", t.comment), ("control", t.control)] {
                assert!(c.g() <= c.r().max(c.b()), "{name}: {what} {c:?} is green");
            }
        }
    }

    /// egui's own widget colours come from `visuals()`: the text on each widget state's fill.
    #[test]
    fn widget_text_is_readable_on_each_widget_fill() {
        for (light, t) in [(false, &DARK), (true, &LIGHT)] {
            let v = visuals_for(t);
            let w = &v.widgets;
            for (state, s) in [("inactive", &w.inactive), ("hovered", &w.hovered), ("active", &w.active), ("open", &w.open)] {
                let c = contrast(s.fg_stroke.color, s.bg_fill);
                assert!(c >= 4.5, "light {light}: {state} text {c:.2}");
            }
            assert!(contrast(v.hyperlink_color, v.panel_fill) >= 4.5, "light {light}: link");
        }
    }

    #[test]
    fn ui_text_is_11_12_or_13_pt() {
        let ctx = egui::Context::default();
        style(&ctx);
        for (s, f) in ctx.global_style().text_styles.iter() {
            assert!([11.0, 12.0, 13.0].contains(&f.size), "{s:?} is {} pt", f.size);
        }
    }
}
