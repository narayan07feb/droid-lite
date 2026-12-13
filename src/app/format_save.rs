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
        let (tx, ctx) = (self.format_tx.clone(), self.ctx.clone());
        let (path, text) = (path.clone(), text.to_string());
        std::thread::spawn(move || {
            let send = |n| {
                let _ = tx.send(n);
                if let Some(c) = &ctx {
                    c.request_repaint();
                }
            };
            let result = crate::format::run(&root, &path, &text, &|s| send(Note::Status(s)));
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
            let name = super::short_name(&path);
            let new = match result {
                Ok(Some(new)) if new != text => new,
                Ok(_) => continue,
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
            t.caret = Some(crate::format::cursor(&text, t.cursor, &new));
            t.text = new;
            t.mark_edited();
            // like auto-save: a change on disk since the first write is kept
            self.save_tab_at(i, true);
        }
    }
}
