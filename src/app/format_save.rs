//! Format on save: ⌘S writes the file as typed, then the project's ktlint formats that text off the window
//! thread. The answer is used only when nothing changed meanwhile, and saved again.

use super::App;
use std::path::PathBuf;

pub(super) enum Note {
    Status(String),
    Done {
        path: PathBuf,
        /// The text that was formatted.
        text: String,
        result: Result<Option<String>, String>,
    },
}

impl App {
    /// The active tab's save was queued by ⌘S: format it once it is on disk.
    pub(super) fn format_after_save(&mut self) {
        let t = &self.tabs[self.active];
        if self.settings.format_on_save && t.path.extension().is_some_and(|e| e == "kt") {
            self.format_next.push((t.path.clone(), t.text.clone()));
        }
    }

    /// A save of `path` ended: `text` is on disk when `written`.
    pub(super) fn format_saved(&mut self, path: &PathBuf, text: &str, written: bool) {
        let asked = self.format_next.len();
        self.format_next.retain(|(p, t)| p != path || t != text);
        if self.format_next.len() == asked {
            return;
        }
        let Some(root) = self.project.as_ref().map(|p| p.root.clone()) else {
            return;
        };
        if !written || !path.starts_with(&root) {
            return;
        }
        self.format_queue.retain(|(_, p, _)| p != path);
        self.format_queue
            .push_back((root, path.clone(), text.to_string()));
        self.format_one();
    }

    /// Starts the next queued format, one at a time: a slow jar download is not asked for twice.
    fn format_one(&mut self) {
        if self.formatting {
            return;
        }
        let Some((root, path, text)) = self.format_queue.pop_front() else {
            return;
        };
        self.formatting = true;
        let (tx, ctx) = (self.format_tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let send = |n| {
                let _ = tx.send(n);
                if let Some(c) = &ctx {
                    c.request_repaint();
                }
            };
            let said = std::cell::RefCell::new(String::new());
            let status = |s: String| {
                if said.replace(s.clone()) != s {
                    send(Note::Status(s)); // once, not at every step of the download
                }
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::format::run(&root, &path, &text, &status)
            }))
            .unwrap_or_else(|_| Err("internal error".into()));
            send(Note::Done { path, text, result });
        });
    }

    pub(super) fn poll_format(&mut self) {
        while let Ok(note) = self.format_rx.try_recv() {
            let (path, text, result) = match note {
                Note::Status(s) => {
                    self.status = s;
                    continue;
                }
                Note::Done { path, text, result } => (path, text, result),
            };
            self.formatting = false;
            self.format_one();
            let name = super::short_name(&path);
            let new = match result {
                Ok(Some(new)) if new != text => new,
                Ok(_) => {
                    if self.status.contains("ownloading ktlint") {
                        self.status = format!("Saved {name}");
                    }
                    continue;
                }
                Err(e) => {
                    self.status = format!("Saved {name}, not formatted: {e}");
                    continue;
                }
            };
            let busy = self.checkout_busy();
            // typed on, saved, reloaded or closed meanwhile: the answer is for a text that is gone
            let Some(i) = self.tabs.iter().position(|t| {
                t.path == path && t.text == text && !t.disk_changed && !t.deleted && !busy
            }) else {
                continue;
            };
            let t = &mut self.tabs[i];
            let at = crate::format::cursor(&text, t.cursor, &new);
            (t.cursor, t.selection) = (at, at..at);
            // not `caret`: that takes the keyboard focus, and you may be typing in another field
            let id = egui::Id::unique(("editor", &path));
            if let Some(ctx) = &self.ctx
                && let Some(mut st) = egui::TextEdit::load_state(ctx, id)
            {
                let c = egui::text::CCursor::new(new[..at].chars().count());
                st.cursor
                    .set_char_range(Some(egui::text::CCursorRange::one(c)));
                st.store(ctx, id);
            }
            t.text = new;
            t.mark_edited();
            // like auto-save: a change on disk since the first write is kept
            self.save_tab_at(i, true);
        }
    }
}
