//! Smart typing in the editor (Enter indent, bracket pairs) and ⌘/Ctrl-hover quick info with usages.

use super::{App, FoundLine, found_line, word_bounds};
use crate::edit;
use egui::{Event, Key, Modifiers, RichText, Ui};
use std::path::PathBuf;
use std::sync::mpsc::channel;

impl App {
    /// Handles keys the plain text editor does not know, before it sees them:
    /// Enter keeps the indent, brackets and quotes close themselves, Backspace removes an empty pair.
    pub(super) fn editor_keys(&mut self, ui: &mut Ui) {
        let busy = self.checkout_busy();
        let Some(t) = self.tabs.get_mut(self.active) else {
            return;
        };
        if t.readonly || busy {
            return;
        }
        let id = egui::Id::unique(("editor", &t.path));
        // the completion keys belong to a list that shows something; an empty one (kotlin-lsp
        // not answered) keeps smart Enter, pairs and Backspace
        let listing = self.completion.as_ref().is_some_and(|c| !c.items.is_empty());
        if t.readonly || !ui.memory(|m| m.has_focus(id)) || listing {
            return;
        }
        if self.template_key(ui) {
            return;
        }
        let Some(t) = self.tabs.get_mut(self.active) else {
            return;
        };
        let sel = if t.selection.start != t.selection.end {
            t.selection.clone()
        } else {
            t.cursor..t.cursor
        };
        let mut result = None;
        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
            result = Some(edit::newline(&t.text, sel.clone()));
        } else {
            // only a lone typed character: with several in one frame their order must stay the editor's
            let typed = ui.input(|i| {
                let mut texts = i.events.iter().filter_map(|e| {
                    if let Event::Text(s) = e {
                        Some(s.as_str())
                    } else {
                        None
                    }
                });
                match (texts.next(), texts.next()) {
                    (Some(s), None) if s.chars().count() == 1 => s.chars().next(),
                    _ => None,
                }
            });
            if let Some(ch) = typed
                && let Some(r) = edit::type_char(&t.text, sel.clone(), ch)
            {
                ui.input_mut(|i| i.events.retain(|e| !matches!(e, Event::Text(_))));
                result = Some(r);
            } else if sel.start == sel.end
                && ui.input(|i| i.key_pressed(Key::Backspace) && i.modifiers.is_none())
                && let Some(r) = edit::backspace_pair(&t.text, sel.start)
            {
                ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Backspace));
                result = Some(r);
            }
        }
        if let Some((text, cursor)) = result {
            t.text = text;
            t.caret = Some(cursor);
            t.cursor = cursor;
            t.selection = cursor..cursor;
            t.mark_edited();
            self.nav += 1; // the user's edit
        }
    }

    /// Collects finished usage counts for ⌘-hover.
    pub(super) fn poll_usages(&mut self) {
        let index_gen = self.index.read().generation;
        let mut done = Vec::new();
        let mut gone = Vec::new();
        self.usages_rx.retain(|(key, g, rx)| match rx.try_recv() {
            Ok(v) => {
                done.push(v);
                false
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => true,
            // cancelled (a newer hover) or failed: never answered
            Err(_) => {
                gone.push((key.clone(), *g));
                false
            }
        });
        for (word, g, found) in done {
            self.usages.insert(word, (g, Some(found)));
        }
        // a count that will never come is asked again next time, not left "counting"
        for (key, g) in gone {
            if self
                .usages
                .get(&key)
                .is_some_and(|e| e.0 == g && e.1.is_none())
            {
                self.usages.remove(&key);
            }
        }
        // keep the cache small: only answers for the current index
        self.usages.retain(|_, (g, _)| *g == index_gen);
        if self.usages.len() > 64 {
            self.usages.clear();
        }
    }

    /// Usages of `word` for the hover card; starts counting in the background the first time.
    pub(super) fn usages_of(&mut self, word: &str, at: usize) -> Option<&Vec<FoundLine>> {
        let index_gen = self.index.read().generation;
        let target = self.hover_target(at);
        // one count per declaration: two `insert`s in different classes are counted apart
        let key = match &target {
            Some((p, o)) => format!("{word}\u{0}{}:{o}", p.display()),
            None => word.to_string(),
        };
        // an answer from before the last edit or disk change is stale
        if self.usages.get(&key).is_none_or(|(g, _)| *g != index_gen) {
            self.usages.insert(key.clone(), (index_gen, None));
            let root = self
                .project
                .as_ref()
                .map(|p| p.root.clone())
                .unwrap_or_default();
            // open tabs count as they are now, saved or not
            let open = self.open_texts(true);
            let (tx, rx) = channel();
            let (w, k) = (word.to_string(), key.clone());
            match target {
                Some(t) => self.xref.find_usages("hover", t, open, root, move |found| {
                    let _ = tx.send((k, index_gen, found));
                }),
                // not known (yet): every place that spells the name
                None => self.xref.submit("hover", move |s, stale| {
                    let mut found = Vec::new();
                    for f in s.code_files(&root).iter() {
                        if stale() {
                            return;
                        }
                        let Some(text) = open
                            .get(f)
                            .map(|t| t.to_string())
                            .or_else(|| std::fs::read_to_string(f).ok())
                        else {
                            continue;
                        };
                        for r in crate::refactor::occurrences_in(f, &text, &w) {
                            found.push(found_line(f, &text, r.start));
                        }
                    }
                    let _ = tx.send((k, index_gen, found));
                }),
            }
            self.usages_rx.push((key.clone(), index_gen, rx));
        }
        self.usages.get(&key).and_then(|(_, f)| f.as_ref())
    }

    /// The declaration the hovered name means, from the worker's pass over the file.
    fn hover_target(&mut self, at: usize) -> Option<crate::resolve::DeclRef> {
        self.ref_target(at)
    }

    /// The card shown while ⌘ (or Ctrl) is held over a name: where it is declared and its usages.
    pub(super) fn hover_card(&mut self, ui: &mut Ui, word: &str, at: usize) {
        let path = self
            .tabs
            .get(self.active)
            .map(|t| t.path.clone())
            .unwrap_or_default();
        let mut defs = self.index.read().definitions(word, &path);
        // the one declaration this place means, when that is known
        if let Some((tp, to)) = self.hover_target(at) {
            defs.retain(|d| d.path == tp && d.offset == to);
            if defs.is_empty()
                && let Some(h) = self.decl_hit(&(tp, to))
            {
                defs.push(h);
            }
        }
        let root = self
            .project
            .as_ref()
            .map(|p| p.root.clone())
            .unwrap_or_default();
        for d in defs.iter().take(3) {
            ui.label(RichText::new(&d.detail).monospace().strong());
            ui.label(
                RichText::new(
                    d.path
                        .strip_prefix(&root)
                        .unwrap_or(&d.path)
                        .display()
                        .to_string(),
                )
                .color(crate::theme::t().weak)
                .small(),
            );
        }
        if defs.is_empty() {
            ui.label(
                RichText::new(format!("`{word}` is not declared in this project"))
                    .color(crate::theme::t().weak),
            );
        }
        ui.separator();
        let decls: Vec<(PathBuf, usize)> =
            defs.iter().map(|d| (d.path.clone(), d.offset)).collect();
        match self.usages_of(word, at) {
            None => {
                ui.label(RichText::new("Counting usages…").color(crate::theme::t().weak));
            }
            Some(found) => {
                // the declaration is not a usage of itself
                let found: Vec<&FoundLine> = found
                    .iter()
                    .filter(|f| !decls.iter().any(|(p, o)| *p == f.path && *o == f.offset))
                    .collect();
                let mut files: Vec<&std::path::Path> =
                    found.iter().map(|f| f.path.as_path()).collect();
                files.dedup();
                ui.label(
                    RichText::new(format!("{} usages in {} files", found.len(), files.len()))
                        .strong(),
                );
                for f in found.iter().take(8) {
                    let name = f
                        .path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    ui.label(
                        RichText::new(format!("{name}:{}  {}", f.line, f.text))
                            .monospace()
                            .small(),
                    );
                }
                if found.len() > 8 {
                    ui.label(
                        RichText::new(format!("… {} more", found.len() - 8))
                            .color(crate::theme::t().weak)
                            .small(),
                    );
                }
            }
        }
        ui.label(
            RichText::new(
                "⌘-click: declaration (on the declaration: all usages)    right-click: more",
            )
            .color(crate::theme::t().weak)
            .small(),
        );
    }
}

/// The identifier under a byte offset follows a receiver's dot (`x.name`, `x?.name`, `x.\n name`,
/// `x./* c */name`, `x. // c\n name`), not on an import line and not a range (`1..name`).
pub(super) fn member_call(text: &str, at: usize) -> bool {
    word_at(text, at.min(text.len())).is_some_and(|(a, _)| {
        let line = &text[text[..a].rfind('\n').map_or(0, |i| i + 1)..a];
        let before = skip_back(&text[..a]);
        before.ends_with('.')
            && !before.ends_with("..")
            && !line
                .trim_start()
                .strip_prefix("import")
                .is_some_and(|r| !r.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
    })
}

/// `text` without what trails it: spaces, line breaks, `//` comments and (nested) `/* */` ones.
fn skip_back(mut text: &str) -> &str {
    loop {
        text = text.trim_end();
        let start = text.rfind('\n').map_or(0, |i| i + 1);
        if let Some(i) = line_comment(&text[start..]) {
            text = &text[..start + i];
            continue;
        }
        let Some(b) = text.strip_suffix("*/") else { return text };
        // back to the matching opener, counting nested comments
        let (bytes, mut depth, mut i) = (b.as_bytes(), 1, b.len());
        while depth > 0 && i >= 2 {
            match &bytes[i - 2..i] {
                b"*/" => (depth, i) = (depth + 1, i - 2),
                b"/*" => (depth, i) = (depth - 1, i - 2),
                _ => i -= 1,
            }
        }
        if depth > 0 {
            return text;
        }
        text = &b[..i];
    }
}

/// Where a `//` comment starts on one line, outside a string, a char literal and a `/* */` comment.
fn line_comment(line: &str) -> Option<usize> {
    let (mut quoted, mut block, mut chars) = (false, 0, line.char_indices().peekable());
    while let Some((i, c)) = chars.next() {
        let next = chars.peek().map(|&(_, n)| n);
        match c {
            '\\' if quoted => {
                chars.next();
            }
            '"' if block == 0 => quoted = !quoted,
            _ if quoted => {}
            // a char literal (`'"'`, `'\''`, `'\u0041'`); an apostrophe in prose (`doesn't`) is none
            '\'' if block == 0 => {
                let rest = &line[i + 1..];
                let len = match rest.strip_prefix('\\') {
                    Some(esc) => esc
                        .char_indices()
                        .skip(1)
                        .find(|&(_, c)| c == '\'')
                        .map(|(j, _)| j + 1),
                    None => {
                        let mut cs = rest.chars();
                        cs.next().filter(|_| cs.next() == Some('\'')).map(char::len_utf8)
                    }
                };
                if let Some(len) = len.filter(|&l| l <= 6) {
                    while chars.peek().is_some_and(|&(j, _)| j <= i + 1 + len) {
                        chars.next();
                    }
                }
            }
            '/' if next == Some('*') => {
                block += 1;
                chars.next();
            }
            '*' if block > 0 && next == Some('/') => {
                block -= 1;
                chars.next();
            }
            '/' if block == 0 && next == Some('/') => return Some(i),
            _ => {}
        }
    }
    None
}

#[test]
fn member_call_reads_the_text_before_the_name() {
    let at = |t: &str| member_call(t, t.find("step").unwrap() + 1);
    for t in ["x.step()", "x?.step()", "x.\n    step()", "x\n    .step()", "x./* c */step()", "x. /* a */ /* b */ step()",
        "x. // c\n    step()", "x./* o /* i */ o */step()", "\"a//b\".step()", "x. // a\n // b\n step()",
        "x. /* see https://example.com */ step()", "f('\"'). // c\n step()",
        "/* a\n doesn't */ x. // advance\n step()", "f('\\''). // c\n step()"] {
        assert!(at(t), "{t:?}");
    }
    for t in ["step()", "val y = step()", "1..step()", "import a.step", "import\ta.step", "x /* a.b */step()",
        "// Done.\nstep()", "import/* c */a.step", "f(\"x.\") // y.\nstep()"] {
        assert!(!at(t), "{t:?}");
    }
}

/// The identifier under a byte offset, if any.
pub(super) fn word_at(text: &str, at: usize) -> Option<(usize, usize)> {
    let (a, b) = word_bounds(text, at);
    (a < b && !text[a..b].starts_with(|c: char| c.is_ascii_digit())).then_some((a, b))
}
