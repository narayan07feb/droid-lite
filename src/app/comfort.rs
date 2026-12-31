//! Daily comfort: settings, session restore, local history, auto-save.

use super::{App, config_dir, hash};
use crate::theme;
use egui::RichText;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// User settings, stored as `settings.json` in the config folder.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Settings {
    pub font_size: f32,
    pub light: bool,
    pub autosave: bool,
    /// ⌘S also formats a Kotlin file with the project's ktlint. Off by default: it can change many lines.
    pub format_on_save: bool,
    /// Start kotlin-lsp. Off by default: it runs a Gradle sync of the project as it starts.
    pub lsp: bool,
    /// Limit that sync to the picked build variant: every variant costs like a full build.
    pub lsp_one_variant: bool,
    pub lsp_heap: String,
    /// Find usages filters (see `usage_filter`).
    pub hide_tests: bool,
    pub hide_imports: bool,
    pub hide_xml: bool,
    pub usage_path: String,
    /// Find in Files matches letter case. Off by default, as in Android Studio.
    pub find_case: bool,
    /// The base PR or branch picked for a branch, keyed by `<project root>\t<branch>`.
    pub pr_bases: std::collections::BTreeMap<String, String>,
    /// Bottom panel height, left and right panel widths; changed only by dragging a panel edge.
    pub panels: [f32; 3],
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            font_size: 13.0,
            light: false,
            autosave: true,
            format_on_save: false,
            lsp: false,
            lsp_one_variant: true,
            lsp_heap: "2g".into(),
            hide_tests: false,
            hide_imports: false,
            hide_xml: false,
            usage_path: String::new(),
            find_case: false,
            pr_bases: Default::default(),
            panels: [160.0, 260.0, 340.0],
        }
    }
}

impl Settings {
    pub fn load() -> Settings {
        let d = Settings::default();
        let Some(v) = config_dir()
            .and_then(|c| std::fs::read_to_string(c.join("settings.json")).ok())
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        else {
            return d;
        };
        Settings {
            font_size: v["font_size"].as_f64().map_or(d.font_size, |f| f as f32),
            light: v["light"].as_bool().unwrap_or(d.light),
            autosave: v["autosave"].as_bool().unwrap_or(d.autosave),
            format_on_save: v["format_on_save"].as_bool().unwrap_or(d.format_on_save),
            lsp: v["lsp"].as_bool().unwrap_or(d.lsp),
            lsp_one_variant: v["lsp_one_variant"].as_bool().unwrap_or(d.lsp_one_variant),
            lsp_heap: v["lsp_heap"].as_str().map_or(d.lsp_heap, String::from),
            hide_tests: v["hide_tests"].as_bool().unwrap_or(d.hide_tests),
            hide_imports: v["hide_imports"].as_bool().unwrap_or(d.hide_imports),
            hide_xml: v["hide_xml"].as_bool().unwrap_or(d.hide_xml),
            usage_path: v["usage_path"].as_str().map_or(d.usage_path, String::from),
            find_case: v["find_case"].as_bool().unwrap_or(d.find_case),
            pr_bases: v["pr_bases"]
                .as_object()
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                        .collect()
                })
                .unwrap_or_default(),
            panels: match v["panels"].as_array().map(|a| a.iter().map(Value::as_f64).collect::<Vec<_>>()).as_deref() {
                Some(&[Some(b), Some(l), Some(r)]) if [b, l, r].iter().all(|x| (1.0..1e4).contains(x)) => [b as f32, l as f32, r as f32],
                _ => d.panels,
            },
        }
    }

    pub fn save(&self) {
        if let Some(c) = config_dir() {
            let _ = std::fs::create_dir_all(&c);
            let v = json!({ "font_size": self.font_size, "light": self.light, "autosave": self.autosave, "format_on_save": self.format_on_save, "lsp": self.lsp, "lsp_one_variant": self.lsp_one_variant, "lsp_heap": self.lsp_heap,
                "hide_tests": self.hide_tests, "hide_imports": self.hide_imports, "hide_xml": self.hide_xml, "usage_path": self.usage_path, "find_case": self.find_case, "pr_bases": self.pr_bases, "panels": self.panels });
            let _ = std::fs::write(
                c.join("settings.json"),
                serde_json::to_string_pretty(&v).unwrap_or_default(),
            );
        }
    }

    /// Applies what can change while running: theme and font size.
    pub fn apply(&self, ctx: &egui::Context) {
        theme::set_light(self.light);
        theme::set_font_size(self.font_size);
        ctx.set_visuals(theme::visuals());
    }
}

fn session_file(root: &Path) -> Option<PathBuf> {
    Some(
        config_dir()?
            .join("sessions")
            .join(format!("{:016x}.json", hash(&root.to_string_lossy()))),
    )
}

/// One history version on disk: when it was saved, and its file.
pub(super) struct Version {
    pub time: u64,
    pub file: PathBuf,
}

const HISTORY_KEEP: usize = 40;
const HISTORY_DAYS: u64 = 14;
/// All of local history (every file, also files deleted since) stays under this size.
const HISTORY_CAP: u64 = 200 * 1024 * 1024;

fn history_root() -> Option<PathBuf> {
    Some(config_dir()?.join("history"))
}

fn history_dir(path: &Path) -> Option<PathBuf> {
    Some(history_root()?.join(format!("{:016x}", hash(&path.to_string_lossy()))))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Keeps the current disk content of `path` before it is overwritten (save, refactor, auto-save).
/// A file that is not there has nothing to keep. The error says why no copy could be kept.
pub(super) fn record_history(path: &Path) -> Result<(), String> {
    match std::fs::read(path) {
        Ok(bytes) => record_text(path, &bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// Keeps `text` as a version of `path` in local history ([`record_history`] for text that is not
/// on disk: an editor buffer that is not saved). Identical content is not stored twice; old and
/// extra versions are dropped. The error says why the copy could not be kept.
pub(super) fn record_text(path: &Path, text: &[u8]) -> Result<(), String> {
    let dir = history_dir(path).ok_or("no settings folder (HOME is not set)")?;
    if history(path)
        .first()
        .is_some_and(|v| std::fs::read(&v.file).is_ok_and(|t| t == *text))
    {
        return Ok(());
    }
    private_dir(&dir).map_err(|e| e.to_string())?;
    private_file(&dir.join("path.txt"), path.to_string_lossy().as_bytes())
        .map_err(|e| e.to_string())?;
    write_version(&dir, text).map_err(|e| e.to_string())?;
    let cutoff = now_ms().saturating_sub(HISTORY_DAYS * 86_400_000);
    for (i, v) in history(path).iter().enumerate() {
        // a version from a clock set ahead is newer than the cutoff: never dropped for its age
        if i >= HISTORY_KEEP || v.time < cutoff {
            let _ = std::fs::remove_file(&v.file);
        }
    }
    prune_soon();
    Ok(())
}

/// Makes `dir` (0700 when new) and its parent (the history root) closed to other users, also
/// when they exist already: local history holds unsaved source.
pub(super) fn private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    for d in [dir.parent(), Some(dir)].into_iter().flatten() {
        let mode = std::fs::metadata(d)?.permissions().mode();
        if mode & 0o077 != 0 {
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(mode & 0o700))?;
        }
    }
    Ok(())
}

/// Writes `bytes` to `file`, readable by this user only (0600).
fn private_file(file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(file)?;
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    f.write_all(bytes)
}

/// Writes a new version file `<ms>-<pid>-<n>` (0600): two versions in one millisecond never
/// share a name.
fn write_version(dir: &Path, text: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    loop {
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("{}-{}-{n}", now_ms(), std::process::id());
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(name))
        {
            Ok(mut f) => return f.write_all(text),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// When [`prune_soon`] last started a prune (ms since the epoch; 0 for never).
static PRUNED_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
thread_local! {
    /// A test holds the next prune its own thread starts until it sends (a prune that takes
    /// long); other tests' prunes never take it.
    static PRUNE_HOLD: std::cell::RefCell<Option<std::sync::mpsc::Receiver<()>>> =
        const { std::cell::RefCell::new(None) };
    /// Runs between reading and claiming [`PRUNED_AT`] (another thread's claim in between).
    static BETWEEN_READ_AND_CLAIM: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Whether this call may start a prune now: none for a minute. Only one of the UI and save
/// threads wins when both ask at once.
fn claim_prune(now: u64) -> bool {
    use std::sync::atomic::Ordering;
    let last = PRUNED_AT.load(Ordering::Acquire);
    #[cfg(test)]
    if let Some(f) = BETWEEN_READ_AND_CLAIM.take() {
        f();
    }
    (last == 0 || now.abs_diff(last) > 60_000)
        && PRUNED_AT
            .compare_exchange(last, now, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
}

/// [`prune_all`] at most once a minute (it reads every history folder).
fn prune_soon() {
    if claim_prune(now_ms())
        && let Some(root) = history_root()
    {
        #[cfg(test)]
        let hold = PRUNE_HOLD.take();
        // it reads every history folder: never on the window's thread, nor on the save
        // thread (a save, quitting and a refactor wait for that one)
        in_background(move || {
            #[cfg(test)]
            if let Some(h) = hold {
                let _ = h.recv_timeout(std::time::Duration::from_secs(20));
            }
            prune_all(&root, HISTORY_CAP)
        });
    }
}

/// Runs `job` on its own low-priority thread, one job at a time in the order they were sent.
/// A job that panics does not stop the thread.
fn in_background(job: impl FnOnce() + Send + 'static) {
    type Job = Box<dyn FnOnce() + Send>;
    static QUEUE: std::sync::OnceLock<Option<std::sync::mpsc::Sender<Job>>> =
        std::sync::OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("droid-lite-prune".into())
            .spawn(move || {
                // background priority: the disk and the CPU go to everything else first
                #[cfg(target_os = "macos")]
                unsafe {
                    libc::setpriority(libc::PRIO_DARWIN_THREAD, 0, libc::PRIO_DARWIN_BG);
                }
                for job in rx {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                }
            })
            .ok()
            .map(|_| tx)
    });
    if let Some(q) = queue {
        let _ = q.send(Box::new(job));
    }
}

/// Waits until every job sent to [`in_background`] before has run, `limit` at most (tests).
#[cfg(test)]
fn background_done(limit: std::time::Duration) -> bool {
    let (tx, rx) = std::sync::mpsc::channel();
    in_background(move || {
        let _ = tx.send(());
    });
    rx.recv_timeout(limit).is_ok()
}

/// Drops the oldest versions of all files under `root` until they take `cap` bytes at most. A
/// version from a clock set ahead counts as the newest, so it goes last.
pub(super) fn prune_all(root: &Path, cap: u64) {
    let mut all: Vec<(u64, u64, PathBuf)> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .flat_map(|d| std::fs::read_dir(d.path()).into_iter().flatten())
        .filter_map(Result::ok)
        .filter_map(|e| {
            let time = version_time(e.file_name().to_str()?)?;
            Some((time, e.metadata().ok()?.len(), e.path()))
        })
        .collect();
    let mut total: u64 = all.iter().map(|v| v.1).sum();
    all.sort_by_key(|v| v.0);
    for (_, size, file) in all {
        if total <= cap {
            break;
        }
        if std::fs::remove_file(&file).is_ok() {
            total -= size;
        }
    }
}

/// The time of a version file name: `<ms>` or `<ms>-<pid>-<n>`.
fn version_time(name: &str) -> Option<u64> {
    name.split('-').next()?.parse().ok()
}

/// Stored versions of `path`, newest first.
pub(super) fn history(path: &Path) -> Vec<Version> {
    let Some(dir) = history_dir(path) else {
        return Vec::new();
    };
    let mut v: Vec<(Version, u64)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name();
            let name = name.to_str()?;
            let n = name.rsplit('-').next()?.parse().unwrap_or(0);
            Some((
                Version {
                    time: version_time(name)?,
                    file: e.path(),
                },
                n,
            ))
        })
        .collect();
    v.sort_by_key(|(v, n)| std::cmp::Reverse((v.time, *n)));
    v.into_iter().map(|(v, _)| v).collect()
}

/// "Could not keep a copy of <file>: <error>".
pub(super) fn copy_failed(path: &Path, e: &str) -> String {
    format!("Could not keep a copy of {}: {e}", path.display())
}

/// A unified diff of two texts, through `git diff --no-index` (git is there for blame anyway).
pub(super) fn diff_texts(old: &Path, new_text: &str) -> String {
    let tmp = std::env::temp_dir().join(format!("droid-lite-current-{}", std::process::id()));
    if std::fs::write(&tmp, new_text).is_err() {
        return String::new();
    }
    let out = std::process::Command::new("git")
        .args(["diff", "--no-index", "--no-color", "--"])
        .arg(old)
        .arg(&tmp)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let _ = std::fs::remove_file(&tmp);
    out
}

impl App {
    /// Writes open tabs and cursors for this project when they changed (cheap, at most once a second).
    pub(super) fn save_session(&mut self, force: bool) {
        let Some(root) = self.project.as_ref().map(|p| p.root.clone()) else {
            return;
        };
        let tabs: Vec<Value> = self
            .tabs
            .iter()
            .map(|t| {
                let mut v = json!({ "path": t.path.to_string_lossy(), "cursor": t.cursor });
                if t.diff.on {
                    v["diff"] = t.diff.against.key().into();
                }
                v
            })
            .collect();
        let v = json!({
            "tabs": tabs,
            "active": self.active,
            "tree_view": self.tree_view.name(),
            "variant": self.variant,
            "structure": self.show_structure,
            "recent": self.recent.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>(),
        });
        let text = v.to_string();
        let h = hash(&text);
        if h == self.session_saved.0 || (!force && self.session_saved.1.elapsed().as_secs() < 1) {
            return;
        }
        if let Some(f) = session_file(&root) {
            let _ = std::fs::create_dir_all(f.parent().unwrap_or(Path::new(".")));
            let _ = std::fs::write(f, text);
        }
        self.session_saved = (h, Instant::now());
    }

    /// Reopens the tabs of the last session of this project, where they were.
    pub(super) fn restore_session(&mut self) {
        let Some(root) = self.project.as_ref().map(|p| p.root.clone()) else {
            return;
        };
        let Some(v) = session_file(&root)
            .and_then(|f| std::fs::read_to_string(f).ok())
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        else {
            return;
        };
        if let Some(var) = v["variant"]
            .as_str()
            .filter(|x| self.variants.iter().any(|y| y == x))
        {
            self.variant = var.to_string();
        }
        self.show_structure = v["structure"].as_bool().unwrap_or(false);
        let view = match v["tree_view"].as_str() {
            Some("Project") => super::tree::View::Project,
            _ => super::tree::View::Android,
        };
        if view != self.tree_view {
            self.tree_view = view;
            if let Some(p) = &self.project {
                self.tree = super::tree::build(p, view);
            }
        }
        for t in v["tabs"].as_array().into_iter().flatten() {
            let (Some(p), cursor) = (
                t["path"].as_str(),
                t["cursor"].as_u64().unwrap_or(0) as usize,
            ) else {
                continue;
            };
            let p = PathBuf::from(p);
            if p.is_file() && !self.tabs.iter().any(|t| t.path == p) {
                self.show_file(&p, Some(cursor));
                let against = t["diff"]
                    .as_str()
                    .and_then(super::diff_view::Against::from_key);
                if let (Some(a), Some(tab)) = (against, self.tabs.iter_mut().find(|t| t.path == p))
                {
                    tab.diff.set(true, a);
                }
            }
        }
        if let Some(a) = v["active"]
            .as_u64()
            .map(|a| a as usize)
            .filter(|a| *a < self.tabs.len())
        {
            self.active = a;
        }
        self.history.clear();
    }

    /// Recent files of the last session of this project in their saved order (reopening the tabs
    /// put those first), after `opened`: files opened before the project was ready. A file that
    /// is gone is not listed, a library file while its archive is there (as Search Everywhere).
    pub(super) fn restore_recent(&mut self, opened: Vec<PathBuf>) {
        let Some(v) = self
            .project
            .as_ref()
            .and_then(|p| session_file(&p.root))
            .and_then(|f| std::fs::read_to_string(f).ok())
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        else {
            return;
        };
        let Some(saved) = v["recent"].as_array() else {
            return; // a session file from before: the reopened tabs stay recent
        };
        let live = |p: &PathBuf| super::libs_ui::lib_archive(p).as_deref().unwrap_or(p).is_file();
        let saved = saved.iter().filter_map(Value::as_str).map(PathBuf::from).filter(live);
        let mut recent = opened;
        for p in saved.chain(std::mem::take(&mut self.recent)) {
            if !recent.contains(&p) {
                recent.push(p);
            }
        }
        recent.truncate(super::MAX_RECENT);
        self.recent = recent;
    }

    /// Saves every edited tab, as IntelliJ does when the window loses focus (and on quit). A tab
    /// whose file changed on disk meanwhile is not written, also when the watcher has not
    /// reported the change yet: its bar asks which version to keep.
    /// While a checkout runs, [`App::save`] refuses, so nothing is written.
    pub(super) fn autosave(&mut self) {
        let active = self.active;
        for i in 0..self.tabs.len() {
            let t = &self.tabs[i];
            if t.dirty() && !t.deleted && !t.disk_changed {
                self.active = i;
                self.save_tab(true);
            }
        }
        self.active = active;
    }

    /// Tabs with edits that auto-save does not write: the file changed or vanished on disk, or
    /// auto-save is off. Quitting would lose them.
    pub(super) fn unwritten_edits(&self) -> Vec<usize> {
        (0..self.tabs.len())
            .filter(|&i| {
                let t = &self.tabs[i];
                t.dirty() && !t.readonly && (t.deleted || t.disk_changed || !self.settings.autosave)
            })
            .collect()
    }

    /// Tabs with edits that are not saved.
    pub(super) fn unsaved_tabs(&self) -> Vec<usize> {
        (0..self.tabs.len())
            .filter(|&i| self.tabs[i].dirty() && !self.tabs[i].readonly)
            .collect()
    }

    /// Puts the text of tabs `tabs` in local history, so nothing typed is lost. The tabs whose
    /// copy failed, each with "Could not keep a copy of <file>: <error>".
    pub(super) fn keep_copies(&self, tabs: &[usize]) -> Vec<(usize, String)> {
        tabs.iter()
            .filter_map(|&i| {
                let t = &self.tabs[i];
                let e = record_text(&t.path, t.text.as_bytes()).err()?;
                Some((i, copy_failed(&t.path, &e)))
            })
            .collect()
    }

    /// The unsaved-edits window's save: an explicit "keep my version", so for a file changed on
    /// disk it is the Keep mine choice (the version on disk goes to local history as it is
    /// replaced).
    fn save_tabs(&mut self, tabs: &[usize]) {
        for &i in tabs {
            let Some(t) = self.tabs.get_mut(i) else {
                continue;
            };
            let bar = (std::mem::take(&mut t.disk_changed), t.unreadable.take());
            // not queued (a checkout runs, a protected file): the bar stays up
            if !self.save_tab_at(i, false) {
                let t = &mut self.tabs[i];
                (t.disk_changed, t.unreadable) = bar;
            }
        }
    }

    /// The "Unsaved edits" window listing tabs `tabs`, with `buttons` (keep mine, keep a copy,
    /// cancel); the one clicked.
    fn unsaved_dialog(
        &self,
        ctx: &egui::Context,
        tabs: &[usize],
        buttons: [&str; 3],
    ) -> Option<usize> {
        let root = self
            .project
            .as_ref()
            .map(|p| p.root.clone())
            .unwrap_or_default();
        let list = crate::git::file_list(
            "These files have edits that are not saved:",
            &root,
            tabs.iter().map(|&i| self.tabs[i].path.as_path()),
        );
        let mut pick = None;
        egui::Window::new("Unsaved edits")
            .id(egui::Id::unique(buttons[1]))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(list);
                if let Some(e) = &self.copy_error {
                    ui.label(RichText::new(e).color(crate::highlight::error()));
                }
                ui.label(
                    RichText::new(
                        "Their files changed or were deleted on disk (or auto-save is off).",
                    )
                    .color(theme::t().weak)
                    .small(),
                );
                ui.horizontal(|ui| {
                    for (i, b) in buttons.into_iter().enumerate() {
                        if ui.button(b).clicked() {
                            pick = Some(i);
                        }
                    }
                });
            });
        pick
    }

    /// The window is asked to close while tabs have edits auto-save will not write: the close
    /// waits for a choice, "Keep my version (save)", "Keep a copy and close" (in local history)
    /// or "Cancel".
    pub(super) fn guard_close(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested()) && !self.close_ok {
            if self.close_after_saves && self.saves_pending > 0 {
                // asked again while saves are on their way: quit now, unsaved text is kept in
                // local history
                self.quit_now = true;
                self.close_ok = true;
                return;
            }
            // auto-save's writes land before the window goes, without blocking it
            if self.settings.autosave {
                self.autosave();
            }
            let unwritten = !self.unwritten_edits().is_empty();
            if unwritten || self.saves_pending > 0 {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.close_asked = true;
                if !unwritten {
                    self.close_after_saves = true;
                    self.status =
                        "Closing when the saves on their way are done (close again to quit now)"
                            .into();
                }
            }
        }
        // the choice waits for saves on their way (it may have started them)
        if !self.close_asked || self.saves_pending > 0 {
            return;
        }
        let tabs = self.unwritten_edits();
        if tabs.is_empty() {
            self.close_asked = false;
            if std::mem::take(&mut self.close_after_saves) {
                self.close_now(ctx);
            }
            return;
        }
        // a save that did not write (failed, changed on disk) asks again: a later fix never
        // closes the window without a fresh choice
        self.close_after_saves = false;
        let buttons = ["Keep my version (save)", "Keep a copy and close", "Cancel"];
        match self.unsaved_dialog(ctx, &tabs, buttons) {
            Some(0) => {
                // closes once they are written; a save that failed (its folder is gone) keeps
                // the window open, with the reason
                self.save_tabs(&tabs);
                self.close_after_saves = true;
            }
            Some(1) => {
                // a copy that cannot be kept keeps the window open, with the reason
                let failed = self.keep_copies(&tabs);
                if failed.is_empty() {
                    self.close_now(ctx);
                } else {
                    self.copy_failed(failed);
                }
            }
            Some(_) => {
                self.close_asked = false;
                self.close_after_saves = false;
                self.copy_error = None;
            }
            None => {}
        }
    }

    /// Shows why copies could not be kept, in the status bar and the Unsaved edits window.
    pub(super) fn copy_failed(&mut self, failed: Vec<(usize, String)>) {
        let text = failed
            .into_iter()
            .map(|(_, e)| e)
            .collect::<Vec<_>>()
            .join("\n");
        self.status = text.lines().next().unwrap_or_default().to_string();
        self.copy_error = Some(text);
    }

    /// A project switch ([`App::open_project`]) waits while tabs have unsaved edits: "Save",
    /// "Keep a copy and switch" (in local history) or "Cancel" (the current project stays). Once
    /// nothing is unsaved (saved or reverted meanwhile) it goes on.
    pub(super) fn guard_switch(&mut self, ctx: &egui::Context) {
        let Some(dir) = self.switch_to.clone() else {
            return;
        };
        // it waits for saves on their way (auto-save or Save started them)
        if self.saves_pending > 0 {
            return;
        }
        let tabs = self.unsaved_tabs();
        let pick = if tabs.is_empty() {
            Some(1)
        } else {
            self.unsaved_dialog(ctx, &tabs, ["Save", "Keep a copy and switch", "Cancel"])
        };
        match pick {
            // switches once they are written; a save that failed keeps the project open, with
            // the reason
            Some(0) => self.save_tabs(&tabs),
            Some(1) => self.switch_project(&dir, ctx), // it keeps the copies, or stays
            Some(_) => {
                self.switch_to = None;
                self.copy_error = None;
            }
            None => {}
        }
    }

    fn close_now(&mut self, ctx: &egui::Context) {
        self.close_asked = false;
        self.copy_error = None;
        self.close_ok = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    /// Detects the window losing focus and auto-saves then.
    pub(super) fn watch_focus(&mut self, ctx: &egui::Context) {
        let focused = ctx.input(|i| i.focused);
        if self.window_focused && !focused && self.settings.autosave {
            self.autosave();
        }
        self.window_focused = focused;
    }

    pub(super) fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            return;
        }
        let mut open = true;
        let before = self.settings.clone();
        egui::Window::new("Settings").open(&mut open).collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
            egui::Grid::new("settings").num_columns(2).spacing([24.0, 10.0]).show(ui, |ui| {
                ui.label("Editor font size");
                ui.add(egui::Slider::new(&mut self.settings.font_size, 10.0..=24.0).step_by(1.0));
                ui.end_row();
                ui.label("Theme");
                ui.horizontal(|ui| {
                    ui.radio_value(&mut self.settings.light, false, "Dark");
                    ui.radio_value(&mut self.settings.light, true, "Light");
                });
                ui.end_row();
                ui.label("Auto-save");
                ui.checkbox(&mut self.settings.autosave, "Save edited files when Droid Lite loses focus");
                ui.end_row();
                ui.label("Format on save");
                ui.checkbox(&mut self.settings.format_on_save, "⌘S formats a Kotlin file with the project's ktlint");
                ui.end_row();
                ui.label("kotlin-lsp");
                ui.checkbox(&mut self.settings.lsp, "Live errors and typed completion (runs a Gradle sync)");
                ui.end_row();
                ui.label("");
                ui.add_enabled(self.settings.lsp, egui::Checkbox::new(&mut self.settings.lsp_one_variant, "Sync only the picked build variant (faster)"));
                ui.end_row();
                ui.label("kotlin-lsp memory");
                ui.add(egui::TextEdit::singleline(&mut self.settings.lsp_heap).desired_width(60.0));
                ui.end_row();
                ui.label("Keymap");
                ui.label(RichText::new(self.keymap.name()).color(theme::t().weak));
                ui.end_row();
            });
            ui.label(RichText::new("Help → Keymap switches keymaps. The build variant and memory of kotlin-lsp apply the next time it starts.").color(theme::t().weak).small());
        });
        if self.settings != before {
            self.settings.save();
            self.settings.apply(ctx);
            for t in self.tabs.iter_mut() {
                t.recolor = true;
            }
            if self.settings.lsp != before.lsp {
                self.lsp_switched();
            }
        }
        self.show_settings = open;
    }

    /// Puts `old` in the editor for `path` (open or opened now); edits it replaces go to local
    /// history first, else nothing changes. Whether it was restored.
    pub(super) fn restore_version(&mut self, path: &Path, old: String) -> bool {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.open_file(path, None);
        let Some(t) = self.tabs.iter_mut().find(|t| t.path == path) else {
            return false;
        };
        if t.dirty()
            && let Err(e) = record_text(&t.path, t.text.as_bytes())
        {
            self.status = copy_failed(&t.path, &e); // the edits it would replace
            return false;
        }
        t.text = old;
        t.cursor = t.cursor.min(t.text.len());
        t.caret = Some(t.cursor);
        t.mark_edited();
        self.status = format!("Restored an older version of {name}; ⌘S keeps it, Revert drops it");
        true
    }

    pub(super) fn history_window(&mut self, ctx: &egui::Context) {
        let Some(path) = self.history_for.clone() else {
            return;
        };
        let mut open = !ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        let versions = history(&path);
        // A protected file (a library, an outside manifest) cannot be restored into.
        let protected_file =
            self.write_protected(&path) || self.tabs.iter().any(|t| t.path == path && t.readonly);
        let mut pick: Option<(PathBuf, bool)> = None;
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        egui::Window::new(format!("Local history: {name}")).open(&mut open).default_size([520.0, 360.0]).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
            if versions.is_empty() {
                ui.label(RichText::new("No saved versions yet. A copy is kept before every save, refactoring and auto-save.").color(theme::t().weak));
            }
            let now = now_ms() / 1000;
            egui::ScrollArea::vertical().show(ui, |ui| {
                for v in &versions {
                    ui.horizontal(|ui| {
                        let size = std::fs::metadata(&v.file).map_or(0, |m| m.len());
                        ui.label(format!("{}   ({} bytes)", crate::git::ago((v.time / 1000) as i64, now as i64), size));
                        if ui.button("Show diff").clicked() {
                            pick = Some((v.file.clone(), false));
                        }
                        let protected = protected_file;
                        if ui.add_enabled(!protected, egui::Button::new("Restore")).on_hover_text(if protected { "This file is read-only" } else { "Puts this version in the editor; save to keep it" }).clicked() {
                            pick = Some((v.file.clone(), true));
                        }
                    });
                }
            });
        });
        if let Some((file, restore)) = pick {
            if restore {
                if self.refuse_during_checkout() {
                    return;
                }
                // the button is off for it; a click that still arrives is refused here too
                if protected_file {
                    self.status = format!("{name} is read-only");
                    self.history_for = None;
                    return;
                }
                match std::fs::read(&file).map(String::from_utf8) {
                    Ok(Ok(old)) => {
                        if self.restore_version(&path, old) {
                            open = false;
                        }
                    }
                    Ok(Err(_)) => {
                        self.status = format!(
                            "This version of {name} is not UTF-8 text, so the editor cannot show it. It is kept in {}",
                            file.display()
                        );
                    }
                    Err(e) => self.status = format!("Cannot read that version of {name}: {e}"),
                }
                if !open {
                    self.history_for = None;
                }
                return;
            }
            let current = self
                .tabs
                .iter()
                .find(|t| t.path == path)
                .map(|t| t.text.clone())
                .or_else(|| std::fs::read_to_string(&path).ok())
                .unwrap_or_default();
            self.show_diff_text(
                format!("Local history: {name} (old → current)"),
                diff_texts(&file, &current),
            );
        }
        if !open {
            self.history_for = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_keeps_distinct_versions_newest_first() {
        let _guard = super::super::e2e::config_guard();
        let file = std::env::temp_dir().join(format!("droid-lite-hist-{}.kt", std::process::id()));
        std::fs::write(&file, "v1").unwrap();
        record_history(&file).unwrap();
        record_history(&file).unwrap(); // same content: not stored again
        std::thread::sleep(std::time::Duration::from_millis(5));
        std::fs::write(&file, "v2").unwrap();
        record_history(&file).unwrap();
        let v = history(&file);
        assert_eq!(v.len(), 2);
        assert_eq!(std::fs::read_to_string(&v[0].file).unwrap(), "v2");
        assert!(diff_texts(&v[1].file, "v3\n").contains("+v3"));
        std::fs::remove_file(&file).ok();
    }

    #[test]
    fn local_history_is_readable_by_this_user_only() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = super::super::e2e::config_guard();
        let root = history_root().unwrap();
        // a history folder an older version made with the default mode
        let dir = history_dir(Path::new("/p/Secret.kt")).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        record_text(Path::new("/p/Secret.kt"), b"val token = 1").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join("path.txt")), 0o600);
        let v = history(Path::new("/p/Secret.kt"));
        assert_eq!(mode(&v[0].file), 0o600);
    }

    #[test]
    fn versions_kept_in_one_millisecond_never_share_a_name() {
        let _guard = super::super::e2e::config_guard();
        let file = Path::new("/p/Fast.kt");
        for i in 0..20 {
            record_text(file, format!("v{i}").as_bytes()).unwrap();
        }
        let v = history(file);
        assert_eq!(v.len(), 20);
        assert_eq!(
            std::fs::read_to_string(&v[0].file).unwrap(),
            "v19",
            "newest first"
        );
    }

    #[test]
    fn a_copy_that_cannot_be_kept_says_why() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = super::super::e2e::config_guard();
        let root = history_root().unwrap();
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555)).unwrap();
        let e = record_text(Path::new("/p/A.kt"), b"typed");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(e.is_err_and(|e| e.contains("denied")));
        // no settings folder at all
        // SAFETY: the SERIAL lock is held
        unsafe { std::env::remove_var("DROID_LITE_CONFIG_DIR") };
        assert!(record_text(Path::new("/p/A.kt"), b"typed").is_err());
        assert!(
            record_history(Path::new("/nonexistent/droid-lite/A.kt")).is_ok(),
            "nothing to keep"
        );
    }

    #[test]
    fn a_save_never_waits_behind_pruning() {
        let _guard = super::super::e2e::config_guard();
        let (gate_tx, gate) = std::sync::mpsc::channel::<()>();
        PRUNE_HOLD.set(Some(gate));
        PRUNED_AT.store(0, std::sync::atomic::Ordering::Relaxed);
        // keeping a version starts a prune, which takes long
        record_text(Path::new("/p/A.kt"), b"typed").unwrap();
        assert!(PRUNE_HOLD.with_borrow(Option::is_none), "a prune started");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            super::super::saver::wait();
            let _ = tx.send(());
        });
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(60)),
            Ok(()),
            "the save thread was free"
        );
        let _ = gate_tx.send(());
        // the prune ends inside this test, not in the next one's folder
        assert!(
            background_done(std::time::Duration::from_secs(60)),
            "the prune ended"
        );
    }

    #[test]
    fn each_test_gets_its_own_settings_folder() {
        let dir = || std::env::var_os("DROID_LITE_CONFIG_DIR");
        let first = {
            let _guard = super::super::e2e::config_guard();
            dir()
        };
        let _guard = super::super::e2e::config_guard();
        assert_ne!(first, dir());
    }

    #[test]
    fn of_two_threads_asking_at_once_only_one_starts_a_prune() {
        let _guard = super::super::e2e::config_guard();
        PRUNED_AT.store(0, std::sync::atomic::Ordering::Relaxed);
        let now = now_ms();
        let (tx, rx) = std::sync::mpsc::channel();
        // the other thread claims after this one read the time of the last prune
        BETWEEN_READ_AND_CLAIM.set(Some(Box::new(move || {
            let other = std::thread::spawn(move || claim_prune(now)).join().unwrap();
            tx.send(other).unwrap();
        })));
        let mine = claim_prune(now);
        let other = rx.recv().unwrap();
        assert!(other, "the other thread claimed first");
        assert!(!mine, "this one does not start a second prune");
    }

    #[test]
    fn a_prune_another_thread_starts_never_takes_this_tests_hold() {
        let _guard = super::super::e2e::config_guard();
        let (_gate_tx, gate) = std::sync::mpsc::channel::<()>();
        PRUNE_HOLD.set(Some(gate));
        PRUNED_AT.store(0, std::sync::atomic::Ordering::Relaxed);
        std::thread::spawn(prune_soon).join().unwrap();
        assert_ne!(
            PRUNED_AT.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "the other thread started a prune"
        );
        assert!(PRUNE_HOLD.take().is_some(), "the hold is still this test's");
        // the other thread's prune ends inside this test
        assert!(
            background_done(std::time::Duration::from_secs(60)),
            "the prune ended"
        );
    }

    #[test]
    fn all_history_stays_under_its_size_oldest_first_and_a_future_version_last() {
        let _guard = super::super::e2e::config_guard();
        let root = history_root().unwrap();
        let now = now_ms();
        // a deleted file's history (no file any more), another file's, a clock set ahead
        for (dir, name, size) in [
            ("a", now - 3000, 100),
            ("b", now - 2000, 100),
            ("a", now + 86_400_000, 100),
            ("b", now - 1000, 100),
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            std::fs::write(root.join(dir).join(format!("{name}-1-0")), vec![b'x'; size]).unwrap();
        }
        std::fs::write(root.join("a/path.txt"), "/gone/A.kt").unwrap();
        prune_all(&root, 250);
        let left = |d: &str| {
            let mut v: Vec<u64> = std::fs::read_dir(root.join(d))
                .unwrap()
                .filter_map(|e| version_time(e.ok()?.file_name().to_str()?))
                .collect();
            v.sort();
            v
        };
        assert_eq!(left("a"), vec![now + 86_400_000]);
        assert_eq!(left("b"), vec![now - 1000]);
        assert!(root.join("a/path.txt").exists());
    }
}
