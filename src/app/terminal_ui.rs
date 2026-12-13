//! The bottom panel's Terminal tab: draws the shell's screen and passes the keys on.

use super::{App, Bottom};
use crate::terminal::{Terminal, shell};
use crate::theme::{self, t};
use eframe::egui::{
    self, Color32, Event, EventFilter, FontId, Key, Modifiers, Pos2, Rect, Sense, Stroke, Ui, Vec2,
};

/// A cell of the screen: row, column.
type Cell = (u16, u16);

#[derive(Default)]
pub(super) struct TerminalView {
    shell: Option<Terminal>,
    /// Why no shell runs: it did not start.
    failed: Option<String>,
    /// Rows and columns that fit, last frame: a panel that still slides open or is dragged does not
    /// resize the shell on every frame.
    fits: Cell,
    /// Where a drag began and where it is now.
    selection: Option<(Cell, Cell)>,
    /// A click on the tab brings the keyboard here: set until the screen is drawn, as egui takes the focus
    /// from everything the click did not hit.
    pub(super) take_focus: bool,
    /// Wheel movement not yet a full line.
    wheel: f32,
}

#[cfg(test)]
impl TerminalView {
    pub(super) fn text(&self) -> String {
        self.shell.as_ref().map(|s| s.screen().contents()).unwrap_or_default()
    }
    pub(super) fn selected(&self) -> String {
        match (&self.shell, self.selection) {
            (Some(s), Some(sel)) => selected_text(s.screen(), sel),
            _ => String::new(),
        }
    }
    pub(super) fn pid(&self) -> Option<u32> {
        self.shell.as_ref().map(|s| s.pid())
    }
    pub(super) fn over(&self) -> bool {
        self.shell.as_ref().is_some_and(|s| s.is_over())
    }
}

fn widget_id() -> egui::Id {
    egui::Id::unique("terminal")
}

impl App {
    /// The shell ends with its project (and the window).
    pub(super) fn close_terminal(&mut self) {
        self.terminal = Default::default();
    }

    /// Output is read while the tab or the window is hidden too: a build started there goes on.
    pub(super) fn poll_terminal(&mut self, ctx: &egui::Context) {
        let view = &mut self.terminal;
        let Some(shell) = &mut view.shell else { return };
        let selected = view.selection.map(|s| selected_text(shell.screen(), s));
        // a selection goes once other text stands there
        if shell.poll(ctx) && selected != view.selection.map(|s| selected_text(shell.screen(), s)) {
            view.selection = None;
        }
    }

    /// With the keyboard in the terminal every key is the shell's (Ctrl+R searches its history, Tab
    /// completes) except ⌘ ones. `None`: the keyboard is elsewhere. `Some(true)`: keys were taken.
    pub(super) fn terminal_keys(&mut self, ctx: &egui::Context) -> Option<bool> {
        if self.bottom != Bottom::Terminal || !ctx.memory(|m| m.has_focus(widget_id())) {
            return None;
        }
        let view = &mut self.terminal;
        let Some(shell) = view.shell.as_mut() else {
            return Some(false); // it did not start: the file behind it is still not edited
        };
        let app_cursor = shell.screen().application_cursor();
        let (mut taken, mut copy) = (false, false);
        let mut typed = Vec::new();
        ctx.input_mut(|i| {
            let ctrl = i.modifiers.ctrl;
            i.events.retain(|e| {
                match e {
                    Event::Text(s) | Event::Ime(egui::ImeEvent::Commit(s)) => typed.extend(s.bytes()),
                    Event::Key { modifiers, .. } if modifiers.command && !modifiers.ctrl => return true,
                    Event::Key { key, pressed, modifiers, .. } => {
                        if !pressed {
                            return false; // ⌘C: the C goes up after the ⌘, the selection stays
                        }
                        typed.extend(key_bytes(*key, *modifiers, app_cursor));
                    }
                    // where Ctrl is the command key, Ctrl+C and Ctrl+X arrive as these
                    Event::Copy if ctrl => typed.push(0x03),
                    Event::Cut if ctrl => typed.push(0x18),
                    Event::Copy => copy = true,
                    Event::Cut => {}
                    Event::Paste(s) => {
                        shell.send(std::mem::take(&mut typed));
                        shell.paste(s);
                    }
                    _ => return true,
                }
                taken = true;
                false
            });
        });
        if copy {
            if let Some(s) = view.selection {
                ctx.copy_text(selected_text(shell.screen(), s));
            }
        } else if taken {
            view.selection = None;
            shell.scroll_to(0);
        }
        if !typed.is_empty() {
            shell.send(typed);
        }
        Some(taken)
    }

    pub(super) fn terminal_panel(&mut self, ui: &mut Ui) {
        let Some(root) = self.project.as_ref().map(|p| p.root.clone()) else {
            return;
        };
        let view = &mut self.terminal;
        let ended = view.shell.as_mut().and_then(|s| s.ended());
        let note = ended
            .map(|s| format!("The shell ended ({s})"))
            .or_else(|| view.failed.clone());
        if let Some(note) = note {
            let again = ui.horizontal(|ui| {
                ui.colored_label(t().weak, note);
                ui.small_button("Start again").clicked()
            });
            if again.inner {
                *view = Default::default();
                view.take_focus = true;
            }
        }
        let font = FontId::monospace(theme::font_size());
        let cell = ui.fonts_mut(|f| Vec2::new(f.glyph_width(&font, '0'), f.row_height(&font)));
        let (rect, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
        let fits = (
            (rect.height() / cell.y).clamp(1.0, 500.0) as u16,
            (rect.width() / cell.x).clamp(2.0, 1000.0) as u16,
        );
        let steady = fits == std::mem::replace(&mut view.fits, fits);
        if !steady {
            ui.ctx().request_repaint();
        }
        if view.shell.is_none() && view.failed.is_none() && steady {
            match Terminal::start(&shell(), &root, fits.0, fits.1, ui.ctx()) {
                Ok(s) => view.shell = Some(s),
                Err(e) => {
                    view.failed = Some(format!("{} did not start: {e}", shell().to_string_lossy()));
                }
            }
        }
        let r = ui.interact(rect, widget_id(), Sense::click_and_drag());
        if std::mem::take(&mut view.take_focus) {
            r.request_focus();
        }
        let Some(shell) = &mut view.shell else { return };
        if steady && shell.resize(fits.0, fits.1) {
            view.selection = None;
        }
        r.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Label, true, shell.screen().contents())
        });
        if r.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
            view.wheel += ui.input(|i| i.smooth_scroll_delta.y) / cell.y;
            let lines = view.wheel.trunc();
            view.wheel -= lines;
            if lines != 0.0 && shell.screen().alternate_screen() {
                // a full screen program (less) has no lines above: the wheel presses its arrow keys
                let key = if lines > 0.0 { Key::ArrowUp } else { Key::ArrowDown };
                let press = key_bytes(key, Modifiers::NONE, shell.screen().application_cursor());
                shell.send(press.repeat(lines.abs() as usize));
            } else if lines != 0.0 {
                let back = shell.screen().scrollback() as f32 + lines;
                shell.scroll_to(back.max(0.0) as usize);
                view.selection = None;
            }
        }
        if r.clicked() || r.drag_started() {
            r.request_focus();
            view.selection = None;
        }
        if r.has_focus() {
            // Tab, the arrows and Esc are the shell's while it runs: they do not move the focus.
            // Set either way, as egui keeps the last filter
            let runs = ended.is_none();
            let filter = EventFilter {
                tab: runs,
                horizontal_arrows: runs,
                vertical_arrows: runs,
                escape: runs,
            };
            ui.memory_mut(|m| m.set_focus_lock_filter(widget_id(), filter));
        }
        let (rows, cols) = shell.screen().size();
        let (rows, cols) = (rows.get(), cols.get());
        if r.dragged()
            && let (Some(from), Some(to)) =
                (ui.input(|i| i.pointer.press_origin()), r.interact_pointer_pos())
        {
            // the edge nearest to the pointer: half a cell selects it
            let at = |p: Pos2| {
                let v = (p - rect.min) / cell;
                (
                    v.y.clamp(0.0, f32::from(rows - 1)) as u16,
                    v.x.round().clamp(0.0, f32::from(cols)) as u16,
                )
            };
            view.selection = Some((at(from), at(to)));
        }
        paint(ui, shell.screen(), view.selection, rect, cell, &font, r.has_focus());
    }
}

/// The selection in reading order.
fn ordered((a, b): (Cell, Cell)) -> (Cell, Cell) {
    (a.min(b), a.max(b))
}

fn selected_text(screen: &vt100::Screen, selection: (Cell, Cell)) -> String {
    let (from, to) = ordered(selection);
    screen.contents_between(from.0, from.1, to.0, to.1)
}

fn paint(
    ui: &Ui,
    screen: &vt100::Screen,
    selection: Option<(Cell, Cell)>,
    rect: Rect,
    cell: Vec2,
    font: &FontId,
    focused: bool,
) {
    let p = ui.painter().with_clip_rect(rect);
    p.rect_filled(rect, 0.0, t().editor_bg);
    let at = |row: u16, col: u16| rect.min + Vec2::new(f32::from(col), f32::from(row)) * cell;
    let (rows, cols) = screen.size();
    let selection = selection.map(ordered);
    for row in 0..rows.get() {
        // neighbours that look the same are drawn at once; any other character than ASCII on its own,
        // at its own column, as its glyph may be wider or narrower
        let mut run = String::new();
        let mut start = 0;
        let mut look = (Color32::TRANSPARENT, Color32::TRANSPARENT, false);
        let draw = |run: &mut String, start: u16, end: u16, (fg, bg, line): (Color32, Color32, bool)| {
            let min = at(row, start);
            let max = at(row + 1, end);
            if bg != Color32::TRANSPARENT {
                p.rect_filled(Rect::from_min_max(min, max), 0.0, bg);
            }
            if line {
                p.hline(min.x..=max.x, max.y - 1.0, Stroke::new(1.0, fg));
            }
            if !run.trim_end().is_empty() {
                p.text(min, egui::Align2::LEFT_TOP, &*run, font.clone(), fg);
            }
            run.clear();
        };
        for col in 0..cols.get() {
            let Some(c) = screen.cell(row, col) else { break };
            if c.is_wide_continuation() {
                continue; // its character is drawn over both
            }
            let (mut fg, mut bg) = (color(c.fgcolor(), c.bold()), color(c.bgcolor(), false));
            if c.inverse() {
                (fg, bg) = (bg.or(Some(t().editor_bg)), fg.or(Some(t().text)));
            }
            let mut fg = fg.unwrap_or(t().text);
            if c.dim() {
                fg = fg.gamma_multiply(0.6);
            }
            if selection.is_some_and(|(a, b)| (row, col) >= a && (row, col) < b) {
                bg = Some(t().selection);
            }
            let next = (fg, bg.unwrap_or(Color32::TRANSPARENT), c.underline());
            let text = if c.has_contents() { c.contents() } else { " " };
            let own = !text.is_ascii() || c.is_wide();
            if next != look || own {
                draw(&mut run, start, col, look);
                (start, look) = (col, next);
            }
            run.push_str(text);
            if own {
                let end = col + 1 + u16::from(c.is_wide());
                draw(&mut run, start, end, look);
                start = end;
            }
        }
        draw(&mut run, start, cols.get(), look);
    }
    if screen.scrollback() == 0 && !screen.hide_cursor() {
        let (row, col) = screen.cursor_position();
        let cursor = Rect::from_min_size(at(row, col.min(cols.get() - 1)), cell);
        if focused {
            p.rect_filled(cursor, 0.0, t().text.gamma_multiply(0.5));
        } else {
            p.rect_stroke(cursor, 0.0, Stroke::new(1.0, t().weak), egui::StrokeKind::Inside);
        }
    }
}

/// `None` is the theme's own colour. Bold text in one of the 8 plain colours takes the bright one.
fn color(c: vt100::Color, bold: bool) -> Option<Color32> {
    const DARK: [u32; 16] = [
        0x000000, 0xF0524F, 0x5C962C, 0xA68A0D, 0x3993D4, 0xA771BF, 0x00A3A3, 0x808080, //
        0x595959, 0xFF4050, 0x4FC414, 0xE5BF00, 0x1FB0FF, 0xED7EED, 0x00E5E5, 0xFFFFFF,
    ];
    const LIGHT: [u32; 16] = [
        0x000000, 0xCD1515, 0x067D17, 0x8A6A00, 0x1750EB, 0x94558D, 0x007E8A, 0x6E6E6E, //
        0x595959, 0xE02020, 0x0B8A20, 0x9E7A00, 0x3574F0, 0xA94FA9, 0x008C99, 0x8C8C8C,
    ];
    let i = match c {
        vt100::Color::Default => return None,
        vt100::Color::Rgb(r, g, b) => return Some(Color32::from_rgb(r, g, b)),
        vt100::Color::Idx(i) => i,
    };
    Some(match i {
        0..16 => {
            let table = if std::ptr::eq(t(), &theme::LIGHT) { LIGHT } else { DARK };
            let [_, r, g, b] = table[usize::from(i | u8::from(bold) << 3)].to_be_bytes();
            Color32::from_rgb(r, g, b)
        }
        16..232 => {
            let level = |n: u8| if n == 0 { 0 } else { 55 + 40 * n };
            let i = i - 16;
            Color32::from_rgb(level(i / 36), level(i / 6 % 6), level(i % 6))
        }
        232.. => Color32::from_gray(8 + 10 * (i - 232)),
    })
}

/// What a key sends, as xterm does. Empty: the key types its own text, or nothing.
fn key_bytes(key: Key, m: Modifiers, app_cursor: bool) -> Vec<u8> {
    let held = 1 + u8::from(m.shift) + 2 * u8::from(m.alt) + 4 * u8::from(m.ctrl);
    let letter = |c: char| match (held, app_cursor) {
        (1, true) => format!("\x1bO{c}"),
        (1, false) => format!("\x1b[{c}"),
        _ => format!("\x1b[1;{held}{c}"),
    };
    let number = |n: u8| match held {
        1 => format!("\x1b[{n}~"),
        _ => format!("\x1b[{n};{held}~"),
    };
    let f1_to_4 = |c: char| match held {
        1 => format!("\x1bO{c}"),
        _ => format!("\x1b[1;{held}{c}"),
    };
    let alt = |s: &str| if m.alt { format!("\x1b{s}") } else { s.into() };
    match key {
        Key::Enter => alt("\r"),
        Key::Backspace => alt("\x7f"),
        Key::Escape => "\x1b".into(),
        Key::Tab if m.shift => "\x1b[Z".into(),
        Key::Tab => "\t".into(),
        // a word back and forward, as the macOS Terminal sends
        Key::ArrowLeft if m.alt && !m.ctrl && !m.shift => "\x1bb".into(),
        Key::ArrowRight if m.alt && !m.ctrl && !m.shift => "\x1bf".into(),
        Key::ArrowUp => letter('A'),
        Key::ArrowDown => letter('B'),
        Key::ArrowRight => letter('C'),
        Key::ArrowLeft => letter('D'),
        Key::Home => letter('H'),
        Key::End => letter('F'),
        Key::Insert => number(2),
        Key::Delete => number(3),
        Key::PageUp => number(5),
        Key::PageDown => number(6),
        Key::F1 => f1_to_4('P'),
        Key::F2 => f1_to_4('Q'),
        Key::F3 => f1_to_4('R'),
        Key::F4 => f1_to_4('S'),
        Key::F5 => number(15),
        Key::F6 => number(17),
        Key::F7 => number(18),
        Key::F8 => number(19),
        Key::F9 => number(20),
        Key::F10 => number(21),
        Key::F11 => number(23),
        Key::F12 => number(24),
        _ if !m.ctrl => String::new(),
        Key::Space => "\0".into(),
        Key::OpenBracket => "\x1b".into(),
        Key::Backslash => "\x1c".into(),
        Key::CloseBracket => "\x1d".into(),
        Key::Minus | Key::Slash => "\x1f".into(),
        _ => match key.name().as_bytes() {
            [c @ b'A'..=b'Z'] => char::from(c - b'A' + 1).into(),
            _ => String::new(),
        },
    }
    .into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_send_what_xterm_sends() {
        let sent = |k, m| String::from_utf8(key_bytes(k, m, false)).unwrap();
        let none = Modifiers::NONE;
        let (ctrl, alt, shift) = (Modifiers::CTRL, Modifiers::ALT, Modifiers::SHIFT);
        for (key, m, bytes) in [
            (Key::A, none, ""), // its text arrives on its own
            (Key::A, shift, ""),
            (Key::C, ctrl, "\x03"),
            (Key::Z, ctrl, "\x1a"),
            (Key::Num5, ctrl, ""),
            (Key::Space, ctrl, "\0"),
            (Key::OpenBracket, ctrl, "\x1b"),
            (Key::Enter, none, "\r"),
            (Key::Enter, alt, "\x1b\r"),
            (Key::Backspace, none, "\x7f"),
            (Key::Backspace, alt, "\x1b\x7f"),
            (Key::Tab, none, "\t"),
            (Key::Tab, shift, "\x1b[Z"),
            (Key::Escape, none, "\x1b"),
            (Key::ArrowUp, none, "\x1b[A"),
            (Key::ArrowLeft, alt, "\x1bb"),
            (Key::ArrowRight, ctrl, "\x1b[1;5C"),
            (Key::ArrowRight, ctrl | shift, "\x1b[1;6C"),
            (Key::Delete, none, "\x1b[3~"),
            (Key::PageUp, shift, "\x1b[5;2~"),
            (Key::F1, none, "\x1bOP"),
            (Key::F12, none, "\x1b[24~"),
        ] {
            assert_eq!(sent(key, m), bytes, "{key:?} {m:?}");
        }
        assert_eq!(key_bytes(Key::ArrowUp, none, true), b"\x1bOA"); // vim, less
        assert_eq!(key_bytes(Key::ArrowUp, ctrl, true), b"\x1b[1;5A");
    }

    #[test]
    fn colours_follow_the_256_colour_table() {
        let idx = |i, bold| color(vt100::Color::Idx(i), bold).unwrap();
        assert_eq!(color(vt100::Color::Default, true), None);
        assert_eq!(idx(1, true), idx(9, false));
        assert_eq!(idx(9, true), idx(9, false));
        assert_eq!(idx(16, false), Color32::BLACK);
        assert_eq!(idx(196, false), Color32::from_rgb(255, 0, 0));
        assert_eq!(idx(231, false), Color32::WHITE);
        assert_eq!(idx(255, false), Color32::from_gray(238));
    }
}
