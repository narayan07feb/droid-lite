use super::*;
use crate::manifest::{Kind, Manifest, Snapshot, Source, Unavailable};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, TryRecvError, channel},
    },
    time::Duration,
};

const REFRESH: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(super) struct View {
    selected: Option<PathBuf>,
    loaded: Option<Loaded>,
    pending: Option<Pending>,
    /// A contributor being read on a worker, to open once it is in.
    nav: Option<Nav>,
    /// For workers that answer a click: wake the UI when they are done.
    ctx: Option<egui::Context>,
    /// Build-script hashes seen by earlier loads of this project (see `Snapshot::load_with`).
    script_hashes: Option<crate::manifest::ScriptHashes>,
    /// Counts manifest writes by the editor. A snapshot or a navigation read that began before
    /// the latest write has an older revision and is never used.
    revision: u64,
    /// The variant picked in this view for each module (the app's own pick is left alone).
    pub(super) picked: HashMap<PathBuf, String>,
    /// Last snapshot id handed out.
    next_id: u64,
    /// The merged view's Save while its writes are on the save thread.
    save_batch: Option<SaveBatch>,
    #[cfg(test)]
    loads: usize,
}

/// A Save of the merged view's inputs: the files queued on the save thread and how they went.
/// The summary is shown once the last of them is written or refused.
#[derive(Default)]
struct SaveBatch {
    waiting: Vec<PathBuf>,
    saved: usize,
    failed: Vec<String>,
    /// What was not queued at all (changed on disk, outside the loaded snapshot).
    notes: String,
}

impl View {
    /// Whether the view is shown for the tab of `path`.
    pub(super) fn is_selected(&self, path: &Path) -> bool {
        self.selected.as_deref() == Some(path)
    }

    /// A manifest was written by the editor: every load and navigation in flight is out of date.
    pub(super) fn invalidate(&mut self, path: &Path) {
        let tracked = self.loaded.as_ref().is_some_and(|l| l.snapshot.uses(path));
        if tracked
            || path
                .file_name()
                .is_some_and(|name| name == "AndroidManifest.xml")
        {
            self.revision += 1;
        }
    }
}

/// What a request was made for. A result is applied only while this is still what is shown.
#[derive(Clone, PartialEq)]
struct Ident {
    /// Which accepted snapshot: a reload gets a new one even for the same module and build.
    snapshot: u64,
    module: PathBuf,
    variant: String,
    generation: u64,
    revision: u64,
}

/// One worker request: check the clicked link is fresh and read its file.
struct Nav {
    ident: Ident,
    /// The merged-manifest tab the click came from.
    origin: PathBuf,
    source: Source,
    rx: Receiver<NavRead>,
}

enum NavRead {
    /// The merged files changed since the snapshot: no link is followed.
    Stale,
    /// A library manifest whose Gradle cache folder is gone.
    NotCached,
    Unreadable,
    Text {
        text: String,
        canonical: PathBuf,
        /// Whether the editor must open it read-only, decided where the path was resolved.
        readonly: bool,
    },
}

/// A snapshot being loaded on a worker thread. At most one runs at a time.
struct Pending {
    module: PathBuf,
    variant: String,
    generation: u64,
    revision: u64,
    /// The snapshot and the script hashes it was checked against.
    rx: Receiver<(Snapshot, crate::manifest::ScriptHashes)>,
    /// Set when this load is dropped (project closed or replaced): the worker stops.
    cancel: Arc<AtomicBool>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

struct Loaded {
    module: PathBuf,
    variant: String,
    generation: u64,
    revision: u64,
    id: u64,
    next_check: Instant,
    snapshot: Snapshot,
    /// A worker is comparing the snapshot's inputs with the disk.
    checking: Option<Receiver<bool>>,
    /// An input changed on disk: the links stay off until a new snapshot arrives.
    stale: bool,
    layout: HashMap<usize, Arc<egui::Galley>>,
    visible: std::ops::Range<usize>,
    layout_style: Option<(FontId, bool, f32)>,
    caret: Option<usize>,
    hovered: Option<usize>,
    inspected: Option<usize>,
    #[cfg(test)]
    row_positions: HashMap<usize, egui::Pos2>,
}

impl Loaded {
    fn new(pending: &Pending, snapshot: Snapshot, id: u64) -> Self {
        Self {
            id,
            module: pending.module.clone(),
            variant: pending.variant.clone(),
            generation: pending.generation,
            revision: pending.revision,
            next_check: Instant::now() + REFRESH,
            snapshot,
            checking: None,
            stale: false,
            layout: HashMap::new(),
            visible: 0..0,
            layout_style: None,
            caret: None,
            hovered: None,
            inspected: None,
            #[cfg(test)]
            row_positions: HashMap::new(),
        }
    }
}

/// How long a module fact read from disk ([`Facts`]) is used before it is read again.
const FACT_TTL: Duration = Duration::from_secs(3);

/// Facts of modules read from disk on a worker (never on the frame thread) and kept for
/// [`FACT_TTL`]. Until the first answer for a module comes there is none; an older answer stays
/// in use while it is read again.
pub(super) struct Facts<T> {
    known: HashMap<PathBuf, (Instant, T)>,
    asked: HashMap<PathBuf, Receiver<T>>,
}

impl<T> Default for Facts<T> {
    fn default() -> Self {
        Facts {
            known: HashMap::new(),
            asked: HashMap::new(),
        }
    }
}

impl<T: Clone + Send + 'static> Facts<T> {
    /// The fact of `dir`, asking `read` on a worker when none is fresh (`ctx` is woken then).
    fn get(
        &mut self,
        dir: &Path,
        ctx: Option<&egui::Context>,
        read: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        if let Some(rx) = self.asked.get(dir) {
            match rx.try_recv() {
                Ok(v) => {
                    self.asked.remove(dir);
                    self.known.insert(dir.to_path_buf(), (Instant::now(), v));
                }
                Err(TryRecvError::Disconnected) => {
                    self.asked.remove(dir);
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        let fresh = self
            .known
            .get(dir)
            .is_some_and(|(at, _)| at.elapsed() < FACT_TTL);
        if !fresh && !self.asked.contains_key(dir) {
            let (tx, rx) = channel();
            let ctx = ctx.cloned();
            std::thread::spawn(move || {
                let _ = tx.send(read());
                if let Some(ctx) = ctx {
                    ctx.request_repaint();
                }
            });
            self.asked.insert(dir.to_path_buf(), rx);
        }
        self.known.get(dir).map(|(_, v)| v.clone())
    }
}

/// A Gradle build script (`build.gradle`, `build.gradle.kts`): never written by the merged view.
fn is_build_script(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n == "build.gradle" || n == "build.gradle.kts")
}

impl App {
    pub(super) fn manifest_tab_available(&self, path: &Path) -> bool {
        let Some(name) = path.file_name() else {
            return false;
        };
        let Some(module) = self.project.as_ref().and_then(|p| p.module_of(path)) else {
            return false;
        };
        if name == "AndroidManifest.xml" {
            path.strip_prefix(&module.dir)
                .is_ok_and(|rel| !rel.starts_with("build"))
                && !crate::manifest::gradle_cache(path)
                && !crate::libs::is_archive_path(path)
        } else {
            // A module with no manifest of its own (the build script makes it) is reached from
            // its build script.
            is_build_script(path)
                && path.parent() == Some(module.dir.as_path())
                && self.no_source_manifest(&module.dir)
        }
    }

    /// The build variants of the module the active tab belongs to, read from its build script on
    /// a worker and kept a few seconds; empty until the first reading is in.
    pub(super) fn selected_module_variants(&self) -> Vec<String> {
        let Some(module) = self
            .project
            .as_ref()
            .zip(self.tabs.get(self.active))
            .and_then(|(p, tab)| p.module_of(&tab.path))
            .cloned()
        else {
            return Vec::new();
        };
        let dir = module.dir.clone();
        self.variants_cache
            .borrow_mut()
            .get(&dir, self.ctx.as_ref(), move || {
                crate::android_kit::variants(&assist::build_text(&module))
            })
            .unwrap_or_default()
    }

    /// The variant the merged view shows: the picked one if the selected module has it, else the
    /// module's first (a library without the app's flavors).
    pub(super) fn merged_variant(&self) -> String {
        let variants = self.selected_module_variants();
        let module = self
            .project
            .as_ref()
            .zip(self.tabs.get(self.active))
            .and_then(|(p, tab)| p.module_of(&tab.path))
            .map(|m| m.dir.clone());
        let picked = module.and_then(|dir| self.manifest_view.picked.get(&dir).cloned());
        match picked {
            Some(v) if variants.is_empty() || variants.contains(&v) => v,
            _ if variants.is_empty() || variants.contains(&self.variant) => self.variant.clone(),
            _ => variants[0].clone(),
        }
    }

    /// Picks a variant for the selected module in the Merged Manifest view only.
    pub(super) fn pick_merged_variant(&mut self, variant: String) {
        let dir = self
            .project
            .as_ref()
            .zip(self.tabs.get(self.active))
            .and_then(|(p, tab)| p.module_of(&tab.path))
            .map(|m| m.dir.clone());
        if let Some(dir) = dir {
            self.manifest_view.picked.insert(dir, variant);
        }
    }

    /// Whether a module has no `src/main/AndroidManifest.xml` (false until a worker found out).
    /// The answer is kept for a few seconds: tab drawing asks every frame.
    fn no_source_manifest(&self, dir: &Path) -> bool {
        let manifest = dir.join("src/main/AndroidManifest.xml");
        self.nosrc_cache
            .borrow_mut()
            .get(dir, self.ctx.as_ref(), move || !manifest.exists())
            .unwrap_or(false)
    }

    pub(super) fn merged_manifest_selected(&self) -> bool {
        self.tabs.get(self.active).is_some_and(|tab| {
            self.manifest_view.selected.as_ref() == Some(&tab.path)
                && self.manifest_tab_available(&tab.path)
        })
    }

    pub(super) fn select_merged_manifest(&mut self, path: Option<PathBuf>) {
        // Leaving or entering the view ends a click still waiting for its answer.
        self.manifest_view.nav = None;
        if path.is_none() {
            // Leaving the view: its load (if any) is dropped, which cancels the worker.
            self.manifest_view.pending = None;
        }
        self.manifest_view.selected = path;
        self.completion = None;
        self.fix_popup = None;
    }

    pub(super) fn goto_manifest_source(&mut self) -> bool {
        if !self.merged_manifest_selected() {
            return false;
        }
        let source = (!self.unsaved_manifest())
            .then(|| self.manifest_live())
            .flatten()
            .and_then(|loaded| {
                let doc = loaded.snapshot.result.as_ref().ok()?;
                let span = doc.link_at(loaded.hovered.or(loaded.caret)?)?;
                span.sources
                    .iter()
                    .find(|source| source.position.is_some())
                    .cloned()
            });
        if let Some(source) = source {
            self.open_manifest_source(source);
        }
        true
    }

    /// The loaded snapshot, only while it is the one for the active module, variant and build.
    fn manifest_live(&self) -> Option<&Loaded> {
        let loaded = self.manifest_view.loaded.as_ref()?;
        let module = self
            .project
            .as_ref()?
            .module_of(&self.tabs.get(self.active)?.path)?;
        (loaded.module == module.dir
            && loaded.variant == self.merged_variant()
            && loaded.generation == self.manifest_gen
            && loaded.revision == self.manifest_view.revision
            && !loaded.stale)
            .then_some(loaded)
    }

    /// Starts opening a contributor with one worker request: it checks that the link is still
    /// fresh and reads the file. Nothing here touches the disk.
    fn open_manifest_source(&mut self, source: Source) {
        if source.position.is_none() || self.manifest_view.nav.is_some() {
            return;
        }
        let Some(loaded) = self.manifest_live() else {
            return;
        };
        let ident = Ident {
            snapshot: loaded.id,
            module: loaded.module.clone(),
            variant: loaded.variant.clone(),
            generation: loaded.generation,
            revision: loaded.revision,
        };
        let origin = self.tabs[self.active].path.clone();
        let checker = loaded.snapshot.checker();
        let root = self.project.as_ref().map(|p| p.root.clone());
        let known = self.readonly_paths.clone();
        let (tx, rx) = channel();
        let worker = source.clone();
        let ctx = self.manifest_view.ctx.clone();
        std::thread::spawn(move || {
            let text = worker.path.to_string_lossy();
            let file = text.split_once("!/").map_or(&*text, |(archive, _)| archive);
            let read = if !checker.is_current(&worker.path) {
                NavRead::Stale
            } else if worker.kind == Kind::Library && !Path::new(file).exists() {
                NavRead::NotCached
            } else {
                let read = if crate::libs::is_archive_path(&worker.path) {
                    crate::libs::read_entry(&worker.path)
                } else {
                    std::fs::read_to_string(&*worker.path).ok()
                };
                let canonical = std::fs::canonicalize(file).unwrap_or_else(|_| PathBuf::from(file));
                let readonly = worker.kind == Kind::Library
                    || worker.outside
                    || crate::manifest::protected(root.as_deref(), &worker.path)
                    || known.contains(&canonical);
                match read {
                    // The files may have changed while they were read.
                    Some(_) if !checker.is_current(&worker.path) => NavRead::Stale,
                    Some(text) => NavRead::Text {
                        text,
                        canonical,
                        readonly,
                    },
                    None => NavRead::Unreadable,
                }
            };
            let _ = tx.send(read);
            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        });
        self.manifest_view.nav = Some(Nav {
            ident,
            origin,
            source,
            rx,
        });
    }

    /// Opens the contributor once the worker has answered, if the view is still the one clicked:
    /// same module, variant, build and manifest revision, and the same merged tab.
    fn finish_manifest_source(&mut self) {
        let Some(nav) = &self.manifest_view.nav else {
            return;
        };
        let read = match nav.rx.try_recv() {
            Ok(read) => read,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => NavRead::Unreadable,
        };
        let nav = self.manifest_view.nav.take().unwrap();
        let current = self.manifest_live().is_some_and(|l| {
            nav.ident
                == Ident {
                    snapshot: l.id,
                    module: l.module.clone(),
                    variant: l.variant.clone(),
                    generation: l.generation,
                    revision: l.revision,
                }
        }) && self.merged_manifest_selected()
            && self
                .tabs
                .get(self.active)
                .is_some_and(|t| t.path == nav.origin);
        let source = nav.source;
        let (Some((line, col)), true) = (source.position, current) else {
            return;
        };
        let (text, canonical) = match read {
            NavRead::Stale => {
                self.status = "The manifests changed. Build again or wait for the reload.".into();
                return;
            }
            NavRead::NotCached => {
                self.status = "library manifest not in Gradle cache".into();
                return;
            }
            NavRead::Unreadable => {
                self.status = format!("Cannot read {}", source.path.display());
                return;
            }
            NavRead::Text {
                text,
                canonical,
                readonly,
            } => (Preread { text, readonly }, canonical),
        };
        // Libraries and files outside the project stay read-only whenever they are opened again.
        // Protected in memory at once; the registry is written on a worker.
        if (source.kind == Kind::Library || source.outside) && self.readonly_paths.insert(canonical)
        {
            let mut paths: Vec<_> = self
                .readonly_paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            paths.sort();
            if let Some(root) = self.project.as_ref().map(|p| p.root.clone()) {
                persist_readonly(root, paths);
            }
        }
        // A contributor tab that is already open is refreshed from this read: a clean one takes
        // the new text, a dirty one keeps its buffer and shows the conflict.
        let mut conflict = false;
        if let Some(open) = self
            .tabs
            .iter_mut()
            .find(|t| t.path == source.path.as_ref())
            && (open.text != text.text || open.saved != text.text)
        {
            if !open.dirty() {
                open.text = text.text.clone();
                open.saved = text.text.clone();
                open.cursor = open.cursor.min(open.text.len());
                open.reanalyse();
            } else if open.saved != text.text {
                open.disk_changed = true;
                conflict = true;
                self.status = format!(
                    "{} changed on disk; your unsaved edits are kept",
                    source.path.display()
                );
            }
        }
        self.open_file_text(&source.path, None, Some(text));
        if let Some(tab) = self
            .tabs
            .get_mut(self.active)
            .filter(|t| t.path == source.path.as_ref())
        {
            if source.kind == Kind::Library || source.outside {
                tab.readonly = true;
            }
            tab.goto = Some(lsp::offset(&tab.text, line - 1, col - 1));
            if source.outside && !conflict {
                self.status = "Opened read-only: this file is outside this project".into();
            }
        }
    }

    /// Build in the merged view runs the manifest task of the selected module and variant.
    pub(super) fn build_manifest(&mut self, ctx: &egui::Context) {
        let Some(module) = self
            .project
            .as_ref()
            .zip(self.tabs.get(self.active))
            .and_then(|(p, tab)| p.module_of(&tab.path))
            .cloned()
        else {
            return;
        };
        let build = ["build.gradle.kts", "build.gradle"]
            .iter()
            .find_map(|f| std::fs::read_to_string(module.dir.join(f)).ok())
            .unwrap_or_default();
        let picked = self.merged_variant();
        let mut letters = picked.chars();
        let variant: String = letters
            .next()
            .into_iter()
            .flat_map(char::to_uppercase)
            .chain(letters)
            .collect();
        // Apps write process<Variant>MainManifest, libraries process<Variant>Manifest.
        let task = if crate::device::has_main_manifest_task(&build) {
            format!("process{variant}MainManifest")
        } else {
            format!("process{variant}Manifest")
        };
        let prefix = if module.name == ":" { "" } else { &module.name };
        self.run_gradle(format!("{prefix}:{task}"), ctx);
    }

    /// Saves the unsaved manifests the merged view is built from. While that set is unknown (no
    /// current snapshot) only the active tab is saved and the other unsaved manifests are named.
    pub(super) fn save_manifest_inputs(&mut self) {
        // The membership of the last snapshot stays usable after its links went stale. It is
        // complete only when that snapshot loaded: an early Stale or Missing may not have read
        // every dependency.
        let live = self
            .manifest_view
            .loaded
            .as_ref()
            .filter(|l| l.snapshot.complete());
        // Any XML buffer may be a configured manifest source.
        let is_manifest = |tab: &Tab| tab.path.extension().is_some_and(|ext| ext == "xml");
        // A build script is never part of the batch, not even as the active tab (a module with
        // no source manifest opens this view from its script): its edits stay unsaved.
        let script = |i: usize| is_build_script(&self.tabs[i].path);
        let active = |i: usize| i == self.active;
        // The batch is what the snapshot was resolved from (any file name), plus the active tab.
        let (save, left): (Vec<usize>, Vec<usize>) = (0..self.tabs.len())
            .filter(|&i| {
                let tab = &self.tabs[i];
                tab.dirty()
                    && !script(i)
                    && (active(i)
                        || live.is_some_and(|l| l.snapshot.writes(&tab.path))
                        || is_manifest(tab))
            })
            .partition(|&i| {
                active(i) || live.is_some_and(|l| l.snapshot.writes(&self.tabs[i].path))
            });
        let script_left = self
            .tabs
            .get(self.active)
            .filter(|t| t.dirty() && is_build_script(&t.path))
            .map(|t| t.path.display().to_string());
        let unknown = live.is_none();
        let names: Vec<String> = left
            .iter()
            .map(|&i| self.tabs[i].path.display().to_string())
            .collect();
        // A tab whose file changed on disk is not written: that would drop the other edit.
        let (conflicts, save): (Vec<usize>, Vec<usize>) = save
            .into_iter()
            .partition(|&i| self.tabs[i].disk_changed || self.tabs[i].deleted);
        let conflict_names: Vec<String> = conflicts
            .iter()
            .map(|&i| self.tabs[i].path.display().to_string())
            .collect();
        let mut batch = SaveBatch::default();
        for i in save {
            let path = self.tabs[i].path.clone();
            // queued on the save thread: the outcome arrives in `manifest_save_done`
            if self.save_tab_at(i, false) {
                batch.waiting.push(path);
            } else {
                batch.failed.push(path.display().to_string());
            }
        }
        if !conflict_names.is_empty() {
            batch.notes.push_str(&format!(
                " Not saved, changed on disk (resolve in its tab): {}",
                conflict_names.join(", ")
            ));
        }
        if unknown && !names.is_empty() {
            batch.notes.push_str(&format!(
                " Not saved, the merged manifest is not loaded: {}",
                names.join(", ")
            ));
        }
        if let Some(name) = script_left {
            batch.notes.push_str(&format!(
                " Not saved, a build script (save it with ⌘S): {name}"
            ));
        }
        self.manifest_view.save_batch = Some(batch);
        self.finish_save_batch();
    }

    /// A save of the merged view's batch landed (`written`) or was refused.
    pub(super) fn manifest_save_done(&mut self, path: &Path, written: bool) {
        let Some(batch) = self.manifest_view.save_batch.as_mut() else {
            return;
        };
        let Some(i) = batch.waiting.iter().position(|p| p == path) else {
            return;
        };
        batch.waiting.remove(i);
        if written {
            batch.saved += 1;
        } else {
            batch.failed.push(path.display().to_string());
        }
        self.finish_save_batch();
    }

    /// Shows the batch's summary once none of its saves is on its way.
    fn finish_save_batch(&mut self) {
        if self
            .manifest_view
            .save_batch
            .as_ref()
            .is_none_or(|b| !b.waiting.is_empty())
        {
            return;
        }
        let Some(b) = self.manifest_view.save_batch.take() else {
            return;
        };
        if b.saved > 1 && b.failed.is_empty() {
            self.status = format!("Saved {} manifests", b.saved);
        }
        if !b.failed.is_empty() {
            self.status = format!("Saved {}. Not saved: {}", b.saved, b.failed.join(", "));
        }
        self.status.push_str(&b.notes);
    }

    fn unsaved_manifest(&self) -> bool {
        self.manifest_view.loaded.as_ref().is_some_and(|loaded| {
            self.tabs
                .iter()
                .any(|tab| tab.dirty() && loaded.snapshot.writes(&tab.path))
        })
    }

    /// Picks up a finished load and starts a new one when the module, variant or build outputs
    /// changed. The previous snapshot stays visible until the new one arrives.
    fn refresh_manifest(&mut self, ctx: &egui::Context) {
        // (until the module's variants are read on their worker this is the app's variant; a
        // load for a variant the module turns out not to have is dropped below)
        let picked = self.merged_variant();
        let Some(project) = &self.project else { return };
        let Some(module) = project.module_of(&self.tabs[self.active].path) else {
            return;
        };
        let view = &mut self.manifest_view;
        let dir = &module.dir;
        let revision = view.revision;
        let matches = |p: &Pending| {
            p.module == *dir
                && p.variant == picked
                && p.generation == self.manifest_gen
                && p.revision == revision
        };
        // A load for something no longer shown is dropped: its worker stops at the next module.
        if view.pending.as_ref().is_some_and(|p| !matches(p)) {
            view.pending = None;
        }
        if let Some(pending) = &view.pending {
            match pending.rx.try_recv() {
                Ok((snapshot, baseline)) => {
                    let pending = view.pending.take().unwrap();
                    if matches(&pending) {
                        // Remember the scripts as this load saw them (a changed one is left out).
                        let known = view.script_hashes.get_or_insert(baseline);
                        let mut changed = false;
                        for (path, hash) in snapshot.script_hashes() {
                            changed |= known.insert(path.clone(), *hash) != Some(*hash);
                        }
                        if changed {
                            let text: String = known
                                .iter()
                                .map(|(p, h)| format!("{}\t{h}\n", p.display()))
                                .collect();
                            persist_setting(project_setting("script-hashes", &project.root), text);
                        }
                        view.next_id += 1;
                        view.loaded = Some(Loaded::new(&pending, snapshot, view.next_id));
                    }
                }
                Err(TryRecvError::Disconnected) => view.pending = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        if view
            .loaded
            .as_ref()
            .is_some_and(|l| l.module != *dir || l.variant != picked)
        {
            view.loaded = None;
        }
        if let Some(loaded) = view.loaded.as_mut()
            && let Some(rx) = &loaded.checking
        {
            match rx.try_recv() {
                Ok(changed) => {
                    loaded.checking = None;
                    loaded.stale |= changed;
                }
                Err(TryRecvError::Disconnected) => loaded.checking = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        let now = Instant::now();
        let idle = view.pending.is_none();
        let load = view.loaded.as_mut().is_none_or(|loaded| {
            if idle && loaded.checking.is_none() && now >= loaded.next_check {
                // The metadata scan of every input runs on a worker, never on the frame thread.
                loaded.next_check = now + REFRESH;
                let inputs = loaded.snapshot.watch();
                let (tx, rx) = channel();
                let ctx = ctx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(crate::manifest::inputs_changed(&inputs));
                    ctx.request_repaint();
                });
                loaded.checking = Some(rx);
            }
            loaded.generation != self.manifest_gen || loaded.revision != revision || loaded.stale
        });
        if load && view.pending.is_none() {
            let (tx, rx) = channel();
            let (project, ctx) = (project.without_files(), ctx.clone());
            let pending = Pending {
                module: dir.clone(),
                variant: picked.clone(),
                generation: self.manifest_gen,
                revision,
                rx,
                cancel: Arc::default(),
            };
            let (module, variant) = (pending.module.clone(), pending.variant.clone());
            let cancel = pending.cancel.clone();
            // the hashes earlier loads saw: read from the settings on the worker the first time
            let known = view.script_hashes.clone();
            let setting = project_setting("script-hashes", &project.root);
            std::thread::spawn(move || {
                let baseline = known.unwrap_or_else(|| {
                    load_setting(&setting)
                        .map(|t| {
                            t.lines()
                                .filter_map(|l| {
                                    let (path, hash) = l.rsplit_once('\t')?;
                                    Some((PathBuf::from(path), hash.parse().ok()?))
                                })
                                .collect()
                        })
                        .unwrap_or_default()
                });
                let snapshot = Snapshot::load_with(&project, &module, &variant, &cancel, &baseline);
                let _ = tx.send((snapshot, baseline));
                ctx.request_repaint();
            });
            view.pending = Some(pending);
            #[cfg(test)]
            {
                view.loads += 1;
            }
        }
    }

    pub(super) fn merged_manifest(&mut self, ui: &mut Ui) {
        // Freshness results first: a click answered in the same frame must see a replaced snapshot.
        self.refresh_manifest(ui.ctx());
        self.finish_manifest_source();
        let variant_name = self.merged_variant();
        ui.ctx().request_repaint_after(REFRESH);
        self.manifest_view.ctx = Some(ui.ctx().clone());
        let unsaved = self.unsaved_manifest();
        let live = self.manifest_live().is_some();
        let Some(loaded) = &mut self.manifest_view.loaded else {
            ui.add_space(12.0);
            ui.label("Loading merged manifest...");
            return;
        };
        if let Err(reason) = loaded.snapshot.result {
            let detail = match reason {
                Unavailable::Missing => "Merged manifest or merger report is missing.",
                Unavailable::Stale => "A source manifest changed after the last merge.",
                Unavailable::Invalid => "The merged XML or merger report could not be read.",
            };
            build_first(ui, &variant_name, detail);
            return;
        }
        if unsaved {
            build_first(
                ui,
                &variant_name,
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
                                manifest_xml(ui, loaded, live)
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
            && live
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
        Kind::Own => {
            let t = crate::theme::t().text; // neutral: green is only for Run, App and signals
            ([t.r(), t.g(), t.b()], [t.r(), t.g(), t.b()])
        }
        Kind::Module => ([32, 91, 167], [130, 181, 242]),
        Kind::Library => ([133, 63, 159], [210, 159, 233]),
        Kind::Generated => ([133, 91, 18], [219, 187, 113]),
    };
    let [r, g, b] = if ui.visuals().dark_mode { dark } else { light };
    Color32::from_rgb(r, g, b)
}

/// Draws the merged XML. `live` is false while the snapshot is superseded: no links then.
fn manifest_xml(ui: &mut Ui, loaded: &mut Loaded, live: bool) -> Option<Source> {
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
                        .iter()
                        .find(|source| live && source.position.is_some())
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

enum Row<'a> {
    Head(&'static str, Option<Kind>),
    Contributor(&'a Source),
    Entry(&'a Source),
}

/// The sidebar. Only the rows in view are laid out: a large app lists hundreds of sources.
fn sources(ui: &mut Ui, doc: &Manifest, selected: &[Source], root: &Path) -> Option<Source> {
    let mut rows = Vec::new();
    if !selected.is_empty() {
        rows.push(Row::Head("Contributors", None));
        rows.extend(selected.iter().map(Row::Contributor));
    }
    rows.push(Row::Head("Manifest Sources", None));
    for (kind, label) in [
        (Kind::Own, "Own module"),
        (Kind::Module, "Other modules"),
        (Kind::Library, "Libraries"),
    ] {
        let mut entries = doc.sources.iter().filter(|s| s.kind == kind).peekable();
        if entries.peek().is_some() {
            rows.push(Row::Head(label, Some(kind)));
            rows.extend(entries.map(Row::Entry));
        }
    }
    let row_height = ui.spacing().interact_size.y;
    egui::ScrollArea::vertical()
        .id_salt("manifest_sources")
        .show_rows(ui, row_height, rows.len(), |ui, range| {
            let mut open = None;
            for row in &rows[range] {
                match row {
                    Row::Head(label, None) => {
                        ui.strong(*label);
                    }
                    Row::Head(label, Some(kind)) => {
                        ui.label(RichText::new(*label).color(tint(ui, *kind)).small());
                    }
                    Row::Contributor(source) | Row::Entry(source) => {
                        if source_button(ui, source, root, matches!(row, Row::Contributor(_))) {
                            open = Some((*source).clone());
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
    .on_hover_ui(|ui| {
        ui.label(format!("{}:{line}:{col}", source.path.display()));
    })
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

    /// The snapshot loads on a worker thread: step until it has arrived.
    fn wait_loaded(h: &mut Harness<'static, App>) {
        for _ in 0..500 {
            h.step();
            let view = &h.state().manifest_view;
            if view.pending.is_none() && view.loaded.is_some() {
                h.step();
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("merged manifest did not load");
    }

    fn show_merged(h: &mut Harness<'static, App>) {
        // the button of a build script shows once a worker found the module has no manifest
        for _ in 0..500 {
            if h.query_by_label("Merged Manifest").is_some() {
                break;
            }
            h.step();
            std::thread::sleep(Duration::from_millis(10));
        }
        // the tab row scrolls a button that just came into view one frame later (it can be past
        // the row's end beside the rail)
        h.step();
        h.get_by_label("Merged Manifest").click();
        wait_loaded(h);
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
        settle_nav(h);
    }

    /// A contributor is read on a worker: step until it has opened.
    fn settle_nav(h: &mut Harness<'static, App>) {
        for _ in 0..500 {
            h.step();
            if h.state().manifest_view.nav.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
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
        show_merged(&mut h);
        h.get_by_label("Manifest Sources");

        let point = token_position(&h, "<activity");
        h.hover_at(point);
        h.step();
        h.get_by_label("feature/src/main/AndroidManifest.xml:3:9")
            .click();
        settle_nav(&mut h);
        let active = &h.state().tabs[h.state().active];
        assert!(
            active
                .path
                .ends_with("feature/src/main/AndroidManifest.xml")
        );
        assert!(active.text[active.cursor..].starts_with("<activity"));
        h.state_mut().open_file(&app, None);
        h.step();
        show_merged(&mut h);

        let point = token_position(&h, "android:enabled");
        h.hover_at(point);
        h.step();
        h.key_press(Key::F3);
        settle_nav(&mut h);
        let active = &h.state().tabs[h.state().active];
        assert!(
            active
                .path
                .ends_with("feature/src/main/AndroidManifest.xml")
        );
        assert!(active.text[active.cursor..].starts_with("android:enabled"));

        h.state_mut().open_file(&app, None);
        h.step();
        show_merged(&mut h);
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
        // Control: the same typing edits the tab once it is writable, so the check above can fail.
        let active = h.state().active;
        h.state_mut().tabs[active].readonly = false;
        h.event(egui::Event::Text("z".into()));
        h.step();
        assert!(h.state().tabs[active].dirty(), "the editor had no focus");
        h.state_mut().tabs[active].readonly = true;
        h.state_mut().tabs[active].text = h.state().tabs[active].saved.clone();

        h.state_mut().open_file(&app, None);
        h.step();
        show_merged(&mut h);
        h.state_mut().variant = "release".into();
        wait_loaded(&mut h);
        token_position(&h, "android.permission.INTERNET");
    }
    #[test]
    fn opens_1400_line_view_quickly() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor perf");
        fixture.make_large();
        let mut h = harness(&fixture);
        let source = fixture.0.join("app/src/release/AndroidManifest.xml");
        h.state_mut().open_file(&source, None);
        h.step();

        let start = Instant::now();
        show_merged(&mut h);
        let elapsed = start.elapsed();
        eprintln!("1,400-line merged view opened in {elapsed:?}");
        h.get_by_label("Manifest Sources");
        // Generous on purpose: the time is logged above and a busy machine must not fail this.
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    }

    #[test]
    fn loading_runs_on_a_worker_and_the_old_view_stays_until_the_new_one_arrives() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor async");
        let mut h = harness(&fixture);
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        h.get_by_label("Merged Manifest").click();
        h.step();
        // The load started in this frame cannot have been received yet.
        let view = &h.state().manifest_view;
        assert!(view.pending.is_some() && view.loaded.is_none());
        h.get_by_label("Loading merged manifest...");
        wait_loaded(&mut h);

        let before = h.state().manifest_gen;
        h.state_mut().manifest_gen = before + 1;
        h.step();
        let view = &h.state().manifest_view;
        assert!(view.loaded.is_some(), "the old snapshot stays visible");
        assert_eq!(
            view.pending.as_ref().map(|p| p.generation),
            Some(before + 1)
        );
        // Frames while that load runs must not start more loads.
        for _ in 0..6 {
            h.step();
        }
        assert_eq!(h.state().manifest_view.loads, 2);
        for _ in 0..500 {
            h.step();
            let view = &h.state().manifest_view;
            if view.pending.is_none()
                && view
                    .loaded
                    .as_ref()
                    .is_some_and(|l| l.generation == before + 1)
            {
                assert_eq!(view.loads, 2);
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the new generation never loaded");
    }

    #[test]
    fn save_in_the_merged_view_writes_the_dirty_manifest() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor save");
        let mut h = harness(&fixture);
        let app = fixture.0.join("app/src/main/AndroidManifest.xml");
        h.state_mut().open_file(&app, None);
        h.step();
        show_merged(&mut h);
        let active = h.state().active;
        h.state_mut().tabs[active].text.push_str("<!-- edit -->\n");
        h.step();
        assert!(h.state().tabs[active].dirty());
        h.get_by_label("Save your manifest changes before building.");
        h.key_press_modifiers(Modifiers::COMMAND, Key::S);
        h.step();
        h.state_mut().wait_saves();
        assert!(!h.state().tabs[active].dirty());
        assert!(
            std::fs::read_to_string(&app)
                .unwrap()
                .ends_with("<!-- edit -->\n")
        );
    }

    #[test]
    fn a_missing_cache_library_reports_a_status_and_an_outside_file_opens_read_only() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor missing");
        std::fs::remove_dir_all(
            fixture
                .0
                .join(".gradle/caches/transforms/fixture/transformed/library"),
        )
        .unwrap();
        let outside = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("droid lite outside {}", std::process::id()))
            .join("zzz/src/main/AndroidManifest.xml");
        std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
        std::fs::write(
            &outside,
            std::fs::read_to_string(fixture.0.join("feature/src/main/AndroidManifest.xml"))
                .unwrap(),
        )
        .unwrap();
        let src = fixture.0.join("feature/src/main/AndroidManifest.xml");
        fixture.edit_report("feature", "debug", |t| {
            t.replace(&src.display().to_string(), &outside.display().to_string())
        });
        let mut h = harness(&fixture);
        let app = fixture.0.join("app/src/main/AndroidManifest.xml");
        h.state_mut().open_file(&app, None);
        h.step();
        show_merged(&mut h);

        let tabs = h.state().tabs.len();
        let point = token_position(&h, "<receiver");
        click(&mut h, point);
        assert_eq!(h.state().status, "library manifest not in Gradle cache");
        assert_eq!(h.state().tabs.len(), tabs, "nothing is opened");

        let point = token_position(&h, "<activity");
        h.hover_at(point);
        h.step();
        h.get_by_label(&format!("{}:3:9", outside.display()))
            .click();
        settle_nav(&mut h);
        let active = &h.state().tabs[h.state().active];
        assert_eq!(active.path, outside);
        assert!(active.readonly);
        assert!(
            h.state().status.contains("outside this project"),
            "{}",
            h.state().status
        );
        let _ = std::fs::remove_dir_all(outside.ancestors().nth(4).unwrap());
    }

    /// One-off measurement on a real project. Run with
    /// `REAL_APP_ROOT=<project> cargo test real_app_frame -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_app_frame_cost() {
        let root = std::env::var_os("REAL_APP_ROOT")
            .map(PathBuf::from)
            .expect("set REAL_APP_ROOT to a built project to run this test");
        let _config = super::super::e2e::config_guard();
        let mut h = Harness::builder().with_size([1440.0, 900.0]).build_eframe({
            let root = root.clone();
            move |cc| App::new(cc, Some(root))
        });
        for _ in 0..3000 {
            h.step();
            if h.state().project.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        h.state_mut()
            .open_file(&root.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        let start = Instant::now();
        h.get_by_label("Merged Manifest").click();
        h.step();
        let first = start.elapsed();
        for _ in 0..3000 {
            h.step();
            let view = &h.state().manifest_view;
            if view.pending.is_none() && view.loaded.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let doc = h
            .state()
            .manifest_view
            .loaded
            .as_ref()
            .and_then(|l| l.snapshot.result.as_ref().ok())
            .expect("the real app must load");
        assert!(
            doc.sources.iter().any(
                |s| s.kind == Kind::Own && s.path.ends_with("app/src/main/AndroidManifest.xml")
            )
        );
        let mut times = Vec::new();
        for _ in 0..30 {
            let t = Instant::now();
            h.step();
            times.push(t.elapsed());
        }
        times.sort();
        eprintln!(
            "real app frame: first {first:?}, steady median {:?}, max {:?}",
            times[times.len() / 2],
            times[times.len() - 1]
        );
        // Force a refresh frame: the mtime poll runs when the next check is due.
        std::thread::sleep(Duration::from_millis(1100));
        let t = Instant::now();
        h.step();
        eprintln!("real app refresh frame: {:?}", t.elapsed());
    }

    fn dirty(h: &mut Harness<'static, App>, path: &Path) {
        h.state_mut().open_file(path, None);
        h.step();
        let active = h.state().active;
        h.state_mut().tabs[active].text.push_str("<!-- edit -->\n");
        h.step();
    }

    fn dirty_text(h: &mut Harness<'static, App>, path: &Path, text: &str) {
        h.state_mut().open_file(path, None);
        h.step();
        let active = h.state().active;
        h.state_mut().tabs[active].text.push_str(text);
        h.step();
    }

    fn is_dirty(h: &Harness<'static, App>, path: &Path) -> bool {
        h.state().tabs.iter().any(|t| t.path == path && t.dirty())
    }

    #[test]
    fn manifest_protection_survives_reopen_and_editor_commands() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor protect");
        let mut h = harness(&fixture);
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let outside = temp
            .join(format!("droid lite protect {}", std::process::id()))
            .join("AndroidManifest.xml");
        std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
        std::fs::write(&outside, "<manifest />\n").unwrap();
        let link = fixture.0.join("app/src/linked/AndroidManifest.xml");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let generated = fixture
            .0
            .join("feature/build/intermediates/packaged_manifests/debug/AndroidManifest.xml");
        std::fs::create_dir_all(generated.parent().unwrap()).unwrap();
        std::fs::write(&generated, "<manifest />\n").unwrap();
        let cache = fixture
            .0
            .join(".gradle/caches/transforms/fixture/transformed/library/AndroidManifest.xml");
        for path in [&outside, &link, &generated, &cache] {
            let before = std::fs::read(path).unwrap();
            // Open, close and open again, as from the Recent list.
            for _ in 0..2 {
                h.state_mut().open_file(path, None);
                h.step();
                assert!(
                    h.state().tabs[h.state().active].readonly,
                    "{}",
                    path.display()
                );
                let active = h.state().active;
                h.state_mut().close_tab(active);
                h.step();
            }
            h.state_mut().open_file(path, None);
            h.step();
            let active = h.state().active;
            let tab = &h.state().tabs[active];
            assert!(tab.readonly, "{}", path.display());
            let saved = tab.saved.clone();
            h.event(egui::Event::Text("x".into()));
            h.step();
            let tab_path = h.state().tabs[h.state().active].path.clone();
            h.state_mut().completion = Some(Completion {
                path: tab_path,
                start: 0,
                items: vec![Item {
                    label: "x".into(),
                    detail: String::new(),
                    insert: "FORCED".into(),
                    import: None,
                    template: None,
                }],
                own: Vec::new(),
                typed: String::new(),
                selected: 0,
                asked: true,
            });
            h.state_mut().accept_completion();
            assert_eq!(h.state().tabs[active].text, saved, "{}", path.display());
            // Even with an edit forced into the buffer, Save refuses.
            h.state_mut().tabs[active].text.push('!');
            h.key_press_modifiers(Modifiers::COMMAND, Key::S);
            h.step();
            h.state_mut().wait_saves();
            assert_eq!(std::fs::read(path).unwrap(), before, "{}", path.display());
            h.state_mut().tabs[active].text = saved;
        }
        let app = fixture.0.join("app/src/main/AndroidManifest.xml");
        h.state_mut().open_file(&app, None);
        h.step();
        assert!(!h.state().tabs[h.state().active].readonly);
        let _ = std::fs::remove_dir_all(outside.parent().unwrap());
    }

    #[test]
    fn links_are_off_while_a_newer_build_loads() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor superseded");
        let mut h = harness(&fixture);
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        show_merged(&mut h);
        let app_tab = h.state().active;
        let tabs = h.state().tabs.len();
        let point_at = |h: &mut Harness<'static, App>| {
            let loaded = h.state_mut().manifest_view.loaded.as_mut().unwrap();
            loaded.hovered = loaded
                .snapshot
                .result
                .as_ref()
                .unwrap()
                .xml
                .find("android:enabled");
        };
        // The build moves on: the retained snapshot is shown but cannot navigate.
        h.state_mut().manifest_gen += 1;
        h.step();
        assert!(h.state().manifest_live().is_none());
        point_at(&mut h);
        assert!(h.state_mut().goto_manifest_source());
        settle_nav(&mut h);
        assert_eq!(h.state().tabs.len(), tabs);
        wait_loaded(&mut h);
        assert!(h.state().manifest_live().is_some());
        h.state_mut().active = app_tab;
        point_at(&mut h);
        h.state_mut().goto_manifest_source();
        settle_nav(&mut h);
        assert_eq!(
            h.state().tabs.len(),
            tabs + 1,
            "the current snapshot navigates"
        );
    }

    #[test]
    fn the_input_check_runs_on_a_worker_and_turns_links_off_when_a_file_changed() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor check");
        let mut h = harness(&fixture);
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        show_merged(&mut h);
        h.state_mut()
            .manifest_view
            .loaded
            .as_mut()
            .unwrap()
            .next_check = Instant::now();
        h.step();
        assert!(
            h.state()
                .manifest_view
                .loaded
                .as_ref()
                .unwrap()
                .checking
                .is_some()
        );
        let src = fixture.0.join("feature/src/main/AndroidManifest.xml");
        std::fs::File::options()
            .write(true)
            .open(src)
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(60))
            .unwrap();
        let mut links_were_off = false;
        for _ in 0..500 {
            if let Some(l) = h.state_mut().manifest_view.loaded.as_mut() {
                l.next_check = Instant::now();
            }
            h.step();
            let loaded = h.state().manifest_view.loaded.as_ref().unwrap();
            match &loaded.snapshot.result {
                // The worker saw the change: the retained snapshot must not navigate.
                Ok(doc) if loaded.stale => {
                    assert!(h.state().manifest_live().is_none());
                    let at = doc.xml.find("android:enabled");
                    h.state_mut().manifest_view.loaded.as_mut().unwrap().hovered = at;
                    assert!(h.state_mut().goto_manifest_source());
                    assert!(h.state().manifest_view.nav.is_none());
                    links_were_off = true;
                }
                Ok(_) => {}
                Err(reason) => {
                    assert!(links_were_off, "the refresh was never observed");
                    assert_eq!(*reason, Unavailable::Stale);
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the changed input was never noticed");
    }

    #[test]
    fn merged_save_handles_pending_missing_and_current_inputs() {
        let _config = super::super::e2e::config_guard();
        let feature = |f: &Fixture| f.0.join("feature/src/main/AndroidManifest.xml");
        let app = |f: &Fixture| f.0.join("app/src/main/AndroidManifest.xml");
        let release = |f: &Fixture| f.0.join("app/src/release/AndroidManifest.xml");
        // Pending and missing: only the active tab is saved and the others are named.
        for missing in [false, true] {
            let fixture = Fixture::new("editor save2");
            if missing {
                std::fs::remove_file(crate::manifest::tests::report_of(&fixture, "app", "debug"))
                    .unwrap();
            }
            let mut h = harness(&fixture);
            dirty(&mut h, &feature(&fixture));
            dirty(&mut h, &app(&fixture));
            h.get_by_label("Merged Manifest").click();
            h.step();
            if missing {
                wait_loaded(&mut h);
            } else {
                assert!(h.state().manifest_view.loaded.is_none());
            }
            // Called directly: a key press would run frames and let the pending load finish.
            h.state_mut().save_manifest_inputs();
            h.state_mut().wait_saves();
            assert!(!is_dirty(&h, &app(&fixture)), "missing={missing}");
            assert!(is_dirty(&h, &feature(&fixture)), "missing={missing}");
            let status = &h.state().status;
            assert!(
                status.contains("Not saved")
                    && status.contains("feature/src/main/AndroidManifest.xml"),
                "{status}"
            );
        }
        // A current snapshot saves its contributors and leaves unrelated manifests unsaved.
        let fixture = Fixture::new("editor save3");
        let mut h = harness(&fixture);
        dirty(&mut h, &release(&fixture));
        dirty(&mut h, &feature(&fixture));
        dirty(&mut h, &app(&fixture));
        show_merged(&mut h);
        h.key_press_modifiers(Modifiers::COMMAND, Key::S);
        h.step();
        h.state_mut().wait_saves();
        assert!(!is_dirty(&h, &app(&fixture)));
        assert!(!is_dirty(&h, &feature(&fixture)));
        assert!(is_dirty(&h, &release(&fixture)));
        assert_eq!(h.state().status, "Saved 2 manifests");
        assert!(
            std::fs::read_to_string(feature(&fixture))
                .unwrap()
                .ends_with("<!-- edit -->\n")
        );
    }

    #[test]
    fn a_long_source_list_lays_out_only_the_visible_rows() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor many");
        fixture.make_many_sources(400);
        let mut h = harness(&fixture);
        h.state_mut()
            .open_file(&fixture.0.join("app/src/release/AndroidManifest.xml"), None);
        h.step();
        show_merged(&mut h);
        let total = h
            .state()
            .manifest_view
            .loaded
            .as_ref()
            .unwrap()
            .snapshot
            .result
            .as_ref()
            .unwrap()
            .sources
            .len();
        assert!(total >= 400, "{total}");
        let shown = h.query_all_by_label_contains(":1.0").count();
        assert!(shown > 5 && shown < 100, "{shown} of {total} rows laid out");
    }

    #[test]
    fn the_keymap_decides_which_key_goes_to_the_source() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor keys");
        let mut h = harness(&fixture);
        let app = fixture.0.join("app/src/main/AndroidManifest.xml");
        h.state_mut().open_file(&app, None);
        h.step();
        show_merged(&mut h);
        let tabs = h.state().tabs.len();
        let point = token_position(&h, "android:enabled");
        h.hover_at(point);
        h.step();
        // Eclipse: Command+B is Build, so it must not navigate. F3 does.
        h.key_press_modifiers(Modifiers::COMMAND, Key::B);
        h.step();
        assert_eq!(h.state().tabs.len(), tabs);
        assert!(
            h.state().console.iter().any(|l| l.contains("./gradlew")),
            "Build ran"
        );
        h.state_mut().keymap = crate::keymap::Keymap::AndroidStudio;
        h.hover_at(point);
        h.step();
        h.key_press_modifiers(Modifiers::COMMAND, Key::B);
        settle_nav(&mut h);
        assert_eq!(
            h.state().tabs.len(),
            tabs + 1,
            "Android Studio: Command+B navigates"
        );
    }

    #[test]
    fn a_save_turns_the_links_off_at_once() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor invalidate");
        let mut h = harness(&fixture);
        let app = fixture.0.join("app/src/main/AndroidManifest.xml");
        h.state_mut().open_file(&app, None);
        h.step();
        show_merged(&mut h);
        assert!(h.state().manifest_live().is_some());
        let active = h.state().active;
        h.state_mut().tabs[active].text.push_str("<!-- edit -->\n");
        assert!(h.state_mut().save_tab_at(active, false));
        h.state_mut().wait_saves();
        // No frame has run: the metadata worker has not seen the change yet.
        assert!(h.state().manifest_live().is_none());
    }

    #[test]
    fn a_link_into_a_real_aar_opens_and_is_suppressed_after_the_archive_changes() {
        use std::io::Write as _;
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor archive");
        let archive = fixture.0.join(".gradle/caches/library with space.aar");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        zip.start_file(
            "AndroidManifest.xml",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(include_bytes!(
            "../../tests/fixtures/merged manifest/aar/AndroidManifest.xml"
        ))
        .unwrap();
        zip.finish().unwrap();
        let cache = fixture
            .0
            .join(".gradle/caches/transforms/fixture/transformed/library/AndroidManifest.xml");
        fixture.edit_report("app", "debug", |t| {
            t.replace(&cache.display().to_string(), &archive.display().to_string())
        });
        let mut h = harness(&fixture);
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        show_merged(&mut h);
        let source = {
            let doc = h
                .state()
                .manifest_view
                .loaded
                .as_ref()
                .unwrap()
                .snapshot
                .result
                .as_ref()
                .unwrap();
            doc.link_at(doc.xml.find("<receiver").unwrap())
                .unwrap()
                .sources[0]
                .clone()
        };
        h.state_mut().open_manifest_source(source.clone());
        settle_nav(&mut h);
        let tab = &h.state().tabs[h.state().active];
        assert!(crate::libs::is_archive_path(&tab.path), "{:?}", tab.path);
        assert!(tab.readonly);
        assert!(tab.text[tab.cursor..].starts_with("<receiver"));
        // The archive is replaced: the same link no longer opens anything.
        let tabs = h.state().tabs.len();
        let app = fixture.0.join("app/src/main/AndroidManifest.xml");
        h.state_mut().open_file(&app, None);
        h.step();
        show_merged(&mut h);
        std::fs::File::options()
            .write(true)
            .open(&archive)
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(60))
            .unwrap();
        h.state_mut().open_manifest_source(source);
        settle_nav(&mut h);
        assert_eq!(h.state().tabs.len(), tabs, "the old jump is suppressed");
    }

    #[test]
    fn dropping_the_view_cancels_its_load() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor cancel");
        let mut h = harness(&fixture);
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        h.get_by_label("Merged Manifest").click();
        h.step();
        let cancel = h
            .state()
            .manifest_view
            .pending
            .as_ref()
            .unwrap()
            .cancel
            .clone();
        assert!(!cancel.load(Ordering::Relaxed));
        // A project switch resets the view.
        h.state_mut().manifest_view = Default::default();
        assert!(cancel.load(Ordering::Relaxed));
    }

    #[test]
    fn a_contributor_is_read_on_a_worker_and_opened_when_it_arrives() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor nav");
        let mut h = harness(&fixture);
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        show_merged(&mut h);
        let tabs = h.state().tabs.len();
        let source = {
            let doc = h
                .state()
                .manifest_view
                .loaded
                .as_ref()
                .unwrap()
                .snapshot
                .result
                .as_ref()
                .unwrap();
            doc.link_at(doc.xml.find("android:enabled").unwrap())
                .unwrap()
                .sources[0]
                .clone()
        };
        h.state_mut().open_manifest_source(source);
        assert!(h.state().manifest_view.nav.is_some());
        assert_eq!(
            h.state().tabs.len(),
            tabs,
            "nothing is read on the frame thread"
        );
        settle_nav(&mut h);
        assert_eq!(h.state().tabs.len(), tabs + 1);
    }

    #[test]
    fn a_manifest_that_became_a_symlink_is_not_written() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor symlink");
        let mut h = harness(&fixture);
        let app = fixture.0.join("app/src/main/AndroidManifest.xml");
        h.state_mut().open_file(&app, None);
        h.step();
        let outside = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("droid lite swapped {}", std::process::id()))
            .join("AndroidManifest.xml");
        std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
        let original = "<manifest>\n    <application>\n    </application>\n</manifest>\n";
        std::fs::write(&outside, original).unwrap();
        // The tab opened as an ordinary source. Now the file becomes a link to the outside.
        let active = h.state().active;
        assert!(!h.state().tabs[active].readonly);
        std::fs::remove_file(&app).unwrap();
        std::os::unix::fs::symlink(&outside, &app).unwrap();
        h.state_mut().tabs[active].text.push_str("<!-- edit -->\n");
        assert!(!h.state_mut().save_tab_at(active, false));
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), original);
        // Refactor writes and Activity creation use the same guard.
        assert!(
            !h.state_mut()
                .write_file(&app, "<manifest>changed</manifest>")
        );
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), original);
        let module = fixture.0.join("app");
        h.state_mut().add_to_manifest(
            &module.join("src/main/kotlin/Main.kt"),
            "example.fixture.app",
            "Main",
        );
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), original);
        let _ = std::fs::remove_dir_all(outside.parent().unwrap());
    }

    #[test]
    fn a_failed_save_in_the_batch_is_reported_and_not_counted() {
        use std::os::unix::fs::PermissionsExt;
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor partial");
        let mut h = harness(&fixture);
        let app = fixture.0.join("app/src/main/AndroidManifest.xml");
        let feature = fixture.0.join("feature/src/main/AndroidManifest.xml");
        dirty(&mut h, &feature);
        dirty(&mut h, &app);
        show_merged(&mut h);
        let mut mode = std::fs::metadata(&feature).unwrap().permissions();
        mode.set_mode(0o444);
        std::fs::set_permissions(&feature, mode.clone()).unwrap();
        h.state_mut().save_manifest_inputs();
        h.state_mut().wait_saves();
        mode.set_mode(0o644);
        std::fs::set_permissions(&feature, mode).unwrap();
        assert!(!is_dirty(&h, &app));
        assert!(is_dirty(&h, &feature));
        let status = &h.state().status;
        assert!(
            status.starts_with("Saved 1. Not saved:") && status.contains("feature/src/main"),
            "{status}"
        );
    }

    #[test]
    fn build_in_the_merged_view_runs_the_manifest_task_of_the_selected_variant() {
        use std::os::unix::fs::PermissionsExt;
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor build");
        // A recording Gradle wrapper: it appends its arguments to a log and succeeds.
        let log = fixture.0.join("gradle-args.log");
        let wrapper = fixture.0.join("gradlew");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\necho BUILD DONE\nexit 0\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut h = harness(&fixture);
        let app = fixture.0.join("app/src/main/AndroidManifest.xml");
        h.state_mut().open_file(&app, None);
        h.step();
        show_merged(&mut h);
        h.state_mut().variant = "release".into();
        h.step();
        // Press Build and wait for the wrapper to exit.
        let run = |h: &mut Harness<'static, App>| {
            h.key_press_modifiers(Modifiers::COMMAND, Key::B);
            for _ in 0..500 {
                h.step();
                if h.state().console.iter().any(|l| l == "BUILD DONE") && h.state().gradle.is_none()
                {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("the wrapper did not finish: {:?}", h.state().console);
        };
        let last = || {
            std::fs::read_to_string(&log)
                .unwrap()
                .lines()
                .last()
                .unwrap()
                .to_string()
        };
        run(&mut h);
        assert_eq!(last(), ":app:processReleaseMainManifest --console=plain");
        // A library module runs the library task.
        h.state_mut().open_file(
            &fixture.0.join("feature/src/main/AndroidManifest.xml"),
            None,
        );
        h.step();
        show_merged(&mut h);
        run(&mut h);
        assert_eq!(last(), ":feature:processReleaseManifest --console=plain");
        // Outside the merged view, Build is the normal one.
        h.state_mut().select_merged_manifest(None);
        h.step();
        run(&mut h);
        assert_eq!(last(), ":feature:compileDebugKotlin --console=plain");
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 3);
    }

    #[test]
    fn a_contributor_opened_from_the_merged_view_reopens_with_the_disk_text() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor reopen");
        let mut h = harness(&fixture);
        let feature = fixture.0.join("feature/src/main/AndroidManifest.xml");
        h.state_mut().open_file(&feature, None);
        h.step();
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        show_merged(&mut h);
        // The click reads the feature manifest while its tab is already open.
        let source = {
            let doc = h
                .state()
                .manifest_view
                .loaded
                .as_ref()
                .unwrap()
                .snapshot
                .result
                .as_ref()
                .unwrap();
            doc.link_at(doc.xml.find("android:enabled").unwrap())
                .unwrap()
                .sources[0]
                .clone()
        };
        h.state_mut().open_manifest_source(source);
        settle_nav(&mut h);
        assert_eq!(h.state().tabs[h.state().active].path, feature);
        // Newer text lands on disk; the tab is closed and opened again from Recent.
        let newer = "<manifest>\n<!-- newer -->\n</manifest>\n";
        std::fs::write(&feature, newer).unwrap();
        let active = h.state().active;
        h.state_mut().close_tab(active);
        h.state_mut().open_file(&feature, None);
        h.step();
        let tab = &h.state().tabs[h.state().active];
        assert_eq!(tab.text, newer);
        assert_eq!(tab.saved, newer);
    }

    #[test]
    fn a_click_is_dropped_when_the_variant_changes_before_the_answer() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor ident");
        let mut h = harness(&fixture);
        let app = fixture.0.join("app/src/main/AndroidManifest.xml");
        h.state_mut().open_file(&app, None);
        h.step();
        show_merged(&mut h);
        let tabs = h.state().tabs.len();
        let source = {
            let doc = h
                .state()
                .manifest_view
                .loaded
                .as_ref()
                .unwrap()
                .snapshot
                .result
                .as_ref()
                .unwrap();
            doc.link_at(doc.xml.find("android:enabled").unwrap())
                .unwrap()
                .sources[0]
                .clone()
        };
        h.state_mut().open_manifest_source(source);
        // The selection moves on before the worker's answer is applied.
        h.state_mut().variant = "release".into();
        settle_nav(&mut h);
        wait_loaded(&mut h);
        assert_eq!(h.state().tabs.len(), tabs, "the old click opened nothing");
        assert_eq!(h.state().tabs[h.state().active].path, app);
    }

    #[test]
    fn a_save_during_the_first_load_keeps_the_old_result_from_going_live() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor race");
        let mut h = harness(&fixture);
        let app = fixture.0.join("app/src/main/AndroidManifest.xml");
        h.state_mut().open_file(&app, None);
        h.step();
        h.get_by_label("Merged Manifest").click();
        h.step();
        assert!(
            h.state().manifest_view.pending.is_some() && h.state().manifest_view.loaded.is_none()
        );
        let before = h.state().manifest_view.loads;
        // The editor writes a manifest while the worker is still loading.
        let active = h.state().active;
        h.state_mut().tabs[active].text.push_str("<!-- edit -->\n");
        assert!(h.state_mut().save_tab_at(active, false));
        h.state_mut().wait_saves();
        wait_loaded(&mut h);
        let view = &h.state().manifest_view;
        assert!(
            view.loads > before,
            "the load that began before the save is repeated"
        );
        assert_eq!(view.loaded.as_ref().unwrap().revision, view.revision);
    }

    #[test]
    fn a_library_opened_from_the_merged_view_stays_read_only_when_reopened() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor lib reopen");
        let vendor = fixture.0.join("vendor/lib/extra.xml");
        std::fs::create_dir_all(vendor.parent().unwrap()).unwrap();
        std::fs::write(
            &vendor,
            std::fs::read_to_string(
                fixture.0.join(
                    ".gradle/caches/transforms/fixture/transformed/library/AndroidManifest.xml",
                ),
            )
            .unwrap(),
        )
        .unwrap();
        let cache = fixture
            .0
            .join(".gradle/caches/transforms/fixture/transformed/library/AndroidManifest.xml");
        fixture.edit_report("app", "debug", |t| {
            t.replace(&cache.display().to_string(), &vendor.display().to_string())
        });
        let mut h = harness(&fixture);
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        show_merged(&mut h);
        let point = token_position(&h, "<receiver");
        click(&mut h, point);
        assert_eq!(h.state().tabs[h.state().active].path, vendor);
        assert!(h.state().tabs[h.state().active].readonly);
        let before = std::fs::read(&vendor).unwrap();
        let active = h.state().active;
        h.state_mut().close_tab(active);
        h.state_mut().open_file(&vendor, None);
        h.step();
        let active = h.state().active;
        assert!(
            h.state().tabs[active].readonly,
            "provenance survives a reopen"
        );
        h.state_mut().tabs[active].text.push('!');
        h.key_press_modifiers(Modifiers::COMMAND, Key::S);
        h.step();
        h.state_mut().wait_saves();
        assert_eq!(std::fs::read(&vendor).unwrap(), before);
        assert!(!h.state_mut().write_file(&vendor, "changed"));
        assert_eq!(std::fs::read(&vendor).unwrap(), before);
    }

    #[test]
    fn refactor_commands_leave_the_hidden_source_alone_in_the_merged_view() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor refactor");
        let mut h = harness(&fixture);
        let app = fixture.0.join("app/src/main/AndroidManifest.xml");
        h.state_mut().open_file(&app, None);
        h.step();
        show_merged(&mut h);
        // The hidden buffer holds an expression the extraction can act on, with it selected.
        let active = h.state().active;
        let code = "fun f() {\n    val a = 1 + 2\n}\n";
        let at = code.find("1 + 2").unwrap();
        {
            let tab = &mut h.state_mut().tabs[active];
            tab.text = code.to_string();
            tab.selection = at..at + 5;
            tab.cursor = at;
        }
        h.state_mut().start_extract();
        assert!(h.state().refactor.is_none(), "the menu handler refuses");
        h.state_mut().start_rename();
        assert!(h.state().refactor.is_none());
        // Control: in the ordinary editor the extraction applies.
        h.state_mut().select_merged_manifest(None);
        assert!(h.state_mut().apply_extract(&app, &(at..at + 5), "total"));
        assert_ne!(h.state().tabs[active].text, code);
        h.state_mut().tabs[active].text = code.to_string();
        // A confirmation of a window already open cannot apply to the hidden buffer.
        h.state_mut().select_merged_manifest(Some(app.clone()));
        assert!(!h.state_mut().apply_extract(&app, &(at..at + 5), "total"));
        assert_eq!(h.state().tabs[active].text, code);
    }

    #[test]
    fn an_unreadable_contributor_reports_it_and_opens_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor unreadable");
        let outside = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("droid lite unreadable {}", std::process::id()))
            .join("zzz/src/main/AndroidManifest.xml");
        std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
        std::fs::write(&outside, "<manifest>\n</manifest>\n").unwrap();
        let src = fixture.0.join("feature/src/main/AndroidManifest.xml");
        fixture.edit_report("feature", "debug", |t| {
            t.replace(&src.display().to_string(), &outside.display().to_string())
        });
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o000)).unwrap();
        let mut h = harness(&fixture);
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        show_merged(&mut h);
        let tabs = h.state().tabs.len();
        let source = {
            let doc = h
                .state()
                .manifest_view
                .loaded
                .as_ref()
                .unwrap()
                .snapshot
                .result
                .as_ref()
                .unwrap();
            doc.link_at(doc.xml.find("android:enabled").unwrap())
                .unwrap()
                .sources[0]
                .clone()
        };
        h.state_mut().open_manifest_source(source);
        settle_nav(&mut h);
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(h.state().tabs.len(), tabs);
        assert!(
            h.state().status.starts_with("Cannot read"),
            "{}",
            h.state().status
        );
        let _ = std::fs::remove_dir_all(outside.ancestors().nth(4).unwrap());
    }

    #[test]
    fn a_stability_scan_does_not_reload_the_merged_manifest() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor gens");
        let mut h = harness(&fixture);
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        show_merged(&mut h);
        let loads = h.state().manifest_view.loads;
        // The stability worker bumps `outputs_gen` after a build; the manifest has its own count.
        h.state_mut().outputs_gen += 1;
        for _ in 0..5 {
            h.step();
        }
        assert_eq!(h.state().manifest_view.loads, loads);
        h.state_mut().manifest_gen += 1;
        wait_loaded(&mut h);
        assert_eq!(h.state().manifest_view.loads, loads + 1);
    }

    #[test]
    fn a_late_navigation_answer_is_dropped_after_the_snapshot_is_replaced() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor late");
        let mut h = harness(&fixture);
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        show_merged(&mut h);
        let tabs = h.state().tabs.len();
        let source = {
            let doc = h
                .state()
                .manifest_view
                .loaded
                .as_ref()
                .unwrap()
                .snapshot
                .result
                .as_ref()
                .unwrap();
            doc.link_at(doc.xml.find("android:enabled").unwrap())
                .unwrap()
                .sources[0]
                .clone()
        };
        h.state_mut().open_manifest_source(source);
        // The metadata check replaced the snapshot with an equal one (same module, variant,
        // build and revision) before the answer arrived.
        h.state_mut().manifest_view.loaded.as_mut().unwrap().id += 1000;
        settle_nav(&mut h);
        assert_eq!(h.state().tabs.len(), tabs);
    }

    #[test]
    fn save_rejects_a_dangling_outside_symlink_but_recreates_a_deleted_source() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor dangling");
        let mut h = harness(&fixture);
        let app = fixture.0.join("app/src/main/AndroidManifest.xml");
        h.state_mut().open_file(&app, None);
        h.step();
        let active = h.state().active;
        let outside_dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("droid lite dangling {}", std::process::id()));
        std::fs::create_dir_all(&outside_dir).unwrap();
        let target = outside_dir.join("missing.xml");
        std::fs::remove_file(&app).unwrap();
        std::os::unix::fs::symlink(&target, &app).unwrap();
        h.state_mut().tabs[active].text.push_str("<!-- edit -->\n");
        assert!(!h.state_mut().save_tab_at(active, false));
        assert!(!target.exists(), "nothing was created outside the project");
        // An ordinary deleted source file is recreated by Save.
        std::fs::remove_file(&app).unwrap();
        assert!(h.state_mut().save_tab_at(active, false));
        h.state_mut().wait_saves();
        assert!(app.is_file() && !app.is_symlink());
        let _ = std::fs::remove_dir_all(&outside_dir);
    }

    #[test]
    fn merged_save_writes_a_tracked_manifest_with_a_custom_name() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor custom name");
        let custom = fixture.0.join("feature/src/main/FeatureManifest.xml");
        std::fs::copy(
            fixture.0.join("feature/src/main/AndroidManifest.xml"),
            &custom,
        )
        .unwrap();
        let original = fixture.0.join("feature/src/main/AndroidManifest.xml");
        fixture.edit_report("feature", "debug", |t| {
            t.replace(
                &original.display().to_string(),
                &custom.display().to_string(),
            )
        });
        let mut h = harness(&fixture);
        dirty(&mut h, &custom);
        dirty(&mut h, &fixture.0.join("app/src/main/AndroidManifest.xml"));
        show_merged(&mut h);
        assert!(
            h.state()
                .manifest_view
                .loaded
                .as_ref()
                .unwrap()
                .snapshot
                .uses(&custom)
        );
        h.key_press_modifiers(Modifiers::COMMAND, Key::S);
        h.step();
        h.state_mut().wait_saves();
        assert!(!is_dirty(&h, &custom), "{}", h.state().status);
        assert!(
            std::fs::read_to_string(&custom)
                .unwrap()
                .ends_with("<!-- edit -->\n")
        );
    }

    #[test]
    fn a_module_without_a_source_manifest_opens_its_merged_view_from_its_build_script() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor nosrc");
        let mut h = harness(&fixture);
        h.state_mut()
            .open_file(&fixture.0.join("nosrc/build.gradle"), None);
        h.step();
        show_merged(&mut h);
        let loaded = h.state().manifest_view.loaded.as_ref().unwrap();
        assert!(loaded.module.ends_with("nosrc"));
        let doc = loaded
            .snapshot
            .result
            .as_ref()
            .expect("the module's own outputs load");
        let at = doc
            .xml
            .find("<uses-permission android:name=\"example.permission.NOSRC")
            .unwrap();
        let sources = &doc.link_at(at).unwrap().sources;
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].kind, Kind::Generated);
        assert_eq!(sources[0].position, None, "nothing to jump to");
    }

    #[test]
    fn a_direct_jump_skips_a_positionless_first_contributor() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor skip");
        let app_src = fixture.0.join("app/src/main/AndroidManifest.xml");
        let cache = fixture
            .0
            .join(".gradle/caches/transforms/fixture/transformed/library/AndroidManifest.xml");
        fixture.edit_report("app", "debug", |t| {
            t.replace(
                "uses-permission#android.permission.READ_PHONE_STATE\n",
                &format!(
                    "uses-permission#android.permission.READ_PHONE_STATE\nINJECTED from {}\nADDED from [example.fixture:library:1.0] {}:3:9-78\n",
                    app_src.display(),
                    cache.display()
                ),
            )
        });
        let mut h = harness(&fixture);
        h.state_mut().open_file(&app_src, None);
        h.step();
        show_merged(&mut h);
        let tabs = h.state().tabs.len();
        let at = h
            .state()
            .manifest_view
            .loaded
            .as_ref()
            .unwrap()
            .snapshot
            .result
            .as_ref()
            .unwrap()
            .xml
            .find("<uses-permission android:name=\"android.permission.READ_PHONE_STATE")
            .unwrap();
        h.state_mut().manifest_view.loaded.as_mut().unwrap().hovered = Some(at);
        assert!(h.state_mut().goto_manifest_source());
        settle_nav(&mut h);
        assert_eq!(h.state().tabs.len(), tabs + 1);
        assert_eq!(h.state().tabs[h.state().active].path, cache);
    }

    #[test]
    fn local_history_cannot_dirty_a_read_only_contributor() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor history");
        let vendor = fixture.0.join("vendor/lib/extra.xml");
        std::fs::create_dir_all(vendor.parent().unwrap()).unwrap();
        let cache = fixture
            .0
            .join(".gradle/caches/transforms/fixture/transformed/library/AndroidManifest.xml");
        std::fs::copy(&cache, &vendor).unwrap();
        fixture.edit_report("app", "debug", |t| {
            t.replace(&cache.display().to_string(), &vendor.display().to_string())
        });
        let mut h = harness(&fixture);
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        show_merged(&mut h);
        let point = token_position(&h, "<receiver");
        click(&mut h, point);
        assert!(h.state().tabs[h.state().active].readonly);
        super::super::comfort::record_history(&vendor).unwrap();
        std::fs::write(&vendor, "<manifest />\n").unwrap();
        super::super::comfort::record_history(&vendor).unwrap();
        h.state_mut().history_for = Some(vendor.clone());
        h.step();
        h.step();
        // Click each Restore on its own frame and check after every one.
        let count = h.get_all_by_label("Restore").count();
        assert!(count >= 1);
        for i in 0..count {
            h.get_all_by_label("Restore").nth(i).unwrap().click();
            h.step();
            h.step();
            let tab = &h.state().tabs[h.state().active];
            assert!(
                !tab.dirty(),
                "Restore {i} dirtied the buffer: {:?}",
                tab.text
            );
        }
        let tab = &h.state().tabs[h.state().active];
        // A restore would put the older text in the buffer, unsaved.
        assert!(!tab.dirty(), "{:?}", tab.text);
        assert_eq!(tab.text, std::fs::read_to_string(&vendor).unwrap());
    }

    #[test]
    fn a_save_with_an_unknown_or_stale_snapshot_names_or_saves_custom_manifests() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor save unknown");
        let custom = fixture.0.join("feature/src/main/FeatureManifest.xml");
        std::fs::copy(
            fixture.0.join("feature/src/main/AndroidManifest.xml"),
            &custom,
        )
        .unwrap();
        let original = fixture.0.join("feature/src/main/AndroidManifest.xml");
        fixture.edit_report("feature", "debug", |t| {
            t.replace(
                &original.display().to_string(),
                &custom.display().to_string(),
            )
        });
        let mut h = harness(&fixture);
        dirty(&mut h, &custom);
        dirty(&mut h, &fixture.0.join("app/src/main/AndroidManifest.xml"));
        h.get_by_label("Merged Manifest").click();
        h.step();
        // The first load is pending: the membership is unknown, so the custom file is named.
        h.state_mut().save_manifest_inputs();
        h.state_mut().wait_saves();
        assert!(
            h.state().status.contains("FeatureManifest.xml"),
            "{}",
            h.state().status
        );
        assert!(is_dirty(&h, &custom));
        // After a load whose links went stale, the known membership still saves it.
        wait_loaded(&mut h);
        h.state_mut().manifest_view.loaded.as_mut().unwrap().stale = true;
        h.state_mut().save_manifest_inputs();
        h.state_mut().wait_saves();
        assert!(!is_dirty(&h, &custom), "{}", h.state().status);
    }

    #[test]
    fn a_differently_named_alias_of_a_generated_manifest_is_not_written() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor alias");
        let generated = fixture
            .0
            .join("feature/build/intermediates/packaged_manifests/debug/AndroidManifest.xml");
        std::fs::create_dir_all(generated.parent().unwrap()).unwrap();
        std::fs::write(&generated, "<manifest />\n").unwrap();
        let alias = fixture.0.join("app/copied.xml");
        std::os::unix::fs::symlink(&generated, &alias).unwrap();
        let mut h = harness(&fixture);
        h.state_mut().open_file(&alias, None);
        h.step();
        let active = h.state().active;
        assert!(h.state().tabs[active].readonly, "the alias opens read-only");
        h.state_mut().tabs[active].readonly = false;
        h.state_mut().tabs[active].text.push('!');
        assert!(!h.state_mut().save_tab_at(active, false));
        assert_eq!(
            std::fs::read_to_string(&generated).unwrap(),
            "<manifest />\n"
        );
    }

    #[test]
    fn library_provenance_survives_a_restart() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor restart");
        let vendor = fixture.0.join("vendor/lib/extra.xml");
        std::fs::create_dir_all(vendor.parent().unwrap()).unwrap();
        let cache = fixture
            .0
            .join(".gradle/caches/transforms/fixture/transformed/library/AndroidManifest.xml");
        std::fs::copy(&cache, &vendor).unwrap();
        fixture.edit_report("app", "debug", |t| {
            t.replace(&cache.display().to_string(), &vendor.display().to_string())
        });
        {
            let mut h = harness(&fixture);
            h.state_mut()
                .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
            h.step();
            show_merged(&mut h);
            let point = token_position(&h, "<receiver");
            click(&mut h, point);
            assert_eq!(h.state().tabs[h.state().active].path, vendor);
        }
        // A new session of the same project: the file opens read-only without any link click.
        let mut h = harness(&fixture);
        h.state_mut().open_file(&vendor, None);
        h.step();
        assert!(h.state().tabs[h.state().active].readonly);
    }

    #[test]
    fn a_quick_fix_popup_cannot_edit_a_read_only_view_or_another_buffer() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor quickfix");
        let mut h = harness(&fixture);
        let app = fixture.0.join("app/src/main/AndroidManifest.xml");
        h.state_mut().open_file(&app, None);
        h.step();
        let active = h.state().active;
        let before = h.state().tabs[active].text.clone();
        let popup = |rev: u64| assist::FixPopup {
            fixes: vec![crate::android_kit::Fix {
                label: "x".into(),
                edits: vec![(0..0, "X".into())],
                imports: vec![],
                string: None,
            }],
            selected: 0,
            pos: egui::pos2(0.0, 0.0),
            frame: 0,
            origin: app.clone(),
            rev,
        };
        let rev = h.state().tabs[active].rev;
        // A popup from an older buffer revision is refused in the ordinary editor.
        let stale = popup(rev + 5);
        h.state_mut().apply_fix_for(&stale, 0);
        assert_eq!(h.state().tabs[active].text, before);
        // Switching to the merged view clears the popup, and a kept one cannot apply there.
        h.state_mut().fix_popup = Some(popup(rev));
        h.state_mut().select_merged_manifest(Some(app.clone()));
        assert!(h.state().fix_popup.is_none());
        let kept = popup(rev);
        h.state_mut().apply_fix_for(&kept, 0);
        assert_eq!(h.state().tabs[active].text, before);
        // Control: the matching popup in the ordinary editor does apply.
        h.state_mut().select_merged_manifest(None);
        h.state_mut().apply_fix_for(&kept, 0);
        assert_ne!(h.state().tabs[active].text, before);
    }

    #[test]
    fn leaving_and_returning_ends_a_pending_click() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor leave");
        let mut h = harness(&fixture);
        let app = fixture.0.join("app/src/main/AndroidManifest.xml");
        h.state_mut().open_file(&app, None);
        h.step();
        show_merged(&mut h);
        let tabs = h.state().tabs.len();
        let source = {
            let doc = h
                .state()
                .manifest_view
                .loaded
                .as_ref()
                .unwrap()
                .snapshot
                .result
                .as_ref()
                .unwrap();
            doc.link_at(doc.xml.find("android:enabled").unwrap())
                .unwrap()
                .sources[0]
                .clone()
        };
        h.state_mut().open_manifest_source(source);
        h.state_mut().select_merged_manifest(None);
        h.state_mut().select_merged_manifest(Some(app));
        settle_nav(&mut h);
        assert_eq!(h.state().tabs.len(), tabs);
    }

    #[test]
    fn a_library_only_project_offers_its_variants_for_the_merged_view() {
        let _config = super::super::e2e::config_guard();
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("droid lite libonly {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("lib/src/main")).unwrap();
        std::fs::write(root.join("settings.gradle"), "include ':lib'\n").unwrap();
        std::fs::write(
            root.join("lib/build.gradle"),
            "plugins { id 'com.android.library' }\nandroid { buildTypes { release { } } }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("lib/src/main/AndroidManifest.xml"),
            "<manifest />\n",
        )
        .unwrap();
        let mut h = Harness::builder().with_size([1440.0, 900.0]).build_eframe({
            let root = root.clone();
            move |cc| App::new(cc, Some(root))
        });
        for _ in 0..300 {
            h.step();
            if h.state().project.is_some() && !h.state().variants.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let variants = h.state().variants.clone();
        let _ = std::fs::remove_dir_all(&root);
        assert!(variants.contains(&"release".to_string()), "{variants:?}");
    }

    fn open_source_of(h: &mut Harness<'static, App>, token: &str) {
        let source = {
            let doc = h
                .state()
                .manifest_view
                .loaded
                .as_ref()
                .unwrap()
                .snapshot
                .result
                .as_ref()
                .unwrap();
            doc.link_at(doc.xml.find(token).unwrap()).unwrap().sources[0].clone()
        };
        h.state_mut().open_manifest_source(source);
        settle_nav(h);
    }

    #[test]
    fn merged_save_skips_a_tab_with_a_disk_conflict() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor conflict");
        let feature = fixture.0.join("feature/src/main/AndroidManifest.xml");
        let mut h = harness(&fixture);
        dirty(&mut h, &feature);
        dirty(&mut h, &fixture.0.join("app/src/main/AndroidManifest.xml"));
        show_merged(&mut h);
        let tab = h
            .state()
            .tabs
            .iter()
            .position(|t| t.path == feature)
            .unwrap();
        h.state_mut().tabs[tab].disk_changed = true;
        let disk = std::fs::read(&feature).unwrap();
        let buffer = h.state().tabs[tab].text.clone();
        h.state_mut().save_manifest_inputs();
        h.state_mut().wait_saves();
        assert_eq!(
            std::fs::read(&feature).unwrap(),
            disk,
            "the disk edit is kept"
        );
        assert_eq!(h.state().tabs[tab].text, buffer, "the buffer is kept");
        assert!(
            h.state().status.contains("changed on disk")
                && h.state().status.contains("feature/src/main"),
            "{}",
            h.state().status
        );
    }

    #[test]
    fn an_incomplete_snapshot_reports_dirty_configured_manifests() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor incomplete");
        let entry = fixture.0.join("feature/src/main/entry.xml");
        std::fs::copy(
            fixture.0.join("feature/src/main/AndroidManifest.xml"),
            &entry,
        )
        .unwrap();
        let mut h = harness(&fixture);
        dirty(&mut h, &entry);
        dirty(&mut h, &fixture.0.join("app/src/main/AndroidManifest.xml"));
        show_merged(&mut h);
        // A load that stopped early at Stale has not read every dependency.
        let snapshot = &mut h
            .state_mut()
            .manifest_view
            .loaded
            .as_mut()
            .unwrap()
            .snapshot;
        snapshot.result = Err(Unavailable::Stale);
        snapshot.complete = false;
        h.state_mut().save_manifest_inputs();
        h.state_mut().wait_saves();
        assert!(
            h.state().status.contains("entry.xml"),
            "{}",
            h.state().status
        );
        assert!(is_dirty(&h, &entry));
    }

    #[test]
    fn read_only_provenance_is_kept_per_project() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor scope");
        let vendor = fixture.0.join("vendor/lib/extra.xml");
        std::fs::create_dir_all(vendor.parent().unwrap()).unwrap();
        let cache = fixture
            .0
            .join(".gradle/caches/transforms/fixture/transformed/library/AndroidManifest.xml");
        std::fs::copy(&cache, &vendor).unwrap();
        fixture.edit_report("app", "debug", |t| {
            t.replace(&cache.display().to_string(), &vendor.display().to_string())
        });
        let mut h = harness(&fixture);
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        show_merged(&mut h);
        let point = token_position(&h, "<receiver");
        click(&mut h, point);
        let mine = readonly_setting(&fixture.0);
        for _ in 0..300 {
            if load_setting(&mine).is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(load_setting(&mine).is_some_and(|t| t.contains("extra.xml")));
        assert!(load_setting(&readonly_setting(Path::new("/some/other/project"))).is_none());
    }

    #[test]
    fn a_library_view_uses_its_own_variant_and_task() {
        use std::os::unix::fs::PermissionsExt;
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor lib variant");
        // A flavored app with a catalog plugin alias, and the unflavored library `:feature`.
        std::fs::write(
            fixture.0.join("app/build.gradle"),
            "plugins { alias(libs.plugins.androidApplication) }\nandroid { flavorDimensions 'tier'\n productFlavors { free { dimension 'tier' } } }\n",
        )
        .unwrap();
        let log = fixture.0.join("gradle-args.log");
        let wrapper = fixture.0.join("gradlew");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\necho DONE\nexit 0\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut h = harness(&fixture);
        h.state_mut().variant = "freeDebug".into();
        h.state_mut().open_file(
            &fixture.0.join("feature/src/main/AndroidManifest.xml"),
            None,
        );
        h.step();
        show_merged(&mut h);
        assert_eq!(
            h.state().merged_variant(),
            "debug",
            "the library has no free flavor"
        );
        assert_eq!(
            h.state().selected_module_variants(),
            vec!["debug".to_string(), "release".to_string()]
        );
        h.key_press_modifiers(Modifiers::COMMAND, Key::B);
        for _ in 0..500 {
            h.step();
            if h.state().console.iter().any(|l| l == "DONE") && h.state().gradle.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            std::fs::read_to_string(&log)
                .unwrap()
                .lines()
                .last()
                .unwrap(),
            ":feature:processDebugManifest --console=plain"
        );
        // The app itself (catalog plugin alias, flavored) takes the application task.
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        show_merged(&mut h);
        h.key_press_modifiers(Modifiers::COMMAND, Key::B);
        for _ in 0..500 {
            h.step();
            if std::fs::read_to_string(&log).unwrap().lines().count() == 2
                && h.state().gradle.is_none()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            std::fs::read_to_string(&log)
                .unwrap()
                .lines()
                .last()
                .unwrap(),
            ":app:processFreeDebugMainManifest --console=plain"
        );
        assert!(crate::device::is_app_plugin(
            "alias(libs.plugins.androidApplication)"
        ));
    }

    #[test]
    fn a_load_for_a_superseded_view_is_cancelled() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor supersede");
        let mut h = harness(&fixture);
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        h.get_by_label("Merged Manifest").click();
        h.step();
        let cancel = h
            .state()
            .manifest_view
            .pending
            .as_ref()
            .unwrap()
            .cancel
            .clone();
        // The build moved on while the first load was running.
        h.state_mut().manifest_gen += 1;
        h.step();
        assert!(
            cancel.load(Ordering::Relaxed),
            "the obsolete worker was told to stop"
        );
    }

    /// A fixture whose feature manifest is a file outside the project (the watcher cannot see it).
    fn outside_feature(fixture: &Fixture, name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("droid lite {name} {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("AndroidManifest.xml");
        let src = fixture.0.join("feature/src/main/AndroidManifest.xml");
        std::fs::copy(&src, &file).unwrap();
        fixture.edit_report("feature", "debug", |t| {
            t.replace(&src.display().to_string(), &file.display().to_string())
        });
        file
    }

    /// Changes a file's text and keeps its time, so the merge still validates it.
    fn change_text(file: &Path, text: &str) {
        let before = std::fs::metadata(file).unwrap().modified().unwrap();
        std::fs::write(file, text).unwrap();
        std::fs::File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(before)
            .unwrap();
    }

    #[test]
    fn a_second_jump_refreshes_a_clean_open_tab() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor refresh");
        let outside = outside_feature(&fixture, "refresh");
        let mut h = harness(&fixture);
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        show_merged(&mut h);
        open_source_of(&mut h, "android:enabled");
        assert_eq!(h.state().tabs[h.state().active].path, outside);
        let newer = std::fs::read_to_string(&outside)
            .unwrap()
            .replace("Feature", "Newer");
        change_text(&outside, &newer);
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        show_merged(&mut h);
        open_source_of(&mut h, "android:enabled");
        let tab = &h.state().tabs[h.state().active];
        assert_eq!(tab.path, outside);
        assert_eq!(tab.text, newer, "the clean tab took the text the jump read");
        let _ = std::fs::remove_dir_all(outside.parent().unwrap());
    }

    #[test]
    fn a_second_jump_keeps_a_dirty_open_tab_and_flags_the_conflict() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor refresh dirty");
        let outside = outside_feature(&fixture, "refresh dirty");
        let mut h = harness(&fixture);
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        show_merged(&mut h);
        open_source_of(&mut h, "android:enabled");
        let tab = h.state().active;
        h.state_mut().tabs[tab].text.push_str("<!-- mine -->\n");
        let mine = h.state().tabs[tab].text.clone();
        change_text(&outside, "<manifest>\n<!-- theirs -->\n</manifest>\n");
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        show_merged(&mut h);
        open_source_of(&mut h, "android:enabled");
        let t = &h.state().tabs[tab];
        assert_eq!(t.text, mine, "the unsaved edits are kept");
        assert!(t.disk_changed, "the conflict is flagged");
        assert!(
            h.state().status.contains("changed on disk"),
            "{}",
            h.state().status
        );
        let _ = std::fs::remove_dir_all(outside.parent().unwrap());
    }

    #[test]
    fn a_dynamic_feature_takes_the_main_manifest_task() {
        use std::os::unix::fs::PermissionsExt;
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor dynamic");
        std::fs::write(
            fixture.0.join("feature/build.gradle"),
            "plugins { id 'com.android.dynamic-feature' }\nandroid { namespace 'example.fixture.feature' }\n",
        )
        .unwrap();
        let log = fixture.0.join("gradle-args.log");
        let wrapper = fixture.0.join("gradlew");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\necho DONE\nexit 0\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut h = harness(&fixture);
        h.state_mut().open_file(
            &fixture.0.join("feature/src/main/AndroidManifest.xml"),
            None,
        );
        h.step();
        show_merged(&mut h);
        h.key_press_modifiers(Modifiers::COMMAND, Key::B);
        for _ in 0..500 {
            h.step();
            if h.state().console.iter().any(|l| l == "DONE") && h.state().gradle.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            std::fs::read_to_string(&log)
                .unwrap()
                .lines()
                .last()
                .unwrap(),
            ":feature:processDebugMainManifest --console=plain"
        );
    }

    #[test]
    fn the_merged_view_picks_its_variant_per_module_and_leaves_run_app_alone() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor per module");
        std::fs::write(
            fixture.0.join("app/build.gradle"),
            "plugins { id 'com.android.application' }\nandroid { flavorDimensions 'tier'\n productFlavors { free { dimension 'tier' } } }\n",
        )
        .unwrap();
        let mut h = harness(&fixture);
        h.state_mut().variant = "freeDebug".into();
        h.state_mut().open_file(
            &fixture.0.join("feature/src/main/AndroidManifest.xml"),
            None,
        );
        h.step();
        h.state_mut().pick_merged_variant("release".into());
        assert_eq!(h.state().merged_variant(), "release");
        assert_eq!(
            h.state().variant,
            "freeDebug",
            "Run App keeps the app's variant"
        );
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        assert_eq!(
            h.state().merged_variant(),
            "freeDebug",
            "the app view is not affected"
        );
    }

    #[test]
    fn autosave_and_save_stop_at_a_disk_conflict_until_keep_mine() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor autosave");
        let feature = fixture.0.join("feature/src/main/AndroidManifest.xml");
        let mut h = harness(&fixture);
        dirty(&mut h, &feature);
        let tab = h.state().active;
        h.state_mut().tabs[tab].disk_changed = true;
        let disk = std::fs::read(&feature).unwrap();
        h.state_mut().autosave();
        assert_eq!(
            std::fs::read(&feature).unwrap(),
            disk,
            "autosave keeps the disk edit"
        );
        assert!(!h.state_mut().save_tab_at(tab, false));
        assert!(
            h.state().status.contains("Keep mine"),
            "{}",
            h.state().status
        );
        // Keep mine (the banner button) clears the conflict: the next save writes.
        h.state_mut().tabs[tab].disk_changed = false;
        assert!(h.state_mut().save_tab_at(tab, false));
        h.state_mut().wait_saves();
        assert_ne!(std::fs::read(&feature).unwrap(), disk);
    }

    #[test]
    fn merged_save_never_writes_a_build_script() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor script save");
        let script = fixture.0.join("feature/build.gradle");
        let mut h = harness(&fixture);
        dirty_text(&mut h, &script, "// edit\n");
        dirty(&mut h, &fixture.0.join("app/src/main/AndroidManifest.xml"));
        show_merged(&mut h);
        let disk = std::fs::read(&script).unwrap();
        h.state_mut().save_manifest_inputs();
        h.state_mut().wait_saves();
        assert_eq!(
            std::fs::read(&script).unwrap(),
            disk,
            "a script is not part of the manifest batch"
        );
    }

    #[test]
    fn merged_save_from_a_nosrc_build_tab_keeps_the_script_unsaved() {
        // mm9 #4: the active tab is the script the view was opened from
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor nosrc script save");
        let script = fixture.0.join("nosrc/build.gradle");
        let mut h = harness(&fixture);
        dirty_text(&mut h, &script, "// edit\n");
        show_merged(&mut h);
        let disk = std::fs::read(&script).unwrap();
        h.state_mut().save_manifest_inputs();
        h.state_mut().wait_saves();
        assert_eq!(std::fs::read(&script).unwrap(), disk, "the script is not written");
        assert!(is_dirty(&h, &script), "its edits stay");
        assert!(
            h.state().status.contains("Not saved, a build script"),
            "{}",
            h.state().status
        );
    }

    #[test]
    fn closing_the_source_tab_clears_the_merged_view_and_drops_its_load() {
        // mm9 #6: both exits that drop a tab (⌘W, and a checkout closing a tab whose file left)
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor close load");
        let manifest = fixture.0.join("app/src/main/AndroidManifest.xml");
        let mut h = harness(&fixture);
        for close in [0, 1] {
            h.state_mut().open_file(&manifest, None);
            h.step();
            h.get_by_label("Merged Manifest").click();
            h.step();
            let cancel = h
                .state()
                .manifest_view
                .pending
                .as_ref()
                .expect("a load runs")
                .cancel
                .clone();
            if close == 0 {
                let i = h.state().active;
                h.state_mut().close_tab(i);
            } else {
                let kept = std::fs::read(&manifest).unwrap();
                std::fs::remove_file(&manifest).unwrap();
                h.state_mut().close_gone_tabs();
                std::fs::write(&manifest, kept).unwrap();
            }
            assert!(
                h.state().tabs.iter().all(|t| t.path != manifest),
                "exit {close}: the tab closed"
            );
            assert!(cancel.load(Ordering::Relaxed), "exit {close}: the load is cancelled");
            let view = &h.state().manifest_view;
            assert!(view.pending.is_none() && view.selected.is_none(), "exit {close}");
        }
    }

    #[test]
    fn opening_the_merged_view_reads_no_setting_on_the_frame_thread() {
        // mm9 #5: the script hashes come with the load's worker
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor first open");
        let mut h = harness(&fixture);
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        h.get_by_label("Merged Manifest").click();
        h.step();
        assert!(h.state().manifest_view.pending.is_some(), "the load started");
        assert!(
            h.state().manifest_view.script_hashes.is_none(),
            "the saved hashes are not read on the frame thread"
        );
        wait_loaded(&mut h);
        assert!(h.state().manifest_view.script_hashes.is_some(), "they came with the load");
    }

    #[test]
    fn module_facts_are_read_on_a_worker_and_kept() {
        // mm9 #5: variants and the no-manifest check never read the disk on the frame thread
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut facts: Facts<std::thread::ThreadId> = Facts::default();
        let dir = Path::new("/m");
        let read = |r: Arc<std::sync::atomic::AtomicUsize>| {
            move || {
                r.fetch_add(1, Ordering::SeqCst);
                std::thread::current().id()
            }
        };
        assert_eq!(facts.get(dir, None, read(reads.clone())), None, "none before it is read");
        let mut got = None;
        for _ in 0..500 {
            got = facts.get(dir, None, read(reads.clone()));
            if got.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let got = got.expect("the worker answered");
        assert_ne!(got, std::thread::current().id(), "read on another thread");
        assert_eq!(facts.get(dir, None, read(reads.clone())), Some(got), "kept");
        assert_eq!(reads.load(Ordering::SeqCst), 1, "read once while fresh");
    }

    #[test]
    fn leaving_the_merged_view_cancels_its_load() {
        let _config = super::super::e2e::config_guard();
        let fixture = Fixture::new("editor leave load");
        let mut h = harness(&fixture);
        h.state_mut()
            .open_file(&fixture.0.join("app/src/main/AndroidManifest.xml"), None);
        h.step();
        h.get_by_label("Merged Manifest").click();
        h.step();
        let cancel = h
            .state()
            .manifest_view
            .pending
            .as_ref()
            .unwrap()
            .cancel
            .clone();
        h.state_mut().select_merged_manifest(None);
        assert!(cancel.load(Ordering::Relaxed));
        assert!(h.state().manifest_view.pending.is_none());
    }
}
