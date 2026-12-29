//! Reacts to files that change on disk (git checkout, another editor, Gradle-generated reports).

use super::{App, tree};
use crate::highlight::warn;
use crate::kotlin::FileSyms;
use crate::project::is_code;
use egui::RichText;
use std::path::PathBuf;
use std::sync::mpsc::channel;

/// `path` and what is under it leave [`crate::project::Project::other`] at the end of the batch,
/// with what this batch added under it so far.
fn other_gone(
    adds: &mut std::collections::BTreeSet<PathBuf>,
    dels: &mut std::collections::HashSet<PathBuf>,
    path: PathBuf,
) {
    let under: Vec<PathBuf> = adds.range(path.clone()..).take_while(|f| f.starts_with(&path)).cloned().collect();
    for f in under {
        adds.remove(&f);
    }
    dels.insert(path);
}

/// What the word index is told of a path, in the order of the events.
#[derive(Clone, Copy, PartialEq)]
enum WordOp {
    Changed,
    GoneFile,
    GoneUnder,
}

/// What a worker thread found for one changed path.
pub(super) enum DiskChange {
    /// The file exists: its text, and its symbols if it is code.
    File(PathBuf, String, Option<FileSyms>),
    /// It exists but cannot be read as text (not UTF-8, no permission, a folder): why.
    Unreadable(PathBuf, String),
    Gone(PathBuf),
    /// The files of kinds the project does not index that the open walk's rules list under a
    /// path (a file or a folder), sorted: names only, for Go to File
    /// ([`crate::project::Project::other`]); they were not read.
    Other(PathBuf, Vec<PathBuf>),
}

#[cfg(test)]
thread_local! {
    /// Paths of the disk changes the window applied (tests wait for the watcher with it).
    pub(super) static SEEN: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

impl App {
    /// Collects watcher events and hands them to a worker thread, which reads and scans the files.
    /// A `git checkout` of hundreds of files therefore never blocks the window.
    ///
    /// A folder the project lists nothing under yet (made, moved or renamed in) also stands for
    /// the files in it: on Linux the watcher watches a new folder only after its own event, and
    /// files written into it before that get no event of their own.
    ///
    /// A file of a kind the project does not index is not read (unless a tab shows it): the same
    /// walk decides by name and `.gitignore` whether Go to File lists it.
    // shortcut: notify sends that event before it adds the watch, so a file written between the
    // walk (a frame later) and the watch is still missed; a folder deleted and made again at once
    // still has files listed and is not walked. A new watcher design would close both.
    pub(super) fn poll_disk(&mut self, ctx: &egui::Context) {
        if let Some(w) = &self.watcher {
            let mut changed = w.changed();
            if !self.disk_recheck.is_empty() {
                changed.append(&mut self.disk_recheck);
                changed.sort();
                changed.dedup();
            }
            if !changed.is_empty() {
                // now, as a file the worker does not read (a skipped folder's) sends no change
                self.git.changes_stale = true;
                // (the list is sorted, a folder's files right after the folder's own path: the
                // first entry after the path itself is under it if anything is; a listed file
                // replaced by a folder is a candidate, an edited file too, which `is_dir` drops)
                let under = |list: &[PathBuf], c: &PathBuf| {
                    let i = list.partition_point(|f| f <= c);
                    list.get(i).is_some_and(|f| f.starts_with(c))
                };
                let new_dirs: Vec<PathBuf> = self.project.as_ref().map_or_else(Vec::new, |p| {
                    changed
                        .iter()
                        .filter(|c| !under(&p.files, c) && !under(&p.other, c))
                        .cloned()
                        .collect()
                });
                let root = self.project.as_ref().map(|p| p.root.clone());
                let shown: Vec<PathBuf> = self.tabs.iter().map(|t| t.path.clone()).collect();
                let (tx, rx) = channel();
                let c = ctx.clone();
                std::thread::spawn(move || {
                    let mut changed = changed;
                    let mut listed = Vec::new();
                    if let Some(root) = root {
                        let dirs: Vec<PathBuf> = new_dirs.into_iter().filter(|d| d.is_dir()).collect();
                        // the places whose files of other kinds the walk settles: the new folders,
                        // a changed file of another kind (not read unless a tab shows it), the
                        // folder of a changed ignore file
                        let mut places = dirs.clone();
                        changed.retain(|p| {
                            let named = !crate::project::indexed_kind(p) && p.is_file();
                            if named {
                                places.push(p.clone());
                            }
                            if p.file_name().is_some_and(|n| n == ".gitignore" || n == ".ignore")
                                && let Some(d) = p.parent()
                            {
                                places.push(d.to_path_buf());
                            }
                            !named || shown.contains(p)
                        });
                        places.sort();
                        places.dedup();
                        if !places.is_empty() {
                            // one walk for the batch, the project's own: see `walk_only`
                            let (mut code, mut other): (Vec<PathBuf>, Vec<PathBuf>) =
                                crate::project::walk_only(&root, places.clone())
                                    .partition(|f| crate::project::indexed_kind(f));
                            // only a new folder's code files are read
                            code.retain(|f| dirs.iter().any(|d| f.starts_with(d)));
                            changed.extend(code);
                            changed.sort();
                            changed.dedup();
                            other.sort();
                            // (sorted: a place under an earlier one is covered by it)
                            let mut last: Option<&PathBuf> = None;
                            for place in &places {
                                if last.is_some_and(|l| place.starts_with(l)) {
                                    continue;
                                }
                                last = Some(place);
                                let i = other.partition_point(|f| f < place);
                                let n = other[i..].iter().take_while(|f| f.starts_with(place)).count();
                                listed.push(DiskChange::Other(place.clone(), other[i..i + n].to_vec()));
                            }
                        }
                    }
                    let mut out: Vec<DiskChange> = changed
                        .into_iter()
                        .map(|p| match std::fs::read_to_string(&p) {
                            Ok(text) => {
                                let syms = is_code(&p).then(|| crate::kotlin::scan_file(&p, &text));
                                DiskChange::File(p, text, syms)
                            }
                            Err(_) if !p.exists() => DiskChange::Gone(p),
                            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                                DiskChange::Unreadable(p, "it is not UTF-8 text".into())
                            }
                            Err(e) => DiskChange::Unreadable(p, e.to_string()),
                        })
                        .collect();
                    out.extend(listed);
                    let _ = tx.send(out);
                    c.request_repaint();
                });
                self.disk_rx.push(rx);
            }
        }
        // batches apply in the order they were sent: a newer one that is read first waits
        let mut ready = Vec::new();
        while let Some(rx) = self.disk_rx.first() {
            match rx.try_recv() {
                Ok(v) => ready.extend(v),
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
            }
            self.disk_rx.remove(0);
        }
        if !ready.is_empty() {
            self.git.changes_stale = true; // the Current changes tab's lists may have changed
            self.res_stale |= ready.iter().any(|c| match c {
                DiskChange::File(p, ..)
                | DiskChange::Unreadable(p, _)
                | DiskChange::Gone(p)
                | DiskChange::Other(p, _) => {
                    p.components().any(|c| c.as_os_str() == "res")
                        || p.file_name().is_some_and(|n| n == "AndroidManifest.xml")
                }
            });
            self.apply_disk_changes(ready, ctx);
        }
    }

    pub(super) fn apply_disk_changes(&mut self, changes: Vec<DiskChange>, ctx: &egui::Context) {
        #[cfg(test)]
        SEEN.with_borrow_mut(|seen| {
            seen.extend(changes.iter().map(|c| match c {
                DiskChange::File(p, ..)
                | DiskChange::Unreadable(p, _)
                | DiskChange::Gone(p)
                | DiskChange::Other(p, _) => p.clone(),
            }))
        });
        if let Some(l) = self.lsp.as_mut() {
            let watched: Vec<(PathBuf, u8)> = changes
                .iter()
                .filter_map(|c| match c {
                    DiskChange::File(p, _, Some(_)) => Some((p.clone(), 2)),
                    DiskChange::Gone(p) => Some((p.clone(), 3)),
                    DiskChange::File(..) | DiskChange::Unreadable(..) | DiskChange::Other(..) => None,
                })
                .collect();
            l.files_changed(&watched);
        }
        let mut tree_dirty = false;
        let mut reports = false;
        // what the word index is told, in the order of the events: a folder deleted and a file
        // made again in it must not end with the file gone
        let mut words: Vec<(WordOp, PathBuf)> = Vec::new();
        // the list of other kinds changes once per batch: thousands of assets deleted one by one
        // must not shift or scan it per path
        let mut other_adds = std::collections::BTreeSet::new();
        let mut other_dels = std::collections::HashSet::new();
        for change in changes {
            let Some(project) = self.project.as_mut() else {
                return;
            };
            match &change {
                // (by name, as the walk does: `.gitignore` is not read here, it is too slow for
                // the window's thread when hundreds of files change)
                DiskChange::File(p, ..) | DiskChange::Unreadable(p, _)
                    if is_code(p) && project.accepts(p) =>
                {
                    words.push((WordOp::Changed, p.clone()));
                }
                // a file the project lists is removed by its path; any other path may be a folder
                DiskChange::Gone(p) if project.files.binary_search(p).is_ok() => {
                    words.push((WordOp::GoneFile, p.clone()));
                }
                DiskChange::Gone(p) => words.push((WordOp::GoneUnder, p.clone())),
                _ => {}
            }
            match change {
                DiskChange::File(path, text, syms) => {
                    let s = path.to_string_lossy();
                    reports |= path.extension().is_some_and(|e| e == "stability")
                        || s.ends_with("-composables.txt");
                    if !path.is_file() {
                        continue;
                    }
                    if project.accepts(&path)
                        && let Err(at) = project.files.binary_search(&path)
                    {
                        project.files.insert(at, path.clone());
                        tree_dirty = true;
                    }
                    // an open tab with other edits keeps its own symbols in the index: this
                    // event may be for an earlier save of it
                    let edited = self
                        .tabs
                        .iter()
                        .any(|t| t.path == path && t.text != text && t.dirty());
                    if let Some(syms) = syms
                        && !edited
                        && project.files.binary_search(&path).is_ok()
                    {
                        // a tab analysed with this text shares its symbols, not a second copy
                        let syms = self
                            .tabs
                            .iter()
                            .find(|t| t.path == path && t.text == text && t.dirty_since.is_none())
                            .map_or_else(|| std::sync::Arc::new(syms), |t| t.syms.clone());
                        self.index.put(path.clone(), syms);
                    }
                    if let Some(t) = self.tabs.iter_mut().find(|t| t.path == path) {
                        t.deleted = false;
                        t.unreadable = None;
                        if text == t.text || text == t.saved {
                            // our own save (also one that arrives after more typing), or the same
                            // change
                            t.saved = text;
                            t.disk_changed = false;
                        } else if !t.dirty() {
                            t.text = text.clone();
                            t.saved = text;
                            t.cursor = t.cursor.min(t.text.len());
                            t.disk_changed = false;
                            t.reanalyse();
                            if let Some(l) = self.lsp.as_mut() {
                                l.did_change(&t.path, &t.text);
                            }
                            // its entries were for the text that is gone
                            if self.completion.as_ref().is_some_and(|c| c.path == path) {
                                self.completion = None;
                            }
                            self.status =
                                format!("Reloaded {} (changed on disk)", t.path.display());
                        } else {
                            t.disk_changed = true;
                        }
                    }
                }
                DiskChange::Unreadable(path, why) => {
                    if path.is_file()
                        && project.accepts(&path)
                        && let Err(at) = project.files.binary_search(&path)
                    {
                        project.files.insert(at, path.clone());
                        tree_dirty = true;
                    }
                    // the tab keeps its text: an empty or garbled read never replaces it
                    if let Some(t) = self.tabs.iter_mut().find(|t| t.path == path) {
                        t.deleted = false;
                        t.disk_changed = true;
                        t.unreadable = Some(why);
                    }
                }
                DiskChange::Other(place, found) => {
                    other_gone(&mut other_adds, &mut other_dels, place);
                    other_adds.extend(found);
                }
                DiskChange::Gone(path) => {
                    other_gone(&mut other_adds, &mut other_dels, path.clone());
                    let before = project.files.len();
                    project.files.retain(|f| !f.starts_with(&path)); // a file, or a deleted folder
                    tree_dirty |= project.files.len() != before;
                    let p = path.clone();
                    self.index.change(move |i| i.remove_under(&p));
                    for t in self.tabs.iter_mut().filter(|t| t.path.starts_with(&path)) {
                        t.deleted = true;
                    }
                }
            }
        }
        if let Some(project) = self.project.as_mut()
            && !(other_adds.is_empty() && other_dels.is_empty())
        {
            let other = std::sync::Arc::make_mut(&mut project.other);
            if !other_dels.is_empty() {
                other.retain(|f| !f.ancestors().any(|a| other_dels.contains(a)));
            }
            other.extend(other_adds);
            other.sort(); // two sorted runs: a merge
            other.dedup();
            project.other_changed();
        }
        // the word index reads changed files again on its own thread; what is gone leaves it,
        // whatever the path is called (the watcher may name only a deleted folder, even
        // `legacy.kt`)
        let mut run: Vec<PathBuf> = Vec::new();
        let mut run_op = WordOp::Changed;
        for (op, path) in words {
            if op != run_op && !run.is_empty() {
                self.send_words(run_op, std::mem::take(&mut run));
            }
            run_op = op;
            run.push(path);
        }
        if !run.is_empty() {
            self.send_words(run_op, run);
        }
        if tree_dirty && let Some(p) = &self.project {
            self.tree = tree::build(p, self.tree_view);
        }
        if reports && let Some(p) = self.project.take() {
            self.reload_stability(&p, ctx);
            self.project = Some(p);
        }
    }

    fn send_words(&self, op: WordOp, paths: Vec<PathBuf>) {
        match op {
            WordOp::Changed => self.xref.words.changed(paths),
            WordOp::GoneFile => self.xref.words.gone_files(paths),
            WordOp::GoneUnder => self.xref.words.gone_under(paths),
        }
    }

    /// The bar above the editor when the open file changed or vanished on disk while it had edits.
    pub(super) fn disk_banner(&mut self, ui: &mut egui::Ui) {
        let Some(t) = self.tabs.get_mut(self.active) else {
            return;
        };
        if t.deleted {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("This file was deleted on disk. ⌘S writes it back.").color(warn()),
                );
            });
        } else if t.disk_changed {
            let text = match (&t.unreadable, t.dirty()) {
                (Some(why), _) => format!(
                    "This file changed on disk and cannot be read as text now ({why}). The editor keeps your version."
                ),
                (None, true) => "This file changed on disk, and you have unsaved edits.".into(),
                (None, false) => "File changed on disk; reload or keep yours.".into(),
            };
            let mut status = None;
            ui.horizontal(|ui| {
                ui.label(RichText::new(text).color(warn()));
                if ui.button("Reload from disk").clicked() {
                    status = reload(t).err();
                }
                if ui.button("Keep mine").clicked() {
                    // what is on disk counts as loaded: ⌘S and auto-save write this version over it
                    if let Ok(disk) = std::fs::read(&t.path) {
                        t.saved = String::from_utf8_lossy(&disk).into_owned();
                    }
                    t.disk_changed = false;
                    t.unreadable = None;
                }
            });
            if let Some(s) = status {
                self.status = s;
            }
        }
    }
}

/// Puts the file on disk in tab `t`; its edits go to local history first. Else why not.
fn reload(t: &mut super::Tab) -> Result<(), String> {
    let text = match std::fs::read(&t.path).map(String::from_utf8) {
        Ok(Ok(text)) => text,
        Ok(Err(_)) => {
            return Err(format!(
                "Cannot reload {}: it is not UTF-8 text",
                t.path.display()
            ));
        }
        Err(e) => return Err(format!("Cannot reload {}: {e}", t.path.display())),
    };
    if t.dirty() {
        // the edits it drops
        super::comfort::record_text(&t.path, t.text.as_bytes())
            .map_err(|e| super::comfort::copy_failed(&t.path, &e))?;
    }
    t.text = text.clone();
    t.saved = text;
    t.cursor = t.cursor.min(t.text.len());
    t.disk_changed = false;
    t.unreadable = None;
    t.reanalyse();
    Ok(())
}
